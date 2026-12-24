//! The `launchd-run` the user runs: defines a job, loads it, and hands the supervisor
//! inside it the command to run.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions, Permissions};
use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use libc::{SIGHUP, SIGINT, SIGPIPE, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, c_int};

use crate::cli::Cli;
use crate::launchd::{self, Domain};
use crate::plist::{self, Dictionary, Value};
use crate::protocol::{self, JobSpec, Outcome, Report, Stdio};
use crate::sys::{self, Signals};
use crate::{supervisor, tty};

/// How long launchd gets to start the supervisor. This is for jobs that are never going
/// to connect, so it's generous: a busy machine can take a long while to get to one.
/// It's also systemd's default for starting a unit.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

/// launchd's own default for `ExitTimeOut`, as of macOS 27.
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// The supervisor has to get its SIGKILLs in before launchd kills the supervisor itself.
const STOP_TIMEOUT_MARGIN: Duration = Duration::from_secs(5);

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

	let spec = job_spec(&cli, domain)?;
	// Until the command starts, a signal cancels it. After that, if we're attached to it
	// we're part of its pipeline, and what's sent to us is passed on.
	let mut caught = vec![SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2];
	if spec.stdio == Stdio::Terminal {
		caught.push(SIGWINCH);
	}
	let signals = Signals::catch_unless_ignored(&caught).map_err(|e| format!("cannot set up signal handling: {e}"))?;

	let (mut terminal, its_end) = match spec.stdio {
		Stdio::Terminal => {
			let (terminal, its_end) = tty::open().map_err(|e| format!("cannot create a terminal: {e}"))?;
			(Some(terminal), Some(its_end))
		},
		Stdio::Job | Stdio::Client => (None, None),
	};
	let descriptors: Vec<RawFd> = match &its_end {
		Some(its_end) => vec![its_end.as_raw_fd()],
		None if spec.stdio == Stdio::Client => vec![0, 1, 2],
		None => Vec::new(),
	};
	let log = log_path(domain, &unit)?;

	let rendezvous = Rendezvous::create()?;
	let plist_path = rendezvous.directory.0.join("job.plist");
	let plist = job_plist(domain, &unit, &log, &rendezvous.socket_path, &spec)?;
	// launchd refuses a plist others can write, which the umask might otherwise allow.
	OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&plist_path)
		.and_then(|mut file| file.write_all(plist.as_bytes()))
		.map_err(|e| format!("cannot write {}: {e}", plist_path.display()))?;

	launchd::bootstrap(domain, &plist_path)?;
	let accepted = rendezvous.accept(&signals).map_err(|e| {
		// Don't leave behind a job that nobody is going to talk to.
		let mut message = format!("launchd loaded {service} but it never connected: {e}");
		if let Err(e) = launchd::bootout(&service) {
			message += &format!("\nand it couldn't be unloaded: {e}");
		}
		if fs::metadata(&log).is_ok_and(|log| log.len() > 0) {
			message += &format!("\nsee {}", log.display());
		}
		message
	})?;
	// Nothing needs it from here on, and we may not get the chance to clean up later.
	drop(rendezvous);
	let supervisor = match accepted {
		Accepted::Supervisor(supervisor) => supervisor,
		Accepted::Signal(signal) => {
			launchd::bootout(&service)?;
			sys::die_by_signal(signal);
			return Ok(ExitCode::from(128 + signal as u8));
		},
	};

	let lost = |e: io::Error| format!("lost contact with the supervisor: {e}; see {}", log.display());
	protocol::send(&supervisor, &spec, &descriptors).map_err(|e| format!("cannot send the job to the supervisor: {e}"))?;
	// The terminal can only report EOF once we're not holding the command's end open.
	drop(its_end);
	let (report, _) = protocol::receive::<Report>(&supervisor).map_err(lost)?;

	let supervisor_pid = match report {
		Report::Started(pid) => pid,
		Report::Failed(message) => {
			wait_for_hangup(&supervisor);
			launchd::wait_until_unloaded(&service);
			return Err(message);
		},
		Report::Exited { .. } => return Err("the supervisor reported an exit before a start".to_string()),
	};

	if !cli.quiet {
		note!("Running as unit: {unit} ({service})");
		if spec.stdio == Stdio::Job {
			note!("Logs: {}", log.display());
		}
	}

	let mut signals = Some(signals);
	if spec.stdio == Stdio::Job {
		// From here on, interrupting us only means no longer waiting.
		if let Some(&signal) = signals.take().map(Signals::release).unwrap_or_default().first() {
			sys::die_by_signal(signal);
		}
		if !cli.wait {
			return Ok(ExitCode::SUCCESS);
		}
	}

	// Set if the command's input ended early because we couldn't read ours.
	let mut input_error = None;
	match (&mut terminal, &signals) {
		(Some(terminal), Some(signals)) => match terminal.relay(signals, &supervisor, supervisor_pid) {
			// Our output went away; leaving hangs up the command's terminal.
			Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(ExitCode::from(128 + SIGPIPE as u8)),
			Err(e) => return Err(format!("cannot relay the terminal: {e}")),
			Ok(tty::Relayed::Abandoned(signal)) => {
				sys::die_by_signal(signal);
				return Ok(ExitCode::from(128 + signal as u8));
			},
			Ok(tty::Relayed::Finished { input_error: error }) => input_error = error,
		},
		(None, Some(signals)) => {
			forward_signals_until_readable(signals, &supervisor, supervisor_pid).map_err(lost)?;
		},
		(_, None) => {},
	}
	let (outcome, cleanup_error) = match protocol::receive::<Report>(&supervisor).map_err(lost)? {
		(Report::Exited { outcome, cleanup_error }, _) => (outcome, cleanup_error),
		(report, _) => return Err(format!("unexpected report from the supervisor: {report:?}")),
	};
	wait_for_hangup(&supervisor);
	if cleanup_error.is_none() && spec.removes_after(outcome.status()) {
		launchd::wait_until_unloaded(&service);
	}

	// The job's own log only has something in it if the supervisor had trouble.
	if spec.stdio != Stdio::Job && fs::metadata(&log).is_ok_and(|log| log.len() == 0) {
		let _ = fs::remove_file(&log);
	}

	if cli.wait && !cli.quiet {
		let _ = io::stderr().write_all(summary(&outcome).as_bytes());
	}
	if let Some(error) = cleanup_error {
		note!("launchd-run: the command finished, but its unit couldn't be removed: {error}");
		note!("Remove it with: launchctl bootout {service}");
	} else if !cli.quiet && !outcome.status().success() && launchd::is_loaded(&service)? {
		note!("The failed unit is still loaded; remove it with: launchctl bootout {service}");
	}
	if let Some(error) = input_error {
		note!("launchd-run: cannot read our stdin, so the command's input was cut short: {error}");
		if outcome.status().success() {
			return Ok(ExitCode::FAILURE);
		}
	}
	Ok(exit_code(&outcome))
}

