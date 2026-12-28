//! What launchd actually starts. It takes the job from the client, forks the supervisor,
//! and then becomes the command, so that the command is launchd's own job process, with
//! launchd-run nowhere among its ancestors. That matters because macOS shows a process
//! with an ad-hoc signed ancestor less of the network (as of macOS 27, `arp -an` comes
//! back empty), and locally built programs, this one included, are signed that way.
//!
//! The supervisor stands beside the command rather than above it, looking after it in the
//! ways launchd doesn't: reporting back, killing leftovers for real, and unloading the job
//! once it's done.

use std::ffi::OsString;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::mem;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{self, Command, ExitCode};
use std::thread;
use std::time::{Duration, Instant};

use libc::{
	SIGALRM, SIGCONT, SIGHUP, SIGINFO, SIGINT, SIGKILL, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH, c_int, pid_t,
};
use serde::Serialize;

use crate::client::PLIST_NAME;
use crate::launchd;
use crate::protocol::{self, Ending, FinishReport, JobSpec, Outcome, StartReport, StdioTarget};
use crate::sys::{self, ExitWatch, Forked, Members, Signals};

pub const SUBCOMMAND: &str = "__supervise";

/// What the supervisor passes on to the command. While a delayed one is waiting, only
/// those that ask it to stop mean anything.
const PASSED_ON: [c_int; 10] =
	[SIGALRM, SIGCONT, SIGHUP, SIGINFO, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH];

pub fn main(arguments: &[OsString]) -> Result<ExitCode, String> {
	let [socket, service] = arguments else {
		return Err(format!("{SUBCOMMAND} is only for launchd to use"));
	};
	let service = service.to_str().ok_or("the service target isn't UTF-8")?;

	let client = match UnixStream::connect(socket) {
		Ok(client) => client,
		// The socket is there with nothing listening, so launchd-run was killed before it
		// could hand us the job.
		Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
			abandon(Path::new(socket), service);
			return Err(format!("the launchd-run that created {service} went away before handing over its command"));
		},
		Err(e) => {
			return Err(format!(
				"cannot reach the launchd-run that created {service} ({e}); transient units can't be restarted"
			));
		},
	};
	// Whoever is listening there gets to choose what we run.
	match sys::peer_uid(&client) {
		Ok(uid) if uid == sys::effective_uid() => {},
		Ok(uid) => return Err(format!("refusing a job for {service} from user {uid}")),
		Err(e) => return Err(format!("cannot tell who is offering a job for {service}: {e}")),
	}
	let (spec, descriptors) = match protocol::receive::<JobSpec>(&client) {
		Ok(received) => received,
		Err(e) => {
			// The client went away before telling us what to do, so nobody wants this job.
			abandon(Path::new(socket), service);
			return Err(format!("cannot receive the job: {e}"));
		},
	};

	let mut client = Some(client);
	if let Some(delay) = spec.delay {
		if let Err(message) = check_working_directory(&spec).and_then(|()| resource_limits(&spec).map(drop)) {
			return fail_to_start(client, service, &spec, message);
		}
		// Until the command takes over, a `launchctl bootout` mustn't just kill us.
		let signals = Signals::catch(&PASSED_ON).map_err(|e| format!("cannot set up signal handling: {e}"))?;
		// Nobody stays around for a delayed command, so it's reported right away.
		report(client.take().as_ref(), &StartReport::Scheduled { delay });

		// Handing the signals back turns up any that arrived at the last moment.
		if !sleep_unless_stopped(delay, &signals)? || signals.release().into_iter().any(asks_to_stop) {
			// If it's `launchctl bootout` stopping us, the job is already on its way out.
			let _ = launchd::bootout(service);
			return Ok(ExitCode::SUCCESS);
		}
	}

	// Taken now, so that it's held from before the command runs; the supervisor inherits it.
	let claim = match NameClaim::take(&spec.name_lock) {
		Ok(claim) => claim,
		Err(e) => {
			let message = format!("cannot lock {}: {e}", spec.name_lock.display());
			return fail_to_start(client, service, &spec, message);
		},
	};
	let (job, group) = (process::id() as pid_t, sys::process_group());
	let (mut link, supervisors_link) =
		UnixStream::pair().map_err(|e| format!("cannot make a pair of sockets: {e}"))?;
	match sys::fork_orphan() {
		Ok(Forked::Orphan) => {
			drop(link);
			// The command's alone: holding them would keep a pipeline from seeing EOF.
			drop(descriptors);
			return supervise(job, group, supervisors_link, client, service, &spec, claim);
		},
		Ok(Forked::Original) => {
			drop((supervisors_link, client));
			// The supervisor's to give up. Our hold on it goes when we exec.
			mem::forget(claim);
		},
		Err(e) => return fail_to_start(client, service, &spec, format!("cannot fork the supervisor: {e}")),
	}

	// It has to be watching us before we're something else.
	if link.read_exact(&mut [0]).is_err() {
		// It has said what's wrong, to whoever needed to know.
		return Ok(ExitCode::FAILURE);
	}
	// By now our output may be the client's, so it's for the supervisor to say what's wrong.
	let failure = become_command(&spec, descriptors);
	link.write_all(failure.as_bytes()).map_err(|e| format!("{failure}\nand the supervisor wasn't listening: {e}"))?;
	// Exiting is what shows the unit as failed, so the reason should be in its log by then.
	// The supervisor hangs up once it's there.
	let _ = link.shutdown(Shutdown::Write).and_then(|()| link.read_to_end(&mut Vec::new()));
	Ok(ExitCode::FAILURE)
}

