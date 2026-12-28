//! The `launchd-run` the user runs: defines a job, loads it, and hands the supervisor
//! inside it the command to run.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, IsTerminal, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use libc::{SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, c_int};
use serde::de::IgnoredAny;

use crate::cli::Cli;
use crate::launchd::{self, Domain};
use crate::plist::{self, Dictionary, Value};
use crate::property::Properties;
use crate::protocol::{self, Ending, FinishReport, JobSpec, Outcome, StartReport, StdioTarget};
use crate::sys::{self, Signals};
use crate::{supervisor, tty};

/// How long launchd gets to start the job. This is for jobs that are never going
/// to connect, so it's generous: a busy machine can take a long while to get to one.
/// It's also systemd's default for starting a unit.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

/// launchd's own default for `ExitTimeOut`, as of macOS 27.
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// What the job definition is called, next to the socket.
pub const PLIST_NAME: &str = "job.plist";

/// The size of `sockaddr_un.sun_path` on Darwin, including the terminating NUL.
const SOCKET_PATH_LIMIT: usize = 104;

pub fn main(cli: Cli) -> Result<ExitCode, String> {
	let domain = Domain::detect(cli.user, cli.system)?;
	let unit = match &cli.unit {
		Some(unit) => validate_unit_name(unit)?.to_string(),
		None => format!("launchd-run.r{:08x}", sys::random_u32()),
	};
	let service = domain.service(&unit);

	if launchd::is_loaded(&service)? {
		return Err(format!("unit {unit} already exists; remove it with: launchctl bootout {service}"));
	}

	let properties = properties(&cli)?;
	let name_lock = lock_path(domain, &unit)?;
	let spec = job_spec(&cli, domain, &properties, name_lock.clone())?;
	check_redirections(&properties)?;
	wait_for_last_supervisor(&name_lock, &unit, cli.quiet)?;
	// Until the command starts, a signal cancels it. After that, if we're attached to it
	// we're part of its pipeline, and what's sent to us is passed on.
	let mut caught = vec![SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2];
	if spec.stdio == StdioTarget::Terminal {
		caught.push(SIGWINCH);
	}
	let signals = Signals::catch_unless_ignored(&caught).map_err(|e| format!("cannot set up signal handling: {e}"))?;

	// With what the supervisor needs for the command's side, and the end of a new terminal,
	// which is only ours to hold until the supervisor has it.
	let (mut attachment, descriptors, its_end) = match spec.stdio {
		StdioTarget::Log => (Attachment::Detached, Vec::new(), None),
		StdioTarget::Client => (Attachment::OurStdio, vec![0, 1, 2], None),
		StdioTarget::Terminal => {
			let (terminal, its_end) = tty::open().map_err(|e| format!("cannot create a terminal: {e}"))?;
			(Attachment::Terminal(terminal), vec![its_end.as_raw_fd()], Some(its_end))
		},
	};
	let log = match properties.job.get("StandardOutPath") {
		Some(Value::String(path)) => PathBuf::from(path),
		_ => log_path(domain, &unit)?,
	};
	// Where the job's stderr goes, and so whatever the supervisor has to complain about.
	let error_log = match properties.job.get("StandardErrorPath") {
		Some(Value::String(path)) => PathBuf::from(path),
		_ => log.clone(),
	};
	let logs = match error_log == log {
		true => format!("Logs: {}", log.display()),
		false => format!("Logs: {} (stderr: {})", log.display(), error_log.display()),
	};

	let rendezvous = Rendezvous::create()?;
	let plist_path = rendezvous.directory.0.join(PLIST_NAME);
	let plist = job_plist(domain, &unit, &log, &rendezvous.socket_path, &spec, &properties)?;
	// launchd refuses a plist others can write, which the umask might otherwise allow.
	OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&plist_path)
		.and_then(|mut file| file.write_all(plist.as_bytes()))
		.map_err(|e| format!("cannot write {}: {e}", plist_path.display()))?;

	if let Err(e) = launchd::bootstrap(domain, &plist_path) {
		// A Ctrl-C can catch launchctl before it has left our process group, and it's us
		// that was interrupted then, not the unit that couldn't be loaded.
		return match signals.drain().first() {
			Some(&signal) => Ok(cancel(&service, signal)),
			None => Err(e),
		};
	}
	let accepted = rendezvous.accept(&signals).map_err(|e| {
		// Don't leave behind a job that nobody is going to talk to.
		let mut message = format!("launchd loaded {service} but it never connected: {e}");
		if let Err(e) = launchd::bootout(&service) {
			message += &format!("\nand it couldn't be unloaded: {e}");
		}
		if fs::metadata(&error_log).is_ok_and(|log| log.len() > 0) {
			message += &format!("\nsee {}", error_log.display());
		}
		message
	})?;
	// Nothing needs it from here on, and we may not get the chance to clean up later.
	drop(rendezvous);
	let supervisor = match accepted {
		Accepted::Supervisor(supervisor) => supervisor,
		Accepted::Signal(signal) => return Ok(cancel(&service, signal)),
	};

	let lost = |e: io::Error| format!("lost contact with the supervisor: {e}; see {}", error_log.display());
	protocol::send(&supervisor, &spec, &descriptors).map_err(|e| format!("cannot send the job to the supervisor: {e}"))?;
	// The terminal can only report EOF once we're not holding the command's end open.
	drop(its_end);
	if let Some(signal) = signal_before_report(&signals, &supervisor).map_err(lost)? {
		return Ok(cancel(&service, signal));
	}
	let (report, _) = protocol::receive::<StartReport>(&supervisor).map_err(lost)?;

	let supervisor_pid = match report {
		StartReport::Started { supervisor_pid } => supervisor_pid,
		StartReport::Scheduled { delay } => {
			if !cli.quiet {
				note!("Scheduled as unit: {unit} ({service})");
				note!("Runs in: {delay:?}");
				note!("{logs}");
			}
			return Ok(ExitCode::SUCCESS);
		},
		StartReport::Failed(message) => {
			wait_for_hangup(&supervisor);
			launchd::wait_until_unloaded(&service);
			return Err(message);
		},
	};

	if !cli.quiet {
		note!("Running as unit: {unit} ({service})");
		if matches!(attachment, Attachment::Detached) {
			note!("{logs}");
		}
	}

	// Set if the command's input ended early because we couldn't read ours.
	let mut input_error = None;
	match &mut attachment {
		Attachment::Detached => {
			// From here on, interrupting us only means no longer waiting.
			if let Some(&signal) = signals.release().first() {
				sys::die_by_signal(signal);
			}
			if !cli.wait {
				return Ok(ExitCode::SUCCESS);
			}
		},
		Attachment::OurStdio => {
			forward_signals_until_readable(&signals, &supervisor, supervisor_pid).map_err(lost)?;
		},
		Attachment::Terminal(terminal) => match terminal.relay(&signals, &supervisor, supervisor_pid) {
			// Our output went away; leaving hangs up the command's terminal.
			Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(ExitCode::from(128 + SIGPIPE as u8)),
			Err(e) => return Err(format!("cannot relay the terminal: {e}")),
			Ok(tty::Relayed::Abandoned(signal)) => {
				sys::die_by_signal(signal);
				return Ok(ExitCode::from(128 + signal as u8));
			},
			Ok(tty::Relayed::Finished { input_error: error }) => input_error = error,
		},
	}
	let (FinishReport { outcome, cleanup_error }, _) = protocol::receive(&supervisor).map_err(lost)?;
	wait_for_hangup(&supervisor);
	if cleanup_error.is_none() && spec.removes_after(outcome.ending) {
		launchd::wait_until_unloaded(&service);
	}

	// The job's own log only has something in it if the supervisor had trouble.
	if !matches!(attachment, Attachment::Detached) && fs::metadata(&log).is_ok_and(|log| log.len() == 0) {
		let _ = fs::remove_file(&log);
	}

	if cli.wait && !cli.quiet {
		let _ = io::stderr().write_all(summary(&outcome).as_bytes());
	}
	if let Some(error) = cleanup_error {
		note!("launchd-run: the command finished, but its unit couldn't be removed: {error}");
		note!("Remove it with: launchctl bootout {service}");
	} else if !cli.quiet && !outcome.ending.success() && launchd::is_loaded(&service)? {
		note!("The failed unit is still loaded; remove it with: launchctl bootout {service}");
	}
	if let Some(error) = input_error {
		note!("launchd-run: cannot read our stdin, so the command's input was cut short: {error}");
		if outcome.ending.success() {
			return Ok(ExitCode::FAILURE);
		}
	}
	Ok(ExitCode::from(outcome.ending.exit_code()))
}

