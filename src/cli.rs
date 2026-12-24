use std::ffi::OsString;
use std::path::PathBuf;

use clap::Parser;

/// Run a command as a transient launchd job.
#[derive(Debug, Parser)]
#[command(version, override_usage = "launchd-run [OPTIONS] [--] COMMAND [ARGS]...")]
pub struct Cli {
	/// Label for the job [default: launchd-run.r<random>]
	#[arg(short, long, value_name = "NAME")]
	pub unit: Option<String>,

	/// Wait for the command to finish, and exit with its status
	#[arg(long)]
	pub wait: bool,

	/// Connect the command to our stdin, stdout and stderr, and wait for it
	#[arg(short = 'P', long)]
	pub pipe: bool,

	/// Run the command on a new terminal, relayed to ours, and wait for it
	#[arg(short = 't', long)]
	pub pty: bool,

	/// Don't print informational messages
	#[arg(short, long)]
	pub quiet: bool,

	/// Remove the unit when it finishes, even if it failed
	#[arg(short = 'G', long)]
	pub collect: bool,

	/// Keep the unit loaded after the command exits successfully
	#[arg(short, long, conflicts_with_all = ["wait", "pipe", "pty"])]
	pub remain_after_exit: bool,

	/// Set an environment variable; without =VALUE, pass on the current one
	#[arg(short = 'E', long = "setenv", value_name = "NAME[=VALUE]")]
	pub setenv: Vec<OsString>,

	/// Set a launchd.plist(5) key, such as ProcessType=Background or SoftResourceLimits.NumberOfFiles=4096
	#[arg(short = 'p', long = "property", value_name = "KEY=VALUE")]
	pub property: Vec<String>,

	/// Scheduling priority, from -20 (highest) to 20
	#[arg(long, value_name = "NICE", allow_negative_numbers = true)]
	pub nice: Option<i32>,

	/// Run in the current directory
	#[arg(short = 'd', long, conflicts_with = "working_directory")]
	pub same_dir: bool,

	/// Run in this directory [default: your home directory, or / in the system domain]
	#[arg(long, value_name = "DIRECTORY")]
	pub working_directory: Option<PathBuf>,

	/// Use your own launchd domain (the default unless you're root)
	#[arg(long, conflicts_with = "system")]
	pub user: bool,

	/// Use the system launchd domain; needs root
	#[arg(long)]
	pub system: bool,

	/// The command to run, and its arguments
	#[arg(required = true, trailing_var_arg = true, value_name = "COMMAND")]
	pub command: Vec<OsString>,
}