/// Passes our signals on to the supervisor until it has something to say.
fn forward_signals_until_readable(signals: &Signals, supervisor: &UnixStream, supervisor_pid: i32) -> io::Result<()> {
	loop {
		let (readable, _) = sys::wait_ready(&[supervisor.as_raw_fd(), signals.descriptor()], &[], None)?;
		signals.drain().into_iter().for_each(|signal| sys::send_signal(supervisor_pid, signal));
		if readable[0] {
			return Ok(());
		}
	}
}

/// Waits for the supervisor to exit, at which point launchd can unload the job.
fn wait_for_hangup(supervisor: &UnixStream) {
	// It has nothing more to say, so any result at all means it's gone.
	let _ = protocol::receive::<Report>(supervisor);
}

/// Exits the way a shell would report the command's fate.
fn exit_code(outcome: &Outcome) -> ExitCode {
	let status = outcome.status();
	let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
	ExitCode::from(code as u8)
}

/// The block `systemd-run --wait` prints, as far as we can know the same things.
fn summary(outcome: &Outcome) -> String {
	let status = outcome.status();
	let (result, terminated) = match (status.code(), status.signal()) {
		(Some(0), _) => ("success", "status=0".to_string()),
		(Some(code), _) => ("exit-code", format!("status={code}")),
		(None, signal) => ("signal", format!("signal={}", signal.unwrap_or(0))),
	};

	format!(
		"Finished with result: {result}\n\
		 Main process terminated with: {terminated}\n\
		 Service runtime: {:.3}s\n\
		 CPU time consumed: {:.3}s\n\
		 Peak memory of largest process: {:.1}M\n",
		outcome.runtime.as_secs_f64(),
		outcome.cpu_time.as_secs_f64(),
		outcome.peak_memory as f64 / f64::from(1 << 20),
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

fn current_directory() -> Result<PathBuf, String> {
	env::current_dir().map_err(|e| format!("cannot find the current directory: {e}"))
}

fn job_spec(cli: &Cli, domain: Domain) -> Result<JobSpec, String> {
	let working_directory = if cli.same_dir {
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
		(true, false) => Stdio::Terminal,
		(true, true) if on_a_terminal => Stdio::Terminal,
		(_, true) => Stdio::Client,
		(false, false) => Stdio::Job,
	};

	let mut environment: Vec<(OsString, OsString)> =
		cli.setenv.iter().map(|s| environment_assignment(s)).collect::<Result<_, _>>()?;
	// The terminal type is a property of the terminal we're handing over.
	if stdio == Stdio::Terminal && !environment.iter().any(|(name, _)| name == "TERM") {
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
		remove_on_success: !cli.remain_after_exit,
		remove_on_failure: cli.collect,
		stop_timeout: DEFAULT_STOP_TIMEOUT,
		abandon_process_group: false,
		stdio,
	})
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

fn job_plist(domain: Domain, unit: &str, log: &Path, socket: &Path, spec: &JobSpec) -> Result<String, String> {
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

	let exit_timeout = (spec.stop_timeout + STOP_TIMEOUT_MARGIN).as_secs();
	job.insert("ExitTimeOut".to_string(), Value::Integer(exit_timeout as i64));

	if let Some(session_type) = domain.session_type() {
		job.insert("LimitLoadToSessionType".to_string(), session_type.into());
	}

	Ok(plist::document(&job))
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
			let watched = [self.listener.as_raw_fd(), signals.descriptor()];
			let (readable, _) = sys::wait_ready(&watched, &[], Some(remaining))?;

			if let Some(&signal) = signals.drain().iter().find(|&&signal| signal != SIGWINCH) {
				return Ok(Accepted::Signal(signal));
			}
			if readable[0] {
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