/// Waits for the supervisor to say how starting went, or for a signal to cancel it.
fn signal_before_report(signals: &Signals, supervisor: &UnixStream) -> io::Result<Option<c_int>> {
	loop {
		let watched = [Some(supervisor.as_raw_fd()), Some(signals.descriptor())];
		let ([reported, _], []) = sys::wait_ready(watched, [], None)?;
		// A report that's already in wins: the command has started, or never will.
		if reported {
			return Ok(None);
		}
		// A new window size cancels nothing, and gets picked up later.
		if let Some(signal) = signals.drain().into_iter().find(|&signal| signal != SIGWINCH) {
			return Ok(Some(signal));
		}
	}
}

/// Gives up on a command that hasn't been reported started: unloads its unit, so that it
/// doesn't run, and dies of the signal that asked for that.
fn cancel(service: &str, signal: c_int) -> ExitCode {
	// The supervisor unloads its unit too if it sees us leave, and may win.
	if let Err(e) = launchd::unload(service) {
		note!("launchd-run: {e}");
		note!("Remove the unit with: launchctl bootout {service}");
	}
	sys::die_by_signal(signal);
	ExitCode::from(128 + signal as u8)
}

/// Passes our signals on to the supervisor until it has something to say.
fn forward_signals_until_readable(signals: &Signals, supervisor: &UnixStream, supervisor_pid: i32) -> io::Result<()> {
	loop {
		let watched = [Some(supervisor.as_raw_fd()), Some(signals.descriptor())];
		let ([reported, _], []) = sys::wait_ready(watched, [], None)?;
		signals.drain().into_iter().for_each(|signal| sys::send_signal(supervisor_pid, signal));
		if reported {
			return Ok(());
		}
	}
}