/// Looks after the command, which the job process at the far end of `link` is about to
/// become.
fn supervise(
	job: pid_t,
	group: pid_t,
	mut link: UnixStream,
	client: Option<UnixStream>,
	service: &str,
	spec: &JobSpec,
	claim: NameClaim,
) -> Result<ExitCode, String> {
	let (signals, exit) = match stand_aside_and_watch(job) {
		Ok(watching) => watching,
		Err(message) => return fail_to_start(client, service, spec, message),
	};
	// The command starts as soon as the job hears from us. If the job is already gone,
	// `exit` will say so.
	let started = Instant::now();
	let _ = link.write_all(&[0]);

	// A successful exec closes the job's end; a failed one says why first. An error here
	// would mean the job died, which `exit` tells us about too.
	let mut failure = String::new();
	let _ = link.read_to_string(&mut failure);
	if !failure.is_empty() {
		return fail_to_start(client, service, spec, failure);
	}
	report(client.as_ref(), &StartReport::Started { supervisor_pid: process::id() as pid_t });

	let members = match spec.stdio {
		StdioTarget::Terminal => Members::Session(job),
		StdioTarget::Log | StdioTarget::Client => Members::Group(group),
	};
	let outcome = wait(members, spec, &signals, &exit, started)?;

	let remove = spec.removes_after(outcome.ending);
	let cleanup_error = remove.then(|| launchd::unload(service).err()).flatten();
	// The command's fate gets reported either way.
	if let Some(error) = &cleanup_error {
		eprintln!("launchd-run: {error}");
	}
	// We're through with the unit's name, which the client may want again right away.
	drop(claim);
	report(client.as_ref(), &FinishReport { outcome, cleanup_error });
	Ok(ExitCode::SUCCESS)
}

/// A lock on the unit's name, held while its supervisor may still act on it. launchd
/// lets the name go as soon as the command exits, but launchd-run waits for this before
/// using it again. Dropping it removes the file.
#[derive(Debug)]
struct NameClaim<'a> {
	path: &'a Path,
	_lock: File,
}

impl<'a> NameClaim<'a> {
	fn take(path: &'a Path) -> io::Result<Self> {
		let lock = File::options().write(true).create(true).truncate(false).open(path)?;
		// launchd-run has to be able to open it, whatever `-p Umask=` says.
		lock.set_permissions(Permissions::from_mode(0o600))?;
		lock.lock()?;
		Ok(Self { path, _lock: lock })
	}
}

impl Drop for NameClaim<'_> {
	fn drop(&mut self) {
		if let Err(e) = fs::remove_file(self.path) {
			eprintln!("launchd-run: cannot remove {}: {e}", self.path.display());
		}
	}
}

fn stand_aside_and_watch(job: pid_t) -> Result<(Signals, ExitWatch), String> {
	// Out of the job's process group, so that what's sent to the command's passes us by.
	sys::new_session().map_err(|e| format!("cannot give the supervisor a session: {e}"))?;
	let signals = Signals::catch(&PASSED_ON).map_err(|e| format!("cannot set up signal handling: {e}"))?;
	let exit = ExitWatch::new(job).map_err(|e| format!("cannot watch the command: {e}"))?;
	Ok((signals, exit))
}

