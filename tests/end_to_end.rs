//! These drive the real launchd in your session, so they're ignored by default:
//!
//!     cargo test -- --include-ignored

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_launchd-run");

/// A unit name, and a scratch `HOME` to keep its log in. Cleans up both when dropped.
#[derive(Debug)]
struct Unit {
	name: String,
	home: PathBuf,
}

impl Unit {
	fn new(tag: &str) -> Self {
		let name = format!("launchd-run-test.{tag}.{}", std::process::id());
		let home = std::env::temp_dir().join(&name);
		fs::create_dir_all(&home).unwrap();
		let home = home.canonicalize().unwrap();
		Self { name, home }
	}

	fn command(&self, arguments: &[&str]) -> Command {
		let mut command = Command::new(BIN);
		command.args(["--unit", &self.name]).args(arguments).env("HOME", &self.home);
		reset_signals(&mut command);
		command
	}

	fn run(&self, arguments: &[&str]) -> Output {
		self.command(arguments).output().unwrap()
	}

	fn log_path(&self) -> PathBuf {
		self.home.join(format!("Library/Logs/launchd-run/{}.log", self.name))
	}

	fn log(&self) -> String {
		fs::read_to_string(self.log_path()).unwrap_or_default()
	}

	fn service(&self) -> String {
		let stdout = |program: &str, argument: &str| {
			let output = Command::new(program).arg(argument).output().unwrap();
			String::from_utf8(output.stdout).unwrap().trim().to_string()
		};
		let domain = match stdout("/bin/launchctl", "managername").as_str() {
			"Aqua" => "gui",
			_ => "user",
		};
		format!("{domain}/{}/{}", stdout("/usr/bin/id", "-u"), self.name)
	}

	fn is_loaded(&self) -> bool {
		launchctl(&["print", &self.service()]).status.success()
	}

	/// The raw wait status of the last run, once it has finished.
	fn last_exit_status(&self) -> Option<i32> {
		let output = launchctl(&["list", &self.name]);
		let listing = String::from_utf8(output.stdout).unwrap();
		if listing.contains("\"PID\"") {
			return None;
		}
		let line = listing.lines().find(|line| line.contains("\"LastExitStatus\""))?;
		line.split('=').nth(1)?.trim().trim_end_matches(';').parse().ok()
	}
}

impl Drop for Unit {
	fn drop(&mut self) {
		if self.is_loaded() {
			launchctl(&["bootout", &self.service()]);
		}
		let _ = fs::remove_dir_all(&self.home);
	}
}

/// Whatever ran the tests may have had them ignore some signals, as `cmd &` in a script
/// does, and launchd-run goes along with that.
fn reset_signals(command: &mut Command) {
	unsafe {
		command.pre_exec(|| {
			for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
				libc::signal(signal, libc::SIG_DFL);
			}
			Ok(())
		});
	}
}

fn launchctl(arguments: &[&str]) -> Output {
	Command::new("/bin/launchctl").args(arguments).output().unwrap()
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
	let deadline = Instant::now() + Duration::from_secs(20);
	while !condition() {
		assert!(Instant::now() < deadline, "timed out waiting until {what}");
		sleep(Duration::from_millis(50));
	}
}

fn is_running(pid: &str) -> bool {
	Command::new("/bin/kill").args(["-0", pid]).output().unwrap().status.success()
}

