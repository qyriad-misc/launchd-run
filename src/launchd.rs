//! Talking to launchd through `launchctl`.
//!
//! launchctl(1) says the output of `print` is not API, so only exit statuses are used here.

use std::ffi::OsStr;
use std::fmt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use crate::sys;

const LAUNCHCTL: &str = "/bin/launchctl";

/// `launchctl print` exits with this when the service isn't loaded.
const NO_SUCH_SERVICE: i32 = 113;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
	System,
	/// A user's graphical login session.
	Gui(u32),
	/// What a user has without a graphical session, such as over SSH.
	User(u32),
}

impl Domain {
	pub fn detect(user: bool, system: bool) -> Result<Self, String> {
		let uid = sys::effective_uid();

		if system && uid != 0 {
			return Err("--system needs root".to_string());
		}
		if system || (uid == 0 && !user) {
			return Ok(Domain::System);
		}

		let manager = run(&["managername".as_ref()])?;
		let manager = checked("managername", manager)?;
		Ok(match manager.stdout.trim_ascii() {
			b"Aqua" => Domain::Gui(uid),
			_ => Domain::User(uid),
		})
	}

	/// The `LimitLoadToSessionType` a job needs to be accepted into this domain.
	pub fn session_type(self) -> Option<&'static str> {
		match self {
			Domain::User(_) => Some("Background"),
			Domain::System | Domain::Gui(_) => None,
		}
	}

	/// The service target for a job in this domain, such as `gui/501/label`.
	pub fn service(self, label: &str) -> String {
		format!("{self}/{label}")
	}
}

impl fmt::Display for Domain {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Domain::System => write!(f, "system"),
			Domain::Gui(uid) => write!(f, "gui/{uid}"),
			Domain::User(uid) => write!(f, "user/{uid}"),
		}
	}
}

/// Waits, though not forever, for a unit that's being removed to be gone, so that its
/// name is free again. launchd gets to that only some time after its last process exits.
pub fn wait_until_unloaded(service: &str) {
	let deadline = Instant::now() + Duration::from_secs(5);
	// Whoever called has something more important to report than failing to ask.
	while matches!(is_loaded(service), Ok(true)) && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(10));
	}
}

pub fn is_loaded(service: &str) -> Result<bool, String> {
	let output = run(&["print".as_ref(), service.as_ref()])?;
	match output.status.code() {
		Some(0) => Ok(true),
		Some(NO_SUCH_SERVICE) => Ok(false),
		_ => checked("print", output).map(|_| true),
	}
}

pub fn bootstrap(domain: Domain, plist: &Path) -> Result<(), String> {
	let domain = domain.to_string();
	let output = run(&["bootstrap".as_ref(), domain.as_ref(), plist.as_os_str()])?;
	checked("bootstrap", output).map(drop)
}

pub fn bootout(service: &str) -> Result<(), String> {
	let output = run(&["bootout".as_ref(), service.as_ref()])?;
	checked("bootout", output).map(drop)
}

/// `bootout`, for a unit that may be on its way out already: what matters is that it ends
/// up unloaded.
pub fn unload(service: &str) -> Result<(), String> {
	bootout(service).or_else(|error| {
		// Someone else may be unloading it, which fails ours while theirs is under way.
		wait_until_unloaded(service);
		match is_loaded(service) {
			Ok(false) => Ok(()),
			_ => Err(error),
		}
	})
}

fn run(arguments: &[&OsStr]) -> Result<Output, String> {
	Command::new(LAUNCHCTL)
		.args(arguments)
		// So that a Ctrl-C aimed at us doesn't cut launchctl off halfway.
		.process_group(0)
		.output()
		.map_err(|e| format!("cannot run {LAUNCHCTL}: {e}"))
}

fn checked(subcommand: &str, output: Output) -> Result<Output, String> {
	if output.status.success() {
		return Ok(output);
	}

	let stderr = String::from_utf8_lossy(&output.stderr);
	// The first line says what failed; the rest is advice about running as root.
	let reason = stderr.lines().next().unwrap_or("no error message");
	Err(format!("launchctl {subcommand} failed ({}): {reason}", output.status))
}