/// Waits for the supervisor to exit, at which point launchd can unload the job.
fn wait_for_hangup(supervisor: &UnixStream) {
	// It has nothing more to say, so any result at all means it's gone.
	let _ = protocol::receive::<IgnoredAny>(supervisor);
}

/// The block `systemd-run --wait` prints, as far as we can know the same things.
fn summary(outcome: &Outcome) -> String {
	let (result, terminated) = match outcome.ending {
		Ending::Exited(0) => ("success", "status=0".to_string()),
		Ending::Exited(code) => ("exit-code", format!("status={code}")),
		Ending::Signaled(signal) => ("signal", format!("signal={signal}")),
	};

	format!(
		"Finished with result: {result}\n\
		 Main process terminated with: {terminated}\n\
		 Service runtime: {:.3}s\n",
		outcome.runtime.as_secs_f64(),
	)
}

fn validate_unit_name(unit: &str) -> Result<&str, String> {
	let bad = |c: char| c == '/' || c.is_whitespace() || c.is_control();
	if unit.is_empty() || unit.starts_with('.') || unit.contains(bad) {
		return Err(format!(
			"invalid unit name {unit:?}: it can't be empty, start with '.', or contain '/' or whitespace"
		));
	}
	Ok(unit)
}

/// `-p`, along with the options that are shorthand for it.
fn properties(cli: &Cli) -> Result<Properties, String> {
	let mut assignments = cli.property.clone();
	assignments.extend(cli.nice.map(|nice| format!("Nice={nice}")));
	Properties::parse(&assignments, &current_directory()?)
}

fn current_directory() -> Result<PathBuf, String> {
	env::current_dir().map_err(|e| format!("cannot find the current directory: {e}"))
}