/// Unloads a unit that nobody is going to give a command, and removes what its
/// launchd-run left behind, if it was killed too abruptly to do that itself.
fn abandon(socket: &Path, service: &str) {
	if let Some(directory) = socket.parent() {
		// Only what launchd-run put there; anything else keeps the directory.
		let removals =
			[fs::remove_file(socket), fs::remove_file(directory.join(PLIST_NAME)), fs::remove_dir(directory)];
		for error in removals.into_iter().filter_map(Result::err) {
			if error.kind() != io::ErrorKind::NotFound {
				eprintln!("launchd-run: cannot clean up {}: {error}", directory.display());
			}
		}
	}
	// We're the job, which unloading sends a SIGTERM, and we've still to say why.
	sys::ignore_signal(SIGTERM);
	if let Err(e) = launchd::bootout(service) {
		eprintln!("launchd-run: {e}");
	}
}

/// Tells the client, if there still is one.
fn report(client: Option<&UnixStream>, report: &impl Serialize) {
	if let Some(client) = client {
		// It may well have left, which is fine.
		let _ = protocol::send(client, report, &[]);
	}
}

/// With a client to tell, leaves nothing behind. Without one, the failure is like any
/// other: logged, and visible on the unit unless it's to be collected.
fn fail_to_start(
	client: Option<UnixStream>,
	service: &str,
	spec: &JobSpec,
	message: String,
) -> Result<ExitCode, String> {
	// We may be the job, which unloading sends a SIGTERM.
	sys::ignore_signal(SIGTERM);
	if client.is_some() {
		// Unloaded first, so that if that fails too it can be said along with the rest.
		let message = match launchd::unload(service) {
			Ok(()) => message,
			Err(e) => format!("{message}\nand its unit couldn't be removed: {e}"),
		};
		report(client.as_ref(), &StartReport::Failed(message));
		return Ok(ExitCode::FAILURE);
	}

	// Said here, not returned, so that it's said while the job still waits to hear it.
	eprintln!("launchd-run: {message}");
	if spec.remove_on_failure {
		launchd::unload(service)?;
	}
	Ok(ExitCode::FAILURE)
}

/// Returns false if a signal asked us to stop first.
fn sleep_unless_stopped(delay: Duration, signals: &Signals) -> Result<bool, String> {
	// `None` for a delay too long to express as a point in time.
	let until = Instant::now().checked_add(delay);
	loop {
		let remaining = until.map(|until| until.saturating_duration_since(Instant::now()));
		if remaining == Some(Duration::ZERO) {
			return Ok(true);
		}
		sys::wait_ready([Some(signals.descriptor())], [], remaining).map_err(|e| format!("cannot sleep: {e}"))?;
		// SIGHUP and the rest mean things to a running command, which there isn't yet.
		if signals.drain().into_iter().any(asks_to_stop) {
			return Ok(false);
		}
	}
}

fn asks_to_stop(signal: c_int) -> bool {
	matches!(signal, SIGINT | SIGQUIT | SIGTERM)
}

fn check_working_directory(spec: &JobSpec) -> Result<(), String> {
	let directory = spec.working_directory.display();
	if !spec.working_directory.is_dir() {
		return Err(format!("working directory {directory} is not a directory"));
	}
	sys::check_access(&spec.working_directory, libc::X_OK)
		.map_err(|e| format!("cannot enter working directory {directory}: {e}"))
}

/// What to hand setrlimit(2) for each limit asked for, given the ones we have, which the
/// command would otherwise inherit.
fn resource_limits(spec: &JobSpec) -> Result<Vec<(c_int, libc::rlimit)>, String> {
	let root = sys::effective_uid() == 0;
	spec.limits
		.iter()
		.map(|(&resource, &limit)| {
			let name = resource.name();
			let now = sys::resource_limit(resource.rlimit()).map_err(|e| format!("cannot read the {name} limit: {e}"))?;
			let hard = limit.hard.unwrap_or(now.rlim_max);
			if hard > now.rlim_max && !root {
				let most = now.rlim_max;
				return Err(format!("cannot set HardResourceLimits.{name}={hard}: only root can raise it above {most}"));
			}
			// A hard limit given alone brings the soft one down with it, if need be.
			let soft = limit.soft.unwrap_or_else(|| now.rlim_cur.min(hard));
			if soft > hard {
				return Err(format!("cannot set SoftResourceLimits.{name}={soft}: the hard limit is {hard}"));
			}
			Ok((resource.rlimit(), libc::rlimit { rlim_cur: soft, rlim_max: hard }))
		})
		.collect()
}

