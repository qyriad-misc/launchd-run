//! These drive the real launchd in your session, so they're ignored by default:
//!
//!     cargo test -- --include-ignored

use std::fs;
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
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

#[track_caller]
fn wait_for_exit(child: &mut Child) -> ExitStatus {
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		if let Some(status) = child.try_wait().unwrap() {
			return status;
		}
		assert!(Instant::now() < deadline, "timed out waiting for launchd-run to exit");
		sleep(Duration::from_millis(50));
	}
}

#[track_caller]
fn signal(child: &Child, name: &str) {
	let status = Command::new("/bin/kill").args([name, &child.id().to_string()]).status().unwrap();
	assert!(status.success());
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
fn wait_passes_on_the_exit_status() {
	let unit = Unit::new("wait");

	let output = unit.run(&["--wait", "sh", "-c", "exit 7"]);
	assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
	assert!(stderr(&output).contains("Finished with result: exit-code"), "{}", stderr(&output));
	assert!(stderr(&output).contains("Main process terminated with: status=7"), "{}", stderr(&output));
}

#[test]
#[ignore = "talks to the real launchd"]
fn wait_reports_signals_as_a_shell_would() {
	let unit = Unit::new("signal");

	let output = unit.run(&["--wait", "--collect", "sh", "-c", "kill -TERM $$"]);
	assert_eq!(output.status.code(), Some(128 + 15), "{}", stderr(&output));
	assert!(stderr(&output).contains("Main process terminated with: signal=15"), "{}", stderr(&output));
}

#[test]
#[ignore = "talks to the real launchd"]
fn unit_name_is_free_again_as_soon_as_wait_returns() {
	let unit = Unit::new("reuse");

	for _ in 0..10 {
		let output = unit.run(&["--wait", "--quiet", "true"]);
		assert!(output.status.success(), "{}", stderr(&output));
		assert_eq!(stderr(&output), "");
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn stopping_a_waited_on_unit_is_reported_cleanly() {
	let unit = Unit::new("stopwait");

	let waiting = unit
		.command(&["--wait", "sh", "-c", "echo up; exec sleep 60"])
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	wait_until("the command is up", || unit.log() == "up\n");
	launchctl(&["bootout", &unit.service()]);

	let output = waiting.wait_with_output().unwrap();
	assert_eq!(output.status.code(), Some(128 + 15), "{}", stderr(&output));
	// It was unloaded, so there's nothing to tell the user to remove.
	assert!(!stderr(&output).contains("still loaded"), "{}", stderr(&output));
	wait_until("the unit unloads", || !unit.is_loaded());
	// The supervisor's own complaints would land here too.
	assert_eq!(unit.log(), "up\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn interrupting_wait_leaves_no_temporary_files() {
	let unit = Unit::new("tmpdir");
	// Short enough for a socket path, or we'd fall back to /tmp and test nothing.
	let temporary = PathBuf::from(format!("/tmp/lr-test.{}", std::process::id()));
	fs::create_dir_all(&temporary).unwrap();
	let entries = || fs::read_dir(&temporary).unwrap().count();

	let mut client = unit
		.command(&["--wait", "--quiet", "sh", "-c", "echo up; exec sleep 60"])
		.env("TMPDIR", &temporary)
		.spawn()
		.unwrap();
	wait_until("the command is up", || unit.log() == "up\n");
	signal(&client, "-INT");

	assert_eq!(wait_for_exit(&mut client).signal(), Some(2));
	assert_eq!(entries(), 0);
	// Only the waiting was interrupted.
	assert!(unit.is_loaded());
	fs::remove_dir(&temporary).unwrap();
}

#[test]
#[ignore = "talks to the real launchd"]
fn pipe_connects_all_three_streams() {
	let unit = Unit::new("pipe");

	let mut child = unit
		.command(&["--pipe", "--quiet", "sh", "-c", "read line; echo \"out: $line\"; echo err >&2"])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(b"hello\n").unwrap();
	let output = child.wait_with_output().unwrap();

	assert!(output.status.success(), "{}", stderr(&output));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "out: hello\n");
	assert_eq!(stderr(&output), "err\n");
	// Nothing went wrong, so there's no log to keep.
	assert!(!unit.log_path().exists());
}

#[test]
#[ignore = "talks to the real launchd"]
fn pipe_delivers_sigpipe_in_a_pipeline() {
	let unit = Unit::new("sigpipe");

	let script = format!(r#"'{BIN}' --unit {} --collect --pipe --quiet yes | head -n 1"#, unit.name);
	let output = Command::new("/bin/sh").args(["-c", &script]).env("HOME", &unit.home).output().unwrap();

	assert_eq!(String::from_utf8_lossy(&output.stdout), "y\n");
	assert_eq!(stderr(&output), "");
}

#[test]
#[ignore = "talks to the real launchd"]
fn signals_to_an_attached_client_reach_the_whole_command() {
	let unit = Unit::new("forward");

	// The shell outlives its own SIGINT unless its child dies of one too. Some shells
	// become their last command instead of waiting for it, so `sleep` isn't the last.
	let mut client = unit
		.command(&["--pipe", "--quiet", "--collect", "/bin/sh", "-c", "echo up; sleep 60; :"])
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut up = [0; 3];
	client.stdout.as_mut().unwrap().read_exact(&mut up).unwrap();

	let pid = client.id().to_string();
	assert!(Command::new("/bin/kill").args(["-INT", &pid]).status().unwrap().success());
	let status = client.wait().unwrap();

	assert_eq!(status.code(), Some(128 + 2));
	wait_until("the unit unloads", || !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn signals_that_were_ignored_stay_ignored() {
	let unit = Unit::new("ignored");

	let mut command = unit.command(&["--pipe", "--quiet", "--collect", "sh", "-c", "echo up; sleep 1; echo done"]);
	command.stdout(Stdio::piped());
	// As `nohup` does for SIGHUP, and shells do for SIGINT in the background.
	unsafe {
		command.pre_exec(|| {
			libc::signal(libc::SIGINT, libc::SIG_IGN);
			Ok(())
		});
	}
	let mut client = command.spawn().unwrap();
	let mut up = [0; 3];
	client.stdout.as_mut().unwrap().read_exact(&mut up).unwrap();
	signal(&client, "-INT");

	let output = client.wait_with_output().unwrap();
	assert_eq!(output.status.code(), Some(0));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "done\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn user_signals_to_an_attached_client_reach_the_command() {
	let unit = Unit::new("usr1");

	let mut client = unit
		.command(&["--pipe", "--quiet", "--collect", "sh", "-c"])
		.arg(r#"trap "echo got it; exit 0" USR1; echo up; sleep 60 & wait"#)
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut up = [0; 3];
	client.stdout.as_mut().unwrap().read_exact(&mut up).unwrap();
	signal(&client, "-USR1");

	let output = client.wait_with_output().unwrap();
	assert_eq!(output.status.code(), Some(0));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "got it\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn interrupting_at_any_point_leaves_nothing_loaded() {
	let unit = Unit::new("startup");

	for delay in [0, 3, 6, 10, 15, 20, 30, 45, 70, 120] {
		let mut client = unit.command(&["--pipe", "--quiet", "--collect", "sleep", "60"]).spawn().unwrap();
		sleep(Duration::from_millis(delay));
		signal(&client, "-INT");

		let status = wait_for_exit(&mut client);
		assert!(status.signal() == Some(2) || status.code() == Some(130), "after {delay}ms: {status}");
		wait_until(&format!("nothing is loaded after {delay}ms"), || !unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn failed_units_left_loaded_are_pointed_out() {
	let unit = Unit::new("hint");

	let output = unit.run(&["--pipe", "false"]);

	assert_eq!(output.status.code(), Some(1));
	assert!(stderr(&output).contains("still loaded"), "{}", stderr(&output));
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