fn job_spec(cli: &Cli, domain: Domain, properties: &Properties, name_lock: PathBuf) -> Result<JobSpec, String> {
	if properties.working_directory.is_some() && (cli.same_dir || cli.working_directory.is_some()) {
		return Err("the working directory is given twice".to_string());
	}

	let working_directory = if let Some(directory) = &properties.working_directory {
		directory.clone()
	} else if cli.same_dir {
		current_directory()?
	} else if let Some(directory) = &cli.working_directory {
		current_directory()?.join(directory)
	} else if domain == Domain::System {
		PathBuf::from("/")
	} else {
		home_directory()?
	};

	// As systemd-run does when given both: a terminal only if we're on one ourselves.
	let on_a_terminal = io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal();
	let stdio = match (cli.pty, cli.pipe) {
		(true, false) => StdioTarget::Terminal,
		(true, true) if on_a_terminal => StdioTarget::Terminal,
		(_, true) => StdioTarget::Client,
		(false, false) => StdioTarget::Log,
	};

	if stdio != StdioTarget::Log {
		let redirected = ["StandardInPath", "StandardOutPath", "StandardErrorPath"];
		if let Some(key) = redirected.iter().find(|&&key| properties.job.contains_key(key)) {
			return Err(format!("{key} can't be used with --pipe or --pty, which connect the command to you"));
		}
	}

	// Later ones win, so -E overrides -p EnvironmentVariables.
	let mut environment: Vec<(OsString, OsString)> =
		properties.environment.iter().map(|(name, value)| (name.into(), value.into())).collect();
	for assignment in &cli.setenv {
		environment.push(environment_assignment(assignment)?);
	}
	// The terminal type is a property of the terminal we're handing over.
	if stdio == StdioTarget::Terminal && !environment.iter().any(|(name, _)| name == "TERM") {
		environment.extend(env::var_os("TERM").map(|term| (OsString::from("TERM"), term)));
	}

	// clap guarantees at least one element.
	let (command, arguments) = cli.command.split_first().ok_or("no command given")?;
	let program = resolve_program(command, &current_directory()?, env::var_os("PATH").as_deref())?;

	Ok(JobSpec {
		program,
		argv0: command.clone(),
		arguments: arguments.to_vec(),
		environment,
		working_directory,
		limits: properties.limits.clone(),
		remove_on_success: !cli.remain_after_exit,
		remove_on_failure: cli.collect,
		stop_timeout: properties.exit_timeout.map_or(DEFAULT_STOP_TIMEOUT, |seconds| Duration::from_secs(seconds.into())),
		abandon_process_group: properties.abandon_process_group,
		stdio,
		delay: cli.on_active,
		name_lock,
	})
}

/// launchd says nothing about a file it can't open for a job: the command gets no input,
/// or the job never starts.
fn check_redirections(properties: &Properties) -> Result<(), String> {
	let redirections = [
		("StandardInPath", libc::R_OK, "read"),
		("StandardOutPath", libc::W_OK, "write"),
		("StandardErrorPath", libc::W_OK, "write"),
	];
	for (key, access, verb) in redirections {
		let Some(Value::String(path)) = properties.job.get(key) else {
			continue;
		};
		let path = Path::new(path);
		// An output file that isn't there yet gets created.
		let needed = match path.parent() {
			Some(parent) if access == libc::W_OK && !path.exists() => (parent, libc::W_OK | libc::X_OK),
			_ => (path, access),
		};
		if path.is_dir() {
			return Err(format!("-p {key}: cannot {verb} {}: it's a directory", path.display()));
		}
		sys::check_access(needed.0, needed.1).map_err(|e| format!("-p {key}: cannot {verb} {}: {e}", path.display()))?;
	}
	Ok(())
}

/// Finds the command the way the shell would, here rather than in the job, whose `PATH`
/// is only `/usr/bin:/bin:/usr/sbin:/sbin`.
fn resolve_program(command: &OsStr, current_directory: &Path, search_path: Option<&OsStr>) -> Result<PathBuf, String> {
	let shown = command.to_string_lossy();

	if command.as_bytes().contains(&b'/') {
		let program = current_directory.join(command);
		return match sys::is_executable(&program) {
			true => Ok(program),
			false => Err(format!("{shown} is not an executable file")),
		};
	}

	search_path
		.into_iter()
		.flat_map(env::split_paths)
		.map(|directory| current_directory.join(directory).join(command))
		.find(|candidate| sys::is_executable(candidate))
		.ok_or_else(|| format!("command not found in PATH: {shown}"))
}

/// Parses `NAME=VALUE`, or `NAME` to pass on the value from our own environment.
fn environment_assignment(assignment: &OsStr) -> Result<(OsString, OsString), String> {
	let bytes = assignment.as_bytes();
	let shown = assignment.to_string_lossy();

	let (name, value) = match bytes.iter().position(|&b| b == b'=') {
		Some(equals) => (&bytes[..equals], Some(OsString::from_vec(bytes[equals + 1..].to_vec()))),
		None => (bytes, None),
	};
	if name.is_empty() {
		return Err(format!("-E {shown}: the variable name is empty"));
	}

	let name = OsString::from_vec(name.to_vec());
	let value = match value.or_else(|| env::var_os(&name)) {
		Some(value) => value,
		None => return Err(format!("-E {shown}: {shown} is not set here (use -E {shown}= to set it empty)")),
	};
	Ok((name, value))
}