fn cannot_run(spec: &JobSpec, error: &io::Error) -> String {
	let mut message = format!("cannot run {}: {error}", spec.program.display());
	if error.kind() == io::ErrorKind::NotFound && spec.program.exists() {
		message.push_str(" (is the interpreter on its #! line there?)");
	}
	if !spec.limits.is_empty() && matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EPERM)) {
		message.push_str(" (while setting the resource limits given with -p)");
	}
	message
}

/// Replaces this process with the command, so only returns to say why that failed.
fn become_command(spec: &JobSpec, descriptors: Vec<OwnedFd>) -> String {
	match command_for(spec, descriptors) {
		Ok(mut command) => cannot_run(spec, &command.exec()),
		Err(message) => message,
	}
}

fn command_for(spec: &JobSpec, descriptors: Vec<OwnedFd>) -> Result<Command, String> {
	// Checked separately, because exec errors don't say which of the two was the problem.
	check_working_directory(spec)?;

	let mut command = Command::new(&spec.program);
	command
		.arg0(&spec.argv0)
		.args(&spec.arguments)
		.envs(spec.environment.iter().map(|(name, value)| (name, value)))
		.current_dir(&spec.working_directory);

	let wrong_count = |received: Vec<OwnedFd>| format!("received {} descriptors", received.len());
	match spec.stdio {
		StdioTarget::Log => {},
		StdioTarget::Client => {
			let [stdin, stdout, stderr] = <[OwnedFd; 3]>::try_from(descriptors).map_err(wrong_count)?;
			command.stdin(stdin).stdout(stdout).stderr(stderr);
		},
		StdioTarget::Terminal => {
			let [terminal] = <[OwnedFd; 1]>::try_from(descriptors).map_err(wrong_count)?;
			let copy = || terminal.try_clone().map_err(|e| format!("cannot duplicate the terminal: {e}"));
			command.stdin(copy()?).stdout(copy()?).stderr(terminal);
			sys::start_session_on_stdin(&mut command);
		},
	}
	// Last, so that a low NPROC can't get in the way of setting up the session.
	sys::limit_resources(&mut command, resource_limits(spec)?);
	Ok(command)
}

/// Waits for the command to exit, passing our signals on, then cleans up after it.
///
/// Unless it has a terminal of its own, the command is in the process group launchd gave
/// the job, so that even if we're killed outright, launchd still knows what to stop.
fn wait(
	members: Members,
	spec: &JobSpec,
	signals: &Signals,
	exit: &ExitWatch,
	started: Instant,
) -> Result<Outcome, String> {
	// Set once we've been asked to stop: when everything has to be gone by.
	let mut stop_by: Option<Instant> = None;
	let mut killed = false;

	let wait_status = loop {
		if let Some(status) = exit.status().map_err(|e| format!("cannot wait for the command: {e}"))? {
			break status;
		}

		let timeout = stop_by.filter(|_| !killed).map(|at| at.saturating_duration_since(Instant::now()));
		sys::wait_ready([Some(signals.descriptor()), Some(exit.descriptor())], [], timeout)
			.map_err(|e| format!("cannot wait for signals: {e}"))?;

		for signal in signals.drain() {
			sys::signal_other_members(members, signal);
			// SIGTERM asks the unit to stop, so it comes with a deadline.
			if signal == SIGTERM {
				// A stopped process can't act on it until it's continued.
				sys::signal_other_members(members, SIGCONT);
				stop_by.get_or_insert_with(|| Instant::now() + spec.stop_timeout);
			}
		}

		if !killed && stop_by.is_some_and(|at| Instant::now() >= at) {
			sys::signal_other_members(members, SIGKILL);
			killed = true;
		}
	};

	let runtime = started.elapsed();
	if !spec.abandon_process_group {
		// A stop that's under way keeps its deadline.
		let kill_at = stop_by.unwrap_or_else(|| Instant::now() + spec.stop_timeout);
		terminate_leftovers(members, kill_at);
	}

	Ok(Outcome { ending: Ending::from_wait_status(wait_status), runtime })
}

/// What systemd does with the rest of a unit's cgroup once the main process is gone.
/// launchd only sends these a SIGTERM, and never follows up.
fn terminate_leftovers(members: Members, kill_at: Instant) {
	if sys::other_members(members).is_empty() {
		return;
	}
	sys::signal_other_members(members, SIGTERM);
	// So that stopped ones get to act on it, as systemd.kill(5) has it.
	sys::signal_other_members(members, SIGCONT);

	while !sys::other_members(members).is_empty() {
		if Instant::now() >= kill_at {
			sys::signal_other_members(members, SIGKILL);
			return;
		}
		thread::sleep(Duration::from_millis(20));
	}
}
