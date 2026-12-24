#[cfg(not(target_os = "macos"))]
compile_error!("launchd-run drives launchd, so it only works on macOS");

/// `eprintln!` for messages nothing depends on: with nobody left to read them, it would
/// panic, and take our exit status with it.
macro_rules! note {
	($($argument:tt)*) => {{
		use std::io::Write as _;
		let _ = writeln!(std::io::stderr(), $($argument)*);
	}};
}

mod cli;
mod client;
mod launchd;
mod plist;
mod property;
mod protocol;
mod supervisor;
mod sys;
mod tty;

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
	let arguments: Vec<OsString> = env::args_os().collect();

	// launchd starts us again, inside the job, to supervise the command.
	let result = match arguments.get(1) {
		Some(first) if first == supervisor::SUBCOMMAND => supervisor::main(&arguments[2..]),
		_ => client::main(cli::Cli::parse()),
	};

	result.unwrap_or_else(|message| {
		note!("launchd-run: {message}");
		ExitCode::FAILURE
	})
}