fn home_directory() -> Result<PathBuf, String> {
	env::var_os("HOME")
		.map(PathBuf::from)
		.filter(|home| home.is_absolute())
		.ok_or_else(|| "HOME is not set to an absolute path".to_string())
}

/// Where a unit's output goes when it isn't connected to us; launchd has no journal.
fn log_path(domain: Domain, unit: &str) -> Result<PathBuf, String> {
	let library = match domain {
		Domain::System => PathBuf::from("/Library"),
		Domain::Gui(_) | Domain::User(_) => home_directory()?.join("Library"),
	};
	let directory = library.join("Logs/launchd-run");
	fs::create_dir_all(&directory).map_err(|e| format!("cannot create {}: {e}", directory.display()))?;
	Ok(directory.join(format!("{unit}.log")))
}

/// What a unit's supervisor holds locked, next to its default log. Named for the service,
/// since the same name in another domain is another unit.
fn lock_path(domain: Domain, unit: &str) -> Result<PathBuf, String> {
	let name = domain.service(unit).replace('/', ".");
	Ok(log_path(domain, unit)?.with_file_name(format!("{name}.lock")))
}

/// launchd lets go of a unit's name as soon as its command has gone, while the supervisor
/// may still be clearing up, and may yet remove the unit by name. So before reusing the
/// name, we wait for it to finish.
fn wait_for_last_supervisor(lock: &Path, unit: &str, quiet: bool) -> Result<(), String> {
	let cannot = |e: io::Error| format!("cannot lock {}: {e}", lock.display());
	let file = match File::open(lock) {
		Ok(file) => file,
		// Supervisors remove theirs on the way out.
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(e) => return Err(cannot(e)),
	};
	match file.try_lock() {
		Ok(()) => Ok(()),
		Err(TryLockError::WouldBlock) => {
			if !quiet {
				note!("Waiting for the last {unit} to finish stopping");
			}
			file.lock().map_err(cannot)
		},
		Err(TryLockError::Error(e)) => Err(cannot(e)),
	}
}

fn job_plist(
	domain: Domain,
	unit: &str,
	log: &Path,
	socket: &Path,
	spec: &JobSpec,
	properties: &Properties,
) -> Result<String, String> {
	let text = |path: &Path| match path.to_str() {
		Some(path) if plist::is_representable(path) => Ok(Value::from(path)),
		_ => Err(format!("launchd can't be given this path, as it isn't plain UTF-8: {}", path.display())),
	};

	// Canonicalized, so the job keeps working if a symlink (say, a Nix profile) moves.
	let executable = env::current_exe()
		.and_then(fs::canonicalize)
		.map_err(|e| format!("cannot find our own executable: {e}"))?;

	let mut job = Dictionary::new();
	job.insert("Label".to_string(), unit.into());
	job.insert("ProgramArguments".to_string(), Value::Array(vec![
		text(&executable)?,
		supervisor::SUBCOMMAND.into(),
		text(socket)?,
		domain.service(unit).into(),
	]));
	job.insert("RunAtLoad".to_string(), true.into());
	job.insert("StandardOutPath".to_string(), text(log)?);
	job.insert("StandardErrorPath".to_string(), text(log)?);

	job.insert("ExitTimeOut".to_string(), Value::Integer(spec.stop_timeout.as_secs() as i64));

	if let Some(session_type) = domain.session_type() {
		job.insert("LimitLoadToSessionType".to_string(), session_type.into());
	}
	// Last, so they can override where the output goes.
	job.extend(properties.job.clone());

	Ok(plist::document(&job))
}

/// How we're connected to the command while it runs.
#[derive(Debug)]
enum Attachment {
	/// Not at all: its streams go to the log.
	Detached,
	/// It has our stdin, stdout and stderr.
	OurStdio,
	/// It has a terminal of its own, which we relay to and from ours.
	Terminal(tty::Terminal),
}

/// What ended the wait for the supervisor to start.
#[derive(Debug)]
enum Accepted {
	Supervisor(UnixStream),
	Signal(c_int),
}

