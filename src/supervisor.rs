//! The process launchd actually starts. It runs the command as its child and looks
//! after it in the ways launchd doesn't: reporting back, killing leftovers for real,
//! and unloading the job once it's done.

use std::ffi::OsString;
use std::io;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitCode, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use libc::{
	SIGALRM, SIGCHLD, SIGCONT, SIGHUP, SIGINFO, SIGINT, SIGKILL, SIGQUIT, SIGTERM, SIGUSR1, SIGUSR2, SIGWINCH,
	c_int, pid_t,
};

use crate::launchd;
use crate::protocol::{self, JobSpec, Report};
use crate::sys::{self, Signals};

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

	let client = UnixStream::connect(socket).map_err(|e| {
		format!("cannot reach the launchd-run that created {service} ({e}); transient units can't be restarted")
	})?;
	// Whoever is listening there gets to choose what we run.
	match sys::peer_uid(&client) {
		Ok(uid) if uid == sys::effective_uid() => {},
		Ok(uid) => return Err(format!("refusing a job for {service} from user {uid}")),
		Err(e) => return Err(format!("cannot tell who is offering a job for {service}: {e}")),
	}
	let spec = match protocol::receive::<JobSpec>(&client) {
		Ok((spec, _)) => spec,
		Err(e) => {
			// The client went away before telling us what to do, so nobody wants this job.
			if let Err(cleanup) = launchd::bootout(service) {
				eprintln!("launchd-run: {cleanup}");
			}
			return Err(format!("cannot receive the job: {e}"));
		},
	};

	let mut child = match spawn(&spec) {
		Ok(child) => child,
		Err(message) => {
			// Unloaded first, so that if that fails too it can be said along with the rest.
			let message = match launchd::bootout(service) {
				Ok(()) => message,
				Err(e) => format!("{message}\nand its unit couldn't be removed: {e}"),
			};
			// Failing to report this is harmless; the client notices the hangup.
			let _ = protocol::send(&client, &Report::Failed(message), &[]);
			return Ok(ExitCode::FAILURE);
		},
	};
	let _ = protocol::send(&client, &Report::Started, &[]);

	let status = wait(&mut child, &spec, &signals)?;

	let remove = match status.success() {
		true => spec.remove_on_success,
		false => spec.remove_on_failure,
	};
	if remove {
		// launchd sends us SIGTERM while doing this, which we've already arranged to survive.
		launchd::bootout(service)?;
	}

	// If the unit stays loaded, how we exit is what `launchctl print` will show.
	Ok(exit_like(status))
}

fn spawn(spec: &JobSpec) -> Result<Child, String> {
	let program = spec.program.display();
	let directory = spec.working_directory.display();

	// Checked separately, because exec errors don't say which of the two was the problem.
	if !spec.working_directory.is_dir() {
		return Err(format!("working directory {directory} is not a directory"));
	}
	sys::check_access(&spec.working_directory, libc::X_OK)
		.map_err(|e| format!("cannot enter working directory {directory}: {e}"))?;

	Command::new(&spec.program)
		.arg0(&spec.argv0)
		.args(&spec.arguments)
		.envs(spec.environment.iter().map(|(name, value)| (name, value)))
		.current_dir(&spec.working_directory)
		.spawn()
		.map_err(|e| {
			// It was there when the client looked, so what's missing is something it needs.
			let hint = match e.kind() == io::ErrorKind::NotFound && spec.program.exists() {
				true => " (is the interpreter on its #! line there?)",
				false => "",
			};
			format!("cannot run {program}: {e}{hint}")
		})
}

/// Waits for the command to exit, passing our signals on, then cleans up after it.
///
/// The command shares our process group, so that even if we're killed outright,
/// launchd still sends it a SIGTERM.
fn wait(child: &mut Child, spec: &JobSpec, signals: &Signals) -> Result<ExitStatus, String> {
	let group = sys::process_group();
	// Set once we've been asked to stop: when everything has to be gone by.
	let mut stop_by: Option<Instant> = None;
	let mut killed = false;

	let status = loop {
		if let Some(status) = child.try_wait().map_err(|e| format!("cannot wait for the command: {e}"))? {
			break status;
		}

		let timeout = stop_by.filter(|_| !killed).map(|at| at.saturating_duration_since(Instant::now()));
		sys::wait_readable(&[signals.descriptor()], timeout).map_err(|e| format!("cannot poll: {e}"))?;

		for signal in signals.drain() {
			// SIGCHLD is just the wakeup for `try_wait` above.
			if signal == SIGCHLD {
				continue;
			}
			sys::signal_others_in_group(group, signal);
			// SIGTERM is how launchd asks a job to stop, so it comes with a deadline.
			if signal == SIGTERM {
				// A stopped process can't act on it until it's continued.
				sys::signal_others_in_group(group, SIGCONT);
				stop_by.get_or_insert_with(|| Instant::now() + spec.stop_timeout);
			}
		}

		if !killed && stop_by.is_some_and(|at| Instant::now() >= at) {
			sys::signal_others_in_group(group, SIGKILL);
			killed = true;
		}
	};

	if !spec.abandon_process_group {
		// A stop that's under way keeps its deadline: launchd is counting from when it
		// asked, and kills us soon after.
		let kill_at = stop_by.unwrap_or_else(|| Instant::now() + spec.stop_timeout);
		terminate_leftovers(group, kill_at);
	}

	Ok(status)
}

/// What systemd does with the rest of a unit's cgroup once the main process is gone.
/// launchd only sends these a SIGTERM, and never follows up.
fn terminate_leftovers(group: pid_t, kill_at: Instant) {
	if sys::others_in_group(group).is_empty() {
		return;
	}
	sys::signal_others_in_group(group, SIGTERM);
	// So that stopped ones get to act on it, as systemd.kill(5) has it.
	sys::signal_others_in_group(group, SIGCONT);

	while !sys::others_in_group(group).is_empty() {
		if Instant::now() >= kill_at {
			sys::signal_others_in_group(group, SIGKILL);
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
