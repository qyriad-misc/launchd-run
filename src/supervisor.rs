//! The process launchd actually starts. It runs the command as its child and looks
//! after it in the ways launchd doesn't: reporting back, killing leftovers for real,
//! and unloading the job once it's done.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{self, Child, Command, ExitCode, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use libc::{
	SIGALRM, SIGCHLD, SIGCONT, SIGHUP, SIGINFO, SIGINT, SIGKILL, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH,
	c_int, pid_t,
};
use serde::Serialize;

use crate::client::PLIST_NAME;
use crate::launchd;
use crate::protocol::{self, FinishReport, JobSpec, Outcome, StartReport, StdioTarget};
use crate::sys::{self, Members, Signals};

pub const SUBCOMMAND: &str = "__supervise";

pub fn main(arguments: &[OsString]) -> Result<ExitCode, String> {
	let [socket, service] = arguments else {
		return Err(format!("{SUBCOMMAND} is only for launchd to use"));
	};
	let service = service.to_str().ok_or("the service target isn't UTF-8")?;

	// Before anything else, so a `launchctl bootout` can't catch us unprepared.
	// Everything but SIGCHLD gets passed on to the command.
	let signals = Signals::catch(&[
		SIGCHLD, SIGALRM, SIGCONT, SIGHUP, SIGINFO, SIGINT, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH,
	])
	.map_err(|e| format!("cannot set up signal handling: {e}"))?;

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

	// Nobody stays around for a delayed command, so it's reported right away.
	let mut client = Some(client);
	if let Some(delay) = spec.delay {
		if let Err(message) = check_working_directory(&spec).and_then(|()| resource_limits(&spec).map(drop)) {
			return fail_to_start(client, service, &spec, message);
		}
		report(client.take().as_ref(), &StartReport::Scheduled { delay });

		if !sleep_unless_stopped(delay, &signals)? {
			// If it's `launchctl bootout` stopping us, the job is already on its way out.
			let _ = launchd::bootout(service);
			return Ok(ExitCode::SUCCESS);
		}
	}

	let started = Instant::now();
	let child = match spawn(&spec, descriptors) {
		Ok(child) => child,
		Err(message) => return fail_to_start(client, service, &spec, message),
	};
	report(client.as_ref(), &StartReport::Started { supervisor_pid: process::id() as pid_t });

	let outcome = wait(&child, &spec, &signals, started)?;
	let status = outcome.status();

	let remove = spec.removes_after(status);
	// launchd sends us SIGTERM while doing this, which we've already arranged to survive.
	let cleanup_error = remove.then(|| launchd::bootout(service).err()).flatten();
	// The command's fate gets reported either way.
	if let Some(error) = &cleanup_error {
		eprintln!("launchd-run: {error}");
	}
	report(client.as_ref(), &FinishReport { outcome, cleanup_error });

	// If the unit stays loaded, how we exit is what `launchctl print` will show.
	Ok(exit_like(status))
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
	if client.is_some() {
		// Unloaded first, so that if that fails too it can be said along with the rest.
		let message = match launchd::bootout(service) {
			Ok(()) => message,
			Err(e) => format!("{message}\nand its unit couldn't be removed: {e}"),
		};
		report(client.as_ref(), &StartReport::Failed(message));
		return Ok(ExitCode::FAILURE);
	}

	if spec.remove_on_failure {
		eprintln!("launchd-run: {message}");
		launchd::bootout(service)?;
		return Ok(ExitCode::FAILURE);
	}
	Err(message)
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
		if signals.drain().iter().any(|&signal| matches!(signal, SIGINT | SIGQUIT | SIGTERM)) {
			return Ok(false);
		}
	}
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

/// Takes the client's descriptors by value, so that our copies are closed once the command
/// has them. Holding on to them would keep the far end of a pipeline from seeing EOF.
fn spawn(spec: &JobSpec, descriptors: Vec<OwnedFd>) -> Result<Child, String> {
	// Checked separately, because exec errors don't say which of the two was the problem.
	check_working_directory(spec)?;

	let mut command = Command::new(&spec.program);
	command
		.arg0(&spec.argv0)
		.args(&spec.arguments)
		.envs(spec.environment.iter().map(|(name, value)| (name, value)))
		.current_dir(&spec.working_directory);
	sys::limit_resources(&mut command, resource_limits(spec)?);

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

	command.spawn().map_err(|e| cannot_run(spec, &e))
}

/// Waits for the command to exit, passing our signals on, then cleans up after it.
///
/// Unless it has a terminal of its own, the command shares our process group, so that
/// even if we're killed outright, launchd still sends it a SIGTERM.
fn wait(child: &Child, spec: &JobSpec, signals: &Signals, started: Instant) -> Result<Outcome, String> {
	// wait4 instead of `Child::wait`, which can't report resource usage.
	let pid = child.id() as pid_t;
	let members = match spec.stdio {
		StdioTarget::Terminal => Members::Session(pid),
		StdioTarget::Log | StdioTarget::Client => Members::Group(sys::process_group()),
	};
	// Set once we've been asked to stop: when everything has to be gone by.
	let mut stop_by: Option<Instant> = None;
	let mut killed = false;

	let (wait_status, usage) = loop {
		if let Some(exited) = sys::try_wait(pid).map_err(|e| format!("cannot wait for the command: {e}"))? {
			break exited;
		}

		let timeout = stop_by.filter(|_| !killed).map(|at| at.saturating_duration_since(Instant::now()));
		sys::wait_ready([Some(signals.descriptor())], [], timeout)
			.map_err(|e| format!("cannot wait for signals: {e}"))?;

		for signal in signals.drain() {
			// SIGCHLD is just the wakeup for `try_wait` above.
			if signal == SIGCHLD {
				continue;
			}
			sys::signal_other_members(members, signal);
			// SIGTERM is how launchd asks a job to stop, so it comes with a deadline.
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
		// A stop that's under way keeps its deadline: launchd is counting from when it
		// asked, and kills us soon after.
		let kill_at = stop_by.unwrap_or_else(|| Instant::now() + spec.stop_timeout);
		terminate_leftovers(members, kill_at);
	}

	let time = |spent: libc::timeval| Duration::new(spent.tv_sec as u64, spent.tv_usec as u32 * 1000);
	Ok(Outcome {
		wait_status,
		runtime,
		cpu_time: time(usage.ru_utime) + time(usage.ru_stime),
		// Darwin reports this in bytes, unlike Linux's kibibytes.
		peak_memory: usage.ru_maxrss as u64,
	})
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

/// Ends the supervisor the way the command ended.
fn exit_like(status: ExitStatus) -> ExitCode {
	if let Some(signal) = status.signal() {
		// Re-raising a signal that dumps core would make macOS file a crash report
		// against launchd-run, so only the quiet ones are passed on as signals.
		const QUIET: [c_int; 8] = [SIGHUP, SIGINT, SIGKILL, libc::SIGPIPE, libc::SIGALRM, SIGTERM, SIGUSR1, SIGUSR2];
		if QUIET.contains(&signal) {
			sys::die_by_signal(signal);
		}
		return ExitCode::from(128 + signal as u8);
	}

	ExitCode::from(status.code().unwrap_or(1) as u8)
}
