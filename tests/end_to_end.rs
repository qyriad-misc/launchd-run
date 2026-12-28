//! These drive the real launchd in your session, so they're ignored by default:
//!
//!     cargo test -- --include-ignored

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::sleep;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_launchd-run");

/// Long enough that only a hang runs into it, and longer than launchd-run gives a unit to
/// start, so that what it says about that gets seen.
const HUNG: Duration = Duration::from_secs(120);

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
		command.args(["--unit", &self.name]).args(arguments).env("HOME", &self.home).stdin(Stdio::null());
		reset_signals(&mut command);
		command
	}

	fn run(&self, arguments: &[&str]) -> Output {
		collect_output(&mut self.command(arguments))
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
		// As launchd-run itself chooses.
		if unsafe { libc::geteuid() } == 0 {
			return format!("system/{}", self.name);
		}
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

/// A directory in `/tmp`, whose paths are short enough for a socket, which `$TMPDIR`'s
/// may not be. Removed when dropped, along with what's in it.
#[derive(Debug)]
struct ShortDirectory(PathBuf);

impl ShortDirectory {
	fn new(tag: &str) -> Self {
		let path = PathBuf::from(format!("/tmp/lr-{tag}.{}", std::process::id()));
		fs::create_dir_all(&path).unwrap();
		Self(path)
	}

	fn entries(&self) -> usize {
		fs::read_dir(&self.0).unwrap().count()
	}
}

impl Drop for ShortDirectory {
	fn drop(&mut self) {
		let _ = fs::remove_dir_all(&self.0);
	}
}

/// A process to be killed when dropped, for one that nothing else is going to stop.
#[derive(Debug)]
struct Stray<'a>(&'a str);

impl Drop for Stray<'_> {
	fn drop(&mut self) {
		if is_running(self.0) {
			let _ = Command::new("/bin/kill").arg(self.0).status();
		}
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

/// Boots a service out when dropped, for one in a domain `Unit` doesn't look in.
#[derive(Debug)]
struct Bootout(String);

impl Drop for Bootout {
	fn drop(&mut self) {
		launchctl(&["bootout", &self.0]);
	}
}

/// A job definition for a test to load by itself. Nothing in it gets escaped.
fn job_definition(label: &str, arguments: &[&str], more: &str) -> String {
	let arguments: String = arguments.iter().map(|argument| format!("<string>{argument}</string>")).collect();
	format!(
		"<plist version=\"1.0\"><dict><key>Label</key><string>{label}</string><key>RunAtLoad</key><true/>\
		 <key>ProgramArguments</key><array>{arguments}</array>{more}</dict></plist>"
	)
}

/// Connects to a client as its supervisor would. Returns once the client has handed over
/// the job, with its stderr piped. `temporary` becomes the client's `TMPDIR`.
///
/// No real supervisor gets in ahead of us: launchd never starts a job whose output it
/// can't open, as it can't a socket.
#[track_caller]
fn stand_in_for_the_supervisor(unit: &Unit, temporary: &ShortDirectory, arguments: &[&str]) -> (Child, UnixStream) {
	let unopenable = temporary.0.join("unopenable");
	drop(UnixListener::bind(&unopenable).unwrap());
	let redirect = format!("StandardOutPath={}", unopenable.display());
	let mut command = unit.command(&["-p", &redirect]);
	command.args(arguments).env("TMPDIR", &temporary.0).stderr(Stdio::piped());
	let client = command.spawn().unwrap();

	let deadline = Instant::now() + Duration::from_secs(20);
	let mut supervisor = loop {
		let mut entries = fs::read_dir(&temporary.0).unwrap().flatten().map(|entry| entry.path());
		let socket = entries.find(|path| path.is_dir()).map(|directory| directory.join("s"));
		if let Some(Ok(supervisor)) = socket.map(UnixStream::connect) {
			break supervisor;
		}
		assert!(Instant::now() < deadline, "timed out waiting for the client's socket");
		sleep(Duration::from_millis(1));
	};
	supervisor.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
	let mut length = [0; 4];
	supervisor.read_exact(&mut length).unwrap();
	supervisor.read_exact(&mut vec![0; u32::from_le_bytes(length) as usize]).unwrap();
	(client, supervisor)
}

/// Sends a report framed as the supervisor frames them.
fn report(supervisor: &mut UnixStream, json: &str) {
	supervisor.write_all(&u32::try_from(json.len()).unwrap().to_le_bytes()).unwrap();
	supervisor.write_all(json.as_bytes()).unwrap();
}

#[track_caller]
fn wait_until(what: &str, condition: impl Fn() -> bool) {
	wait_up_to(Duration::from_secs(20), what, condition);
}

#[track_caller]
fn wait_up_to(limit: Duration, what: &str, condition: impl Fn() -> bool) {
	let deadline = Instant::now() + limit;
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
		if Instant::now() >= deadline {
			let _ = child.kill();
			panic!("timed out waiting for launchd-run to exit");
		}
		sleep(Duration::from_millis(50));
	}
}

/// `Child::wait_with_output`, except that a child that hangs, or whose output is never
/// closed, fails its test.
#[track_caller]
fn finish(mut child: Child) -> Output {
	fn collect(source: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
		let (sender, receiver) = mpsc::channel();
		std::thread::spawn(move || {
			let mut collected = Vec::new();
			if let Some(mut source) = source {
				source.read_to_end(&mut collected).unwrap();
			}
			// Nobody's listening if the test has given up.
			let _ = sender.send(collected);
		});
		receiver
	}

	drop(child.stdin.take());
	let (stdout, stderr) = (collect(child.stdout.take()), collect(child.stderr.take()));
	let deadline = Instant::now() + HUNG;
	let status = loop {
		if let Some(status) = child.try_wait().unwrap() {
			break status;
		}
		if Instant::now() >= deadline {
			let _ = child.kill();
			panic!("timed out waiting for launchd-run to exit");
		}
		sleep(Duration::from_millis(10));
	};
	let rest = |output: mpsc::Receiver<Vec<u8>>| {
		let left = deadline.saturating_duration_since(Instant::now());
		output.recv_timeout(left).expect("timed out waiting for the output to end")
	};
	Output { status, stdout: rest(stdout), stderr: rest(stderr) }
}