fn stderr(output: &Output) -> String {
	String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
#[ignore = "talks to the real launchd"]
fn runs_detached_then_unloads() {
	let unit = Unit::new("detached");

	let output = unit
		.command(&["-E", "GIVEN=spaced  out & <quoted>", "-E", "PASSED", "sh", "-c"])
		.arg(r#"echo "$GIVEN"; echo "$PASSED"; pwd"#)
		.env("PASSED", "from the caller")
		.output()
		.unwrap();

	assert!(output.status.success(), "{}", stderr(&output));
	assert!(stderr(&output).contains(&format!("Running as unit: {}", unit.name)));
	wait_until("the unit unloads", || !unit.is_loaded());
	let expected = format!("spaced  out & <quoted>\nfrom the caller\n{}\n", unit.home.display());
	assert_eq!(unit.log(), expected);
}

#[test]
#[ignore = "talks to the real launchd"]
fn keeps_failed_units_until_removed() {
	let unit = Unit::new("failed");

	assert!(unit.run(&["sh", "-c", "exit 3"]).status.success());
	wait_until("the command has failed", || unit.last_exit_status() == Some(3 << 8));

	let again = unit.run(&["true"]);
	assert!(!again.status.success());
	assert!(stderr(&again).contains("already exists"), "{}", stderr(&again));
}

#[test]
#[ignore = "talks to the real launchd"]
fn collect_removes_failed_units() {
	let unit = Unit::new("collect");

	assert!(unit.run(&["--collect", "false"]).status.success());
	wait_until("the unit unloads", || !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn remain_after_exit_keeps_successful_units() {
	let unit = Unit::new("remain");

	assert!(unit.run(&["--remain-after-exit", "true"]).status.success());
	wait_until("the command has finished", || unit.last_exit_status() == Some(0));
	assert!(unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn reports_commands_that_cannot_start() {
	let unit = Unit::new("nostart");

	for (arguments, message) in [
		(vec!["no-such-command"], "command not found"),
		(vec!["--working-directory=/nonexistent", "true"], "is not a directory"),
	] {
		let output = unit.run(&arguments);
		assert!(!output.status.success());
		assert!(stderr(&output).contains(message), "{}", stderr(&output));
		wait_until("nothing is left loaded", || !unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn leftover_processes_are_killed_even_if_they_ignore_sigterm() {
	let unit = Unit::new("leftover");

	assert!(unit.run(&["sh", "-c", r#"(trap "" TERM; exec sleep 60) & echo $!"#]).status.success());
	wait_until("the unit unloads", || !unit.is_loaded());

	let pid = unit.log().trim().to_string();
	assert!(!pid.is_empty());
	wait_until("the leftover process is gone", || !is_running(&pid));
}

#[test]
#[ignore = "talks to the real launchd"]
fn bootout_stops_a_command_that_ignores_sigterm() {
	let unit = Unit::new("stop");

	assert!(unit.run(&["sh", "-c", r#"trap "" TERM; sleep 60 & echo $!; wait"#]).status.success());
	wait_until("the command is up", || unit.log().ends_with('\n'));
	let pid = unit.log().trim().to_string();

	launchctl(&["bootout", &unit.service()]);
	wait_until("the whole unit is gone", || !is_running(&pid) && !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn launchctl_kill_reaches_the_command() {
	let unit = Unit::new("kill");
	let names = ["HUP", "ALRM", "CONT", "INFO", "WINCH"];

	let traps: String = names.iter().map(|name| format!(r#"trap "echo {name}" {name}; "#)).collect();
	let script = format!("{traps} echo up; while :; do sleep 0.1; done");
	assert!(unit.run(&["sh", "-c", &script]).status.success());
	wait_until("the command is up", || unit.log().starts_with("up\n"));

	for name in names {
		launchctl(&["kill", &format!("SIG{name}"), &unit.service()]);
		wait_until(&format!("the command gets SIG{name}"), || unit.log().lines().any(|line| line == name));
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn unusual_umasks_are_fine() {
	for (tag, mask) in [("umask0", 0o000), ("umask277", 0o277)] {
		let unit = Unit::new(tag);
		fs::create_dir_all(unit.log_path().parent().unwrap()).unwrap();

		let mut command = unit.command(&["--quiet", "--collect", "true"]);
		unsafe {
			command.pre_exec(move || {
				libc::umask(mask);
				Ok(())
			});
		}
		let output = command.output().unwrap();

		assert!(output.status.success(), "umask {mask:o}: {}", stderr(&output));
		wait_until("the unit unloads", || !unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn units_killed_by_a_signal_show_it() {
	let unit = Unit::new("bysignal");

	assert!(unit.run(&["sh", "-c", "kill -TERM $$"]).status.success());

	wait_until("launchd records the signal", || unit.last_exit_status() == Some(15));
}

#[test]
#[ignore = "talks to the real launchd"]
fn commands_run_where_asked() {
	let unit = Unit::new("cwd");
	let directory = unit.home.join("sub");
	fs::create_dir(&directory).unwrap();

	for options in [&["--same-dir"][..], &["--working-directory=."]] {
		let output = unit.command(options).args(["/bin/pwd", "-P"]).current_dir(&directory).output().unwrap();
		assert!(output.status.success(), "{}", stderr(&output));
		wait_until("the unit unloads", || !unit.is_loaded());
		assert_eq!(unit.log(), format!("{}\n", directory.display()), "{options:?}");
		fs::remove_file(unit.log_path()).unwrap();
	}
}