/// A private directory holding the job's plist and the socket its supervisor connects to.
/// launchd has read the plist by the time we're done, so it all gets removed.
#[derive(Debug)]
struct Rendezvous {
	directory: TemporaryDirectory,
	socket_path: PathBuf,
	listener: UnixListener,
}

impl Rendezvous {
	fn create() -> Result<Self, String> {
		let name = format!("launchd-run.{:08x}", sys::random_u32());
		// Root mustn't use a TMPDIR someone else owns: they could swap our directory
		// for one of theirs. /tmp is sticky, so there they can't.
		let temporary = match sys::effective_uid() {
			0 => PathBuf::from("/tmp"),
			// The job starts somewhere else, so a relative TMPDIR needs resolving here.
			_ => current_directory()?.join(env::temp_dir()),
		};
		let mut directory = temporary.join(&name);
		if directory.join("s").as_os_str().len() >= SOCKET_PATH_LIMIT {
			directory = Path::new("/tmp").join(&name);
		}

		DirBuilder::new()
			.mode(0o700)
			.create(&directory)
			.map_err(|e| format!("cannot create {}: {e}", directory.display()))?;
		// From here on, giving up also removes it.
		let directory = TemporaryDirectory(directory);

		// The umask may have taken away some of our own access, here and on the socket,
		// which can't be connected to without write permission.
		let allow_ourselves = |path: &Path, mode| {
			fs::set_permissions(path, Permissions::from_mode(mode))
				.map_err(|e| format!("cannot set up {}: {e}", path.display()))
		};
		allow_ourselves(&directory.0, 0o700)?;

		let socket_path = directory.0.join("s");
		let listener = UnixListener::bind(&socket_path)
			.map_err(|e| format!("cannot listen on {}: {e}", socket_path.display()))?;
		allow_ourselves(&socket_path, 0o600)?;
		// Better found out now than with a job loaded. A few more get opened later.
		if !sys::fits_select(listener.as_raw_fd() + 16) {
			return Err("too many file descriptors are open".to_string());
		}

		Ok(Self { directory, socket_path, listener })
	}

	fn accept(&self, signals: &Signals) -> io::Result<Accepted> {
		let deadline = Instant::now() + STARTUP_TIMEOUT;
		loop {
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return Err(io::ErrorKind::TimedOut.into());
			}
			let watched = [Some(self.listener.as_raw_fd()), Some(signals.descriptor())];
			let ([connecting, _], []) = sys::wait_ready(watched, [], Some(remaining))?;

			if let Some(&signal) = signals.drain().iter().find(|&&signal| signal != SIGWINCH) {
				return Ok(Accepted::Signal(signal));
			}
			if connecting {
				let (socket, _) = self.listener.accept()?;
				// We're about to send it our environment.
				if sys::peer_uid(&socket)? != sys::effective_uid() {
					return Err(io::Error::other("someone else connected to our socket"));
				}
				return Ok(Accepted::Supervisor(socket));
			}
		}
	}
}

/// Removed, along with what's in it, when dropped.
#[derive(Debug)]
struct TemporaryDirectory(PathBuf);

impl Drop for TemporaryDirectory {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rejects_unit_names_that_cannot_be_both_a_label_and_a_file_name() {
		for name in ["", ".hidden", "a/b", "two words", "bell\x07"] {
			assert!(validate_unit_name(name).is_err(), "{name:?}");
		}
		assert_eq!(validate_unit_name("com.example.backup-1"), Ok("com.example.backup-1"));
	}

	#[test]
	fn resolves_from_the_callers_path() {
		let here = Path::new("/");
		let search = Some(OsStr::new("/nonexistent:/bin"));

		assert_eq!(resolve_program("ls".as_ref(), here, search), Ok(PathBuf::from("/bin/ls")));
		assert_eq!(resolve_program("bin/ls".as_ref(), here, None), Ok(PathBuf::from("/bin/ls")));
		assert!(resolve_program("no-such-command".as_ref(), here, search).is_err());
		assert!(resolve_program("/etc/hosts".as_ref(), here, search).is_err());
	}

	#[test]
	fn splits_environment_assignments_at_the_first_equals() {
		let parsed = environment_assignment("A=b=c".as_ref());
		assert_eq!(parsed, Ok((OsString::from("A"), OsString::from("b=c"))));
		assert!(environment_assignment("=b".as_ref()).is_err());
		assert!(environment_assignment("LAUNCHD_RUN_SURELY_UNSET".as_ref()).is_err());
	}
}