/// `Command::output`, bounded like `finish`. Stdin is left as the command has it.
#[track_caller]
fn collect_output(command: &mut Command) -> Output {
	finish(command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap())
}

/// `Read::read_exact`, except that output that never comes fails the test.
#[track_caller]
fn read_exactly(source: &mut (impl Read + AsRawFd), buffer: &mut [u8]) {
	let deadline = Instant::now() + HUNG;
	let mut filled = 0;
	while filled < buffer.len() {
		let mut wanted = libc::pollfd { fd: source.as_raw_fd(), events: libc::POLLIN, revents: 0 };
		let left = deadline.saturating_duration_since(Instant::now()).as_millis() as libc::c_int;
		assert!(unsafe { libc::poll(&mut wanted, 1, left) } > 0, "timed out waiting for output");
		let read = source.read(&mut buffer[filled..]).unwrap();
		assert!(read > 0, "the output ended early");
		filled += read;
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

	let output = collect_output(
		unit
			.command(&["-E", "GIVEN=spaced  out & <quoted>", "-E", "PASSED", "sh", "-c"])
			.arg(r#"echo "$GIVEN"; echo "$PASSED"; pwd"#)
			.env("PASSED", "from the caller"),
	);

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

	// One that only exec can find fault with.
	let script = unit.home.join("script");
	fs::write(&script, "#!/nonexistent/interpreter\n").unwrap();
	fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
	let script = script.to_str().unwrap();

	for (arguments, message) in [
		(vec!["no-such-command"], "command not found"),
		(vec!["--working-directory=/nonexistent", "true"], "is not a directory"),
		(vec![script], "is the interpreter on its #! line there?"),
		// By then the command's session and terminal are already set up.
		(vec!["--pty", script], "is the interpreter on its #! line there?"),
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
	let names = ["HUP", "QUIT", "ALRM", "CONT", "INFO", "USR1", "USR2", "WINCH"];

	let traps: String = names.iter().map(|name| format!(r#"trap "echo {name}" {name}; "#)).collect();
	// SIGQUIT would dump the core of a sleep that hadn't been told to ignore it.
	let script = format!(r#"{traps} echo up; while :; do (trap "" QUIT; exec sleep 0.1); done"#);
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
		let output = collect_output(&mut command);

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

/// macOS shows a process less of the network if any of its ancestors is ad-hoc signed, as
/// launchd-run may well be, so the command mustn't have it for one.
#[test]
#[ignore = "talks to the real launchd"]
fn the_commands_parent_is_launchd() {
	// The three ways of getting to the command, which differ in what happens just before.
	for (tag, options) in [("parent", &["--wait"][..]), ("parent-pty", &["--pty"]), ("parent-late", &["--on-active=1s"])] {
		let unit = Unit::new(tag);

		let output = unit.run(&[options, &["sh", "-c", "echo $PPID"]].concat());
		assert!(output.status.success(), "{tag}: {}", stderr(&output));

		wait_until("the unit is done with", || !unit.is_loaded());
		let printed = String::from_utf8_lossy(&output.stdout).into_owned() + &unit.log();
		assert_eq!(printed.trim(), "1", "{tag}");
	}
}

/// A command that waits for all of its children mustn't find one it didn't start.
#[test]
#[ignore = "talks to the real launchd"]
fn the_command_starts_with_no_children() {
	// waitpid(2) says -1 when there's nothing to wait for, even a child still running.
	let count = ["/usr/bin/perl", "-MPOSIX", "-e", "print waitpid(-1, WNOHANG), qq(\\n)"];

	for (tag, mode) in [("childless", "--wait"), ("childless-pty", "--pty")] {
		let unit = Unit::new(tag);

		let output = unit.run(&[&[mode][..], &count].concat());
		assert!(output.status.success(), "{tag}: {}", stderr(&output));
		let printed = String::from_utf8_lossy(&output.stdout).into_owned() + &unit.log();
		assert_eq!(printed.trim(), "-1", "{tag}");
	}
}

/// The kernel always tells a parent how its child exited, but the supervisor isn't one,
/// and a setuid program is one it couldn't have asked about.
#[test]
#[ignore = "talks to the real launchd"]
fn wait_reports_how_a_setuid_command_exited() {
	assert_ne!(fs::metadata("/bin/ps").unwrap().permissions().mode() & 0o4000, 0, "ps is no longer setuid");
	let unit = Unit::new("setuid");

	let output = unit.run(&["--wait", "/bin/ps", "--nonsense"]);
	assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
}

/// launchd lets go of a unit's name as soon as its command has gone, while the supervisor
/// may still be clearing up, and it removes units by name.
#[test]
#[ignore = "talks to the real launchd"]
fn a_unit_outlasts_its_predecessors_supervisor() {
	let unit = Unit::new("successor");

	// A child ignoring SIGTERM keeps the supervisor busy until the stop timeout.
	let script = r#"(trap "" TERM; exec sleep 60) & echo $!; wait"#;
	assert!(unit.run(&["--collect", "-p", "ExitTimeOut=4", "sh", "-c", script]).status.success());
	wait_until("the command is up", || unit.log().ends_with('\n'));
	let leftover = unit.log().trim().to_string();
	let _sleep = Stray(&leftover);
	launchctl(&["bootout", &unit.service()]);
	// launchctl may return before launchd is quite done.
	wait_until("launchd lets go of the name", || !unit.is_loaded());

	let output = unit.run(&["--collect", "sleep", "60"]);
	assert!(output.status.success(), "{}", stderr(&output));
	assert!(stderr(&output).contains("finish stopping"), "{}", stderr(&output));
	// Nothing of the first unit is left to interfere with the second.
	assert!(!is_running(&leftover));
	assert!(unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn no_supervisor_outlives_its_unit() {
	let unit = Unit::new("leaver");

	assert!(unit.run(&["--wait", "true"]).status.success());

	let pattern = format!("__supervise .*/{}$", unit.name);
	let supervising = || Command::new("/usr/bin/pgrep").args(["-f", &pattern]).output().unwrap().status.success();
	wait_until("the supervisor leaves", || !supervising());
	let logs = unit.log_path().parent().unwrap().to_path_buf();
	let locks: Vec<PathBuf> = fs::read_dir(logs)
		.unwrap()
		.map(|entry| entry.unwrap().path())
		.filter(|path| path.extension().is_some_and(|extension| extension == "lock"))
		.collect();
	assert!(locks.is_empty(), "{locks:?} left behind");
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

	let output = finish(waiting);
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
	let temporary = ShortDirectory::new("test");

	let mut client = unit
		.command(&["--wait", "--quiet", "sh", "-c", "echo up; exec sleep 60"])
		.env("TMPDIR", &temporary.0)
		.spawn()
		.unwrap();
	wait_until("the command is up", || unit.log() == "up\n");
	signal(&client, "-INT");

	assert_eq!(wait_for_exit(&mut client).signal(), Some(2));
	assert_eq!(temporary.entries(), 0);
	// Only the waiting was interrupted.
	assert!(unit.is_loaded());
}

/// The test stands in for the supervisor, and never reports a start, to hold the client
/// where a signal still has to cancel.
#[test]
#[ignore = "talks to the real launchd"]
fn a_signal_cancels_until_the_command_is_reported_started() {
	let unit = Unit::new("unstarted");
	// Short enough for a socket path, or we'd fall back to /tmp and not find it.
	let temporary = ShortDirectory::new("fake");

	// Once it has handed over the job, all that's left is for it to wait for a report.
	let (mut client, _supervisor) = stand_in_for_the_supervisor(&unit, &temporary, &["sleep", "60"]);
	signal(&client, "-INT");

	assert_eq!(wait_for_exit(&mut client).signal(), Some(2));
	wait_until("nothing is loaded", || !unit.is_loaded());
}

/// Loads a supervisor as launchd-run would, with the test standing in for a launchd-run
/// that's killed outright: before the supervisor connects, or just after.
#[test]
#[ignore = "talks to the real launchd"]
fn a_unit_whose_launchd_run_was_killed_unloads_itself() {
	for (tag, connects) in [("orphan", false), ("hangup", true)] {
		let unit = Unit::new(tag);
		let temporary = ShortDirectory::new(tag);
		let socket = temporary.0.join("s");
		let listener = UnixListener::bind(&socket).unwrap();
		listener.set_nonblocking(true).unwrap();
		// Dropping a listener leaves its socket file behind, as being killed would.
		let listener = connects.then_some(listener);

		let service = unit.service();
		let session_type = match service.starts_with("user/") {
			true => "<key>LimitLoadToSessionType</key><string>Background</string>",
			false => "",
		};
		let errors = unit.home.join("supervisor.log");
		let more = format!("<key>StandardErrorPath</key><string>{}</string>{session_type}", errors.display());
		let arguments = [BIN, "__supervise", socket.to_str().unwrap(), &service];
		let plist = temporary.0.join("job.plist");
		fs::write(&plist, job_definition(&unit.name, &arguments, &more)).unwrap();
		let (domain, _) = service.rsplit_once('/').unwrap();
		let loaded = launchctl(&["bootstrap", domain, plist.to_str().unwrap()]);
		assert!(loaded.status.success(), "{}", stderr(&loaded));

		if let Some(listener) = listener {
			wait_until("the supervisor connects", || listener.accept().is_ok());
		}

		wait_until(&format!("the {tag} unit unloads"), || !unit.is_loaded());
		assert!(!temporary.0.exists(), "{temporary:?} is still there");
		let expected = if connects { "cannot receive the job" } else { "went away before handing over" };
		// The supervisor says why just after it asks to be unloaded.
		wait_until(&format!("the {tag} supervisor says why"), || {
			fs::read_to_string(&errors).unwrap_or_default().contains(expected)
		});
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn what_wait_reports_about_a_unit_that_cannot_be_removed() {
	let unit = Unit::new("stuck");
	let temporary = ShortDirectory::new("stuck");
	let (client, mut supervisor) = stand_in_for_the_supervisor(&unit, &temporary, &["--wait", "true"]);
	// Signals would be sent on to this process, so it's one there can't be.
	report(&mut supervisor, r#"{"Started":{"supervisor_pid":99999999}}"#);
	report(
		&mut supervisor,
		r#"{"outcome":{"ending":{"Exited":0},"runtime":{"secs":1,"nanos":500000000}},
			"cleanup_error":"launchctl got stuck"}"#,
	);
	drop(supervisor);

	let output = finish(client);

	assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
	for expected in [
		"Finished with result: success\n",
		"Service runtime: 1.500s\n",
		"its unit couldn't be removed: launchctl got stuck\n",
		"Remove it with: launchctl bootout ",
	] {
		assert!(stderr(&output).contains(expected), "{expected:?} is missing from {}", stderr(&output));
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn wait_says_how_long_the_command_ran() {
	let unit = Unit::new("figures");

	let output = unit.run(&["--wait", "sleep", "0.5"]);

	let stderr = stderr(&output);
	let runtime = stderr.lines().find_map(|line| line.strip_prefix("Service runtime: ")).expect("a runtime");
	let runtime: f64 = runtime.trim_end_matches('s').parse().unwrap();
	assert!((0.5..20.0).contains(&runtime), "{stderr}");
}

/// A job in the user's background domain sees what an SSH login would, and `launchd-run`
/// has to load its unit there too.
#[test]
#[ignore = "talks to the real launchd"]
fn works_from_a_background_session() {
	let (outer, inner) = (Unit::new("outer"), Unit::new("inner"));
	let domain = format!("user/{}", unsafe { libc::getuid() });
	let _jobs = [&outer, &inner].map(|unit| Bootout(format!("{domain}/{}", unit.name)));
	let log = outer.home.join("outer.log");
	let more = format!(
		"<key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string></dict>\
		 <key>StandardOutPath</key><string>{log}</string><key>StandardErrorPath</key><string>{log}</string>\
		 <key>LimitLoadToSessionType</key><string>Background</string>",
		inner.home.display(),
		log = log.display(),
	);
	let arguments = [BIN, "--unit", &inner.name, "--wait", "echo", "from inside"];
	let plist = outer.home.join("outer.plist");
	fs::write(&plist, job_definition(&outer.name, &arguments, &more)).unwrap();

	let loaded = launchctl(&["bootstrap", &domain, plist.to_str().unwrap()]);
	assert!(loaded.status.success(), "{}", stderr(&loaded));

	let said = || fs::read_to_string(&log).unwrap_or_default();
	// launchd can be slow to get to a background job on a busy machine.
	wait_up_to(HUNG, "launchd-run finishes", || said().contains("Service runtime"));
	assert!(said().contains(&format!("({domain}/{})", inner.name)), "{}", said());
	assert!(said().contains("Finished with result: success"), "{}", said());
	assert_eq!(inner.log(), "from inside\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_ends_as_sigpipe_would_when_its_output_is_closed() {
	let unit = Unit::new("ptypipe");

	let script = format!(
		r#"'{BIN}' --unit {} --collect --pty --quiet yes | head -n 1; echo "${{PIPESTATUS[0]}}""#,
		unit.name,
	);
	let mut shell = Command::new("/bin/bash");
	shell.args(["-c", &script]).env("HOME", &unit.home).stdin(Stdio::null());
	let output = collect_output(&mut shell);

	assert_eq!(String::from_utf8_lossy(&output.stdout), "y\r\n141\n", "{}", stderr(&output));
	assert_eq!(stderr(&output), "");
	wait_until("the unit unloads", || !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_and_pipe_together_go_by_whether_we_are_on_a_terminal() {
	let unit = Unit::new("ptyorpipe");
	// Only a terminal made for the command is its controlling one.
	let script = "if (: </dev/tty) 2>/dev/null; then echo own terminal; else echo passed through; fi";
	let arguments = ["--pty", "--pipe", "--quiet", "--collect", "sh", "-c", script];

	let output = unit.run(&arguments);
	assert_eq!(String::from_utf8_lossy(&output.stdout), "passed through\n", "{}", stderr(&output));

	let terminal = OuterTerminal::open(24, 80);
	let mut client = terminal.spawn(unit.command(&arguments));
	terminal.expect("own terminal");
	assert!(wait_for_exit(&mut client).success());
}

#[test]
#[ignore = "talks to the real launchd"]
fn our_terminal_type_goes_with_a_new_terminal_alone() {
	let unit = Unit::new("term");

	for (mode, expected) in [("--pty", "xterm-test\r\n"), ("--pipe", "")] {
		let mut command = unit.command(&[mode, "--quiet", "--collect", "printenv", "TERM"]);
		let output = collect_output(command.env("TERM", "xterm-test"));
		assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{mode}: {}", stderr(&output));
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn the_command_sees_the_name_it_was_run_by() {
	let unit = Unit::new("argv0");

	let output = unit.run(&["--pipe", "--quiet", "sh", "-c", r#"echo "$0""#]);

	assert_eq!(String::from_utf8_lossy(&output.stdout), "sh\n", "{}", stderr(&output));
}

#[test]
#[ignore = "talks to the real launchd"]
fn a_negative_niceness_applies() {
	let unit = Unit::new("nice");

	let output = unit.run(&["--pipe", "--quiet", "--nice", "-5", "sh", "-c", "ps -o nice= -p $$ | tr -d ' '"]);

	assert_eq!(String::from_utf8_lossy(&output.stdout), "-5\n", "{}", stderr(&output));
}

#[test]
#[ignore = "talks to the real launchd"]
fn an_earlier_log_survives_an_attached_run() {
	let unit = Unit::new("oldlog");
	fs::create_dir_all(unit.log_path().parent().unwrap()).unwrap();
	fs::write(unit.log_path(), "from before\n").unwrap();

	assert!(unit.run(&["--pipe", "--quiet", "true"]).status.success());

	assert_eq!(unit.log(), "from before\n");
}

/// Needs root, so it's only built when asked for. The README has the command.
#[cfg(feature = "system-tests")]
#[test]
#[ignore = "talks to the real launchd, as root"]
fn works_in_the_system_domain() {
	/// A file to be removed when dropped.
	#[derive(Debug)]
	struct Removed(PathBuf);

	impl Drop for Removed {
		fn drop(&mut self) {
			let _ = fs::remove_file(&self.0);
		}
	}

	assert_eq!(unsafe { libc::geteuid() }, 0, "this one has to be run as root");
	let unit = Unit::new("system");
	// Not under `HOME`, in this domain.
	let log = Removed(PathBuf::from(format!("/Library/Logs/launchd-run/{}.log", unit.name)));

	let output = unit.run(&["--wait", "sh", "-c", "id -u; pwd"]);
	assert!(output.status.success(), "{}", stderr(&output));
	assert!(stderr(&output).contains(&format!("(system/{})", unit.name)), "{}", stderr(&output));
	assert_eq!(fs::read_to_string(&log.0).unwrap(), "0\n/\n");
	wait_until("the unit unloads", || !unit.is_loaded());

	for (mode, expected) in [("--pipe", "0\n"), ("--pty", "0\r\n")] {
		let output = unit.run(&[mode, "--quiet", "--collect", "id", "-u"]);
		assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{mode}: {}", stderr(&output));
		wait_until("the unit unloads", || !unit.is_loaded());
	}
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
	let output = finish(child);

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
	let mut shell = Command::new("/bin/sh");
	shell.args(["-c", &script]).env("HOME", &unit.home).stdin(Stdio::null());
	let output = collect_output(&mut shell);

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
	read_exactly(client.stdout.as_mut().unwrap(), &mut up);

	let pid = client.id().to_string();
	assert!(Command::new("/bin/kill").args(["-INT", &pid]).status().unwrap().success());
	let status = wait_for_exit(&mut client);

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
	read_exactly(client.stdout.as_mut().unwrap(), &mut up);
	signal(&client, "-INT");

	let output = finish(client);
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
	read_exactly(client.stdout.as_mut().unwrap(), &mut up);
	signal(&client, "-USR1");

	let output = finish(client);
	assert_eq!(output.status.code(), Some(0));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "got it\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn interrupting_at_any_point_leaves_nothing_loaded() {
	let unit = Unit::new("startup");

	for delay in [0, 3, 6, 10, 15, 20, 30, 45, 70, 120] {
		let mut command = unit.command(&["--pipe", "--quiet", "--collect", "sleep", "60"]);
		let mut client = command.process_group(0).spawn().unwrap();
		sleep(Duration::from_millis(delay));
		// As Ctrl-C at a terminal would, which reaches whatever launchd-run has spawned.
		assert_eq!(unsafe { libc::killpg(client.id() as libc::pid_t, libc::SIGINT) }, 0);

		let status = wait_for_exit(&mut client);
		assert!(status.signal() == Some(2) || status.code() == Some(130), "after {delay}ms: {status}");
		wait_until(&format!("nothing is loaded after {delay}ms"), || !unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_gives_the_command_a_terminal() {
	let unit = Unit::new("pty");

	let output = collect_output(
		unit
			.command(&["--pty", "--quiet", "--collect", "-E", "TERM=vt100", "sh", "-c"])
			.arg(r#"test -t 0 && test -t 1 && test -t 2 && echo "terminal: $TERM"; echo via-tty >/dev/tty; exit 5"#),
	);

	assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "terminal: vt100\r\nvia-tty\r\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_passes_on_piped_input_and_its_end() {
	let unit = Unit::new("ptyinput");

	// No newline at the end, which takes a second ^D to get through.
	let mut child = unit
		.command(&["--pty", "--quiet", "wc", "-c"])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	child.stdin.take().unwrap().write_all(b"abc").unwrap();
	let output = finish(child);

	assert!(output.status.success());
	// Nothing but wc's answer: the input isn't echoed back.
	assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "3");
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_keeps_all_of_a_large_output() {
	let unit = Unit::new("ptybulk");

	let output = unit.run(&["--pty", "--quiet", "seq", "200000"]);
	let stdout = String::from_utf8_lossy(&output.stdout);
	assert_eq!(stdout.lines().count(), 200_000);
	assert!(stdout.ends_with("\r\n200000\r\n"));
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_cleans_up_job_control_process_groups() {
	let unit = Unit::new("ptyjobs");

	let output = unit.run(&["--pty", "--quiet", "sh", "-c", r#"set -m; (trap "" HUP TERM; exec sleep 60) & echo $!"#]);
	assert!(output.status.success(), "{}", stderr(&output));
	let pid = String::from_utf8_lossy(&output.stdout).trim().to_string();
	assert!(pid.parse::<u32>().is_ok(), "{pid:?}");
	wait_until("the background job is gone", || !is_running(&pid));
}

/// A terminal for `launchd-run` itself to be on, with us playing the person at it.
#[derive(Debug)]
struct OuterTerminal {
	master: File,
	slave: File,
	output: Arc<Mutex<Vec<u8>>>,
}

impl OuterTerminal {
	fn open(rows: u16, columns: u16) -> Self {
		let (mut master, mut slave) = (0, 0);
		let mut size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
		let opened = unsafe {
			libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
		};
		assert_eq!(opened, 0);
		let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };

		let output = Arc::new(Mutex::new(Vec::new()));
		let (mut reader, collected) = (master.try_clone().unwrap(), Arc::clone(&output));
		std::thread::spawn(move || {
			let mut buffer = [0; 1024];
			while let Ok(read @ 1..) = reader.read(&mut buffer) {
				collected.lock().unwrap().extend_from_slice(&buffer[..read]);
			}
		});

		Self { master, slave, output }
	}

	fn spawn(&self, mut command: Command) -> std::process::Child {
		let stream = || Stdio::from(self.slave.try_clone().unwrap());
		command.stdin(stream()).stdout(stream()).stderr(stream());
		reset_signals(&mut command);
		unsafe {
			command.pre_exec(|| {
				libc::setsid();
				libc::ioctl(0, libc::TIOCSCTTY.into(), 0);
				Ok(())
			});
		}
		command.spawn().unwrap()
	}

	#[track_caller]
	fn expect(&self, text: &str) {
		wait_until(&format!("the terminal shows {text:?}"), || {
			String::from_utf8_lossy(&self.output.lock().unwrap()).contains(text)
		});
	}

	fn resize(&self, rows: u16, columns: u16) {
		let size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
		assert_eq!(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
	}

	fn is_line_buffered(&self) -> bool {
		let mut attributes = unsafe { std::mem::zeroed() };
		assert_eq!(unsafe { libc::tcgetattr(self.slave.as_raw_fd(), &mut attributes) }, 0);
		attributes.c_lflag & libc::ICANON != 0
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_follows_our_terminal() {
	let unit = Unit::new("ptyouter");
	let mut terminal = OuterTerminal::open(24, 80);

	// A shell between the terminal and launchd-run, as there would be in real life.
	// It also lets us see what state the terminal is left in.
	let mut shell = Command::new("/bin/sh");
	shell
		.args(["-c", r#""$@"; echo "exited $?"; stty -a"#, "sh", BIN, "--unit", &unit.name, "--pty", "--collect"])
		.args(["sh", "-c", "stty size; read word; echo \"got $word\"; stty size; echo waiting; exec sleep 60"])
		.env("HOME", &unit.home);
	let mut shell = terminal.spawn(shell);
	terminal.expect("24 80");
	assert!(!terminal.is_line_buffered(), "our terminal should be in raw mode");

	terminal.resize(40, 100);
	terminal.master.write_all(b"hello\r").unwrap();
	terminal.expect("got hello");
	terminal.expect("40 100");
	// A shell that's waiting on a child which then exits normally takes it that the
	// child dealt with ^C. By now it's past the last one it waits on.
	terminal.expect("waiting");

	// ^C is just a byte to our raw terminal; it's the command's terminal that acts on it.
	terminal.master.write_all(b"\x03").unwrap();
	terminal.expect("exited 130");
	// `stty -a` lists a disabled flag as `-icanon`.
	terminal.expect(" icanon");
	assert!(wait_for_exit(&mut shell).success());
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_passes_on_long_lines_of_piped_input() {
	let unit = Unit::new("ptylong");

	// Far longer than a terminal will hold of one line.
	let input = [vec![b'a'; 5000], vec![b'\n'], vec![b'b'; 3000]].concat();
	let mut client = unit
		.command(&["--pty", "--quiet", "--collect", "wc", "-c"])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	client.stdin.take().unwrap().write_all(&input).unwrap();

	assert!(wait_for_exit(&mut client).success());
	let output = finish(client);
	assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "8001");
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_can_be_stopped_while_nothing_reads_its_output() {
	let unit = Unit::new("ptystall");

	let mut client = unit
		.command(&["--pty", "--quiet", "--collect", "yes"])
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	// Once no more fits in its stdout, every buffer on the way there is full too.
	let stdout = client.stdout.as_ref().unwrap().as_raw_fd();
	let queued = || {
		let mut bytes: libc::c_int = 0;
		assert_eq!(unsafe { libc::ioctl(stdout, libc::FIONREAD, &mut bytes) }, 0);
		bytes
	};
	wait_until("its stdout is full", || {
		let before = queued();
		sleep(Duration::from_millis(500));
		// A pipe here holds 16 KiB or more, not all of which gets used.
		before >= 8 * 1024 && queued() == before
	});
	signal(&client, "-TERM");

	assert_eq!(wait_for_exit(&mut client).signal(), Some(15));
	wait_until("the unit unloads", || !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_copes_with_a_non_blocking_stdout() {
	let unit = Unit::new("ptynonblock");
	let (mut ours, theirs) = UnixStream::pair().unwrap();
	theirs.set_nonblocking(true).unwrap();

	let mut client = {
		// Dropped once spawned, so that only launchd-run holds the far end.
		let mut command = unit.command(&["--pty", "--quiet", "--collect", "seq", "50000"]);
		command.stdin(Stdio::null()).stdout(OwnedFd::from(theirs));
		command.spawn().unwrap()
	};
	sleep(Duration::from_secs(1));
	ours.set_read_timeout(Some(HUNG)).unwrap();
	let mut output = String::new();
	ours.read_to_string(&mut output).unwrap();

	assert!(wait_for_exit(&mut client).success());
	assert_eq!(output.lines().count(), 50_000);
}

#[test]
#[ignore = "talks to the real launchd"]
fn too_many_open_files_is_reported_and_leaves_nothing() {
	let unit = Unit::new("manyfds");
	// Short enough for a socket path, or we'd fall back to /tmp and test nothing.
	let temporary = ShortDirectory::new("fds");

	let mut command = unit.command(&["--pipe", "--quiet", "--collect", "true"]);
	command.env("TMPDIR", &temporary.0);
	// Every descriptor up to past what select(2) can watch, leaving no gaps to open into.
	unsafe {
		command.pre_exec(|| {
			let mut limit: libc::rlimit = std::mem::zeroed();
			libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit);
			limit.rlim_cur = 4096;
			libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
			let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
			for descriptor in 3..1100 {
				if libc::dup2(null, descriptor) < 0 {
					return Err(std::io::Error::last_os_error());
				}
			}
			Ok(())
		});
	}
	let output = collect_output(&mut command);

	assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
	assert!(stderr(&output).contains("too many file descriptors"), "{}", stderr(&output));
	assert!(!unit.is_loaded());
	assert_eq!(temporary.entries(), 0);
}

#[test]
#[ignore = "talks to the real launchd"]
fn properties_reach_the_command() {
	let unit = Unit::new("props");

	let output = unit.run(&[
		"--pipe", "--quiet", "--nice", "7",
		"-p", "Umask=027",
		"-p", "SoftResourceLimits.NumberOfFiles=1234",
		"-p", "EnvironmentVariables.FROM_PLIST=yes",
		"-p", "ProcessType=Background",
		"sh", "-c", "umask; ulimit -n; echo $FROM_PLIST; ps -o nice= -p $$ | tr -d ' '",
	]);

	assert!(output.status.success(), "{}", stderr(&output));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "0027\n1234\nyes\n7\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn properties_can_redirect_output() {
	let unit = Unit::new("redirect");
	fs::write(unit.home.join("in"), "from a file\n").unwrap();

	let output = unit.run(&[
		"--wait",
		"-p", &format!("StandardInPath={}/in", unit.home.display()),
		"-p", &format!("StandardOutPath={}/out", unit.home.display()),
		"cat",
	]);

	assert!(output.status.success(), "{}", stderr(&output));
	assert!(stderr(&output).contains(&format!("Logs: {}/out", unit.home.display())), "{}", stderr(&output));
	assert_eq!(fs::read_to_string(unit.home.join("out")).unwrap(), "from a file\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn exit_timeout_sets_how_long_stopping_takes() {
	let unit = Unit::new("timeout");

	assert!(unit.run(&["-p", "ExitTimeOut=1", "sh", "-c", r#"trap "" TERM; sleep 60 & echo $!; wait"#]).status.success());
	wait_until("the command is up", || unit.log().ends_with('\n'));
	let pid = unit.log().trim().to_string();

	let asked = Instant::now();
	launchctl(&["bootout", &unit.service()]);
	wait_until("the command is gone", || !is_running(&pid));
	// Well short of the 5s default.
	assert!(asked.elapsed() < Duration::from_secs(4), "{:?}", asked.elapsed());
}

#[test]
#[ignore = "talks to the real launchd"]
fn abandoned_process_groups_are_left_running() {
	let unit = Unit::new("abandon");

	let output = unit.run(&["--wait", "-p", "AbandonProcessGroup=true", "sh", "-c", "sleep 60 & echo $!"]);
	assert!(output.status.success(), "{}", stderr(&output));

	let pid = unit.log().trim().to_string();
	let _sleep = Stray(&pid);
	assert!(is_running(&pid));
}

#[test]
#[ignore = "talks to the real launchd"]
fn leftovers_are_killed_when_the_main_process_is_slow_to_stop() {
	let unit = Unit::new("slowstop");

	// The main process uses up most of the time there is to stop in.
	let script = r#"trap "sleep 6; exit" TERM; (trap "" TERM; exec sleep 60) & echo $!; wait"#;
	assert!(unit.run(&["-p", "ExitTimeOut=7", "sh", "-c", script]).status.success());
	wait_until("the command is up", || unit.log().ends_with('\n'));
	let pid = unit.log().trim().to_string();

	launchctl(&["bootout", &unit.service()]);
	wait_until("the whole unit is gone", || !is_running(&pid) && !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn on_active_delays_the_command() {
	let unit = Unit::new("delay");

	let asked = Instant::now();
	let output = unit.run(&["--on-active", "2s", "echo", "rang"]);
	assert!(output.status.success(), "{}", stderr(&output));
	assert!(stderr(&output).contains("Scheduled as unit:"), "{}", stderr(&output));
	assert!(asked.elapsed() < Duration::from_secs(2), "scheduling shouldn't wait");
	assert_eq!(unit.log(), "");

	wait_until("the command has run and the unit unloaded", || !unit.is_loaded());
	assert!(asked.elapsed() >= Duration::from_secs(2));
	assert_eq!(unit.log(), "rang\n");
}

#[test]
#[ignore = "talks to the real launchd"]
fn a_delayed_command_can_be_cancelled() {
	let unit = Unit::new("cancel");

	assert!(unit.run(&["--on-active", "1h", "echo", "rang"]).status.success());
	assert!(unit.is_loaded());
	launchctl(&["bootout", &unit.service()]);
	wait_until("the unit unloads", || !unit.is_loaded());
	assert_eq!(unit.log(), "");
}

#[test]
#[ignore = "talks to the real launchd"]
fn only_stopping_signals_cancel_a_delayed_command() {
	let unit = Unit::new("delaysignal");

	let scheduled = Instant::now();
	assert!(unit.run(&["--on-active", "2s", "echo", "rang"]).status.success());
	launchctl(&["kill", "SIGHUP", &unit.service()]);
	wait_until("the unit unloads", || !unit.is_loaded());
	assert_eq!(unit.log(), "rang\n");
	// Nor did it start the command early.
	assert!(scheduled.elapsed() >= Duration::from_secs(2), "{:?}", scheduled.elapsed());

	fs::remove_file(unit.log_path()).unwrap();
	assert!(unit.run(&["--on-active", "1h", "echo", "rang"]).status.success());
	launchctl(&["kill", "SIGTERM", &unit.service()]);
	wait_until("the unit unloads", || !unit.is_loaded());
	assert_eq!(unit.log(), "");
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
fn pty_reports_input_it_cannot_read() {
	let unit = Unit::new("ptydir");

	// Reading a directory fails.
	let output = collect_output(
		unit
			.command(&["--pty", "--quiet", "cat"])
			.stdin(File::open(&unit.home).unwrap()),
	);

	assert_eq!(output.status.code(), Some(1));
	assert!(stderr(&output).contains("cannot read our stdin"), "{}", stderr(&output));
}

#[test]
#[ignore = "talks to the real launchd"]
fn resource_limits_apply_to_the_command_alone() {
	let unit = Unit::new("limits");

	// launchd would quietly drop a hard limit below the soft one it gives jobs.
	let output = unit.run(&[
		"--pipe", "--quiet", "-p", "HardResourceLimits.NumberOfFiles=100", "sh", "-c", "ulimit -Sn; ulimit -Hn",
	]);
	assert!(output.status.success(), "{}", stderr(&output));
	assert_eq!(String::from_utf8_lossy(&output.stdout), "100\n100\n");

	// These would stop the supervisor from doing its job, if they applied to it.
	let output = unit.run(&[
		"--wait", "-p", "SoftResourceLimits.NumberOfProcesses=1", "-p", "SoftResourceLimits.NumberOfFiles=6", "true",
	]);
	assert!(output.status.success(), "{}", stderr(&output));
	wait_until("the unit unloads", || !unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn limits_that_cannot_be_set_are_reported() {
	let unit = Unit::new("badlimits");

	for (limit, message) in [
		("HardResourceLimits.NumberOfProcesses=1000000", "only root can raise it"),
		("SoftResourceLimits.NumberOfProcesses=1000000", "the hard limit is"),
		// Less than a process already has, so the kernel refuses.
		("SoftResourceLimits.ResidentSetSize=1000000", "while setting the resource limits"),
	] {
		let output = unit.run(&["--wait", "-p", limit, "true"]);
		assert!(!output.status.success());
		assert!(stderr(&output).contains(message), "{}", stderr(&output));
		wait_until("nothing is left loaded", || !unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn unusable_redirections_are_reported() {
	let unit = Unit::new("badredirect");
	let home = unit.home.display();

	for (assignment, message) in [
		(format!("StandardInPath={home}/missing"), "cannot read"),
		(format!("StandardOutPath={home}/missing/out"), "cannot write"),
		(format!("StandardErrorPath={home}"), "it's a directory"),
	] {
		let output = unit.run(&["-p", &assignment, "true"]);
		assert!(!output.status.success());
		assert!(stderr(&output).contains(message), "{}", stderr(&output));
		assert!(!unit.is_loaded());
	}
	// Left to itself, launchd creates a missing input file.
	assert!(!unit.home.join("missing").exists());
}

#[test]
#[ignore = "talks to the real launchd"]
fn pty_keeps_a_terminal_type_given_as_a_property() {
	let unit = Unit::new("ptyterm");

	let output = collect_output(
		unit
			.command(&["--pty", "--quiet", "-p", "EnvironmentVariables.TERM=dumb", "sh", "-c", "echo $TERM"])
			.env("TERM", "xterm")
			.stdin(Stdio::null()),
	);

	assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "dumb", "{}", stderr(&output));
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

	for options in [&["--same-dir"][..], &["--working-directory=."], &["-p", "WorkingDirectory=."]] {
		let output = collect_output(unit.command(options).args(["/bin/pwd", "-P"]).current_dir(&directory));
		assert!(output.status.success(), "{}", stderr(&output));
		wait_until("the unit unloads", || !unit.is_loaded());
		assert_eq!(unit.log(), format!("{}\n", directory.display()), "{options:?}");
		fs::remove_file(unit.log_path()).unwrap();
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn options_that_contradict_each_other_are_refused() {
	let unit = Unit::new("contradict");

	for (arguments, message) in [
		(&["--same-dir", "-p", "WorkingDirectory=/", "true"][..], "given twice"),
		(&["--pipe", "-p", "StandardOutPath=/dev/null", "true"], "can't be used with --pipe or --pty"),
		(&["--pty", "-p", "StandardInPath=/dev/null", "true"], "can't be used with --pipe or --pty"),
	] {
		let output = unit.run(arguments);
		assert_eq!(output.status.code(), Some(1), "{arguments:?}");
		assert!(stderr(&output).contains(message), "{}", stderr(&output));
		assert!(!unit.is_loaded());
	}
}

#[test]
#[ignore = "talks to the real launchd"]
fn a_bad_directory_is_reported_before_the_delay() {
	let unit = Unit::new("earlyfail");

	let output = unit.run(&["--on-active", "1h", "--working-directory=/nonexistent", "true"]);

	assert_eq!(output.status.code(), Some(1));
	assert!(stderr(&output).contains("is not a directory"), "{}", stderr(&output));
	assert!(!unit.is_loaded());
}

#[test]
#[ignore = "talks to the real launchd"]
fn failures_after_the_delay_are_not_silent() {
	let unit = Unit::new("latefail");
	let program = unit.home.join("program");

	// Nobody's attached by then, so the unit and its log are all there is to tell.
	for collect in [false, true] {
		fs::write(&program, "#!/bin/sh\n").unwrap();
		fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
		let mut command = unit.command(&["--quiet", "--on-active", "2s"]);
		if collect {
			command.arg("--collect");
		}
		assert!(collect_output(command.arg(&program)).status.success());
		fs::remove_file(&program).unwrap();

		match collect {
			false => wait_until("the unit shows it failed", || unit.last_exit_status() == Some(1 << 8)),
			true => wait_until("the unit is collected", || !unit.is_loaded()),
		}
		assert!(unit.log().contains("cannot run"), "{}", unit.log());

		if !collect {
			launchctl(&["bootout", &unit.service()]);
			wait_until("the unit unloads", || !unit.is_loaded());
			fs::remove_file(unit.log_path()).unwrap();
		}
	}
}
