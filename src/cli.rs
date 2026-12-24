use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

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

	/// Run the command after this long, such as 30s, 5min or "1h 30m"
	#[arg(long, value_name = "DURATION", value_parser = duration, conflicts_with_all = ["wait", "pipe", "pty"])]
	pub on_active: Option<Duration>,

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

/// A subset of the time spans in systemd.time(7).
fn duration(text: &str) -> Result<Duration, String> {
	let mut total = Duration::ZERO;
	let mut rest = text.trim();
	if rest.is_empty() {
		return Err("expected a duration".to_string());
	}

	while !rest.is_empty() {
		let after_number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
		let number: u64 = rest[..rest.len() - after_number.len()]
			.parse()
			.map_err(|_| format!("expected a whole number at {rest:?}"))?;

		let after_number = after_number.trim_start();
		let after_unit = after_number.trim_start_matches(|c: char| c.is_ascii_alphabetic());
		let milliseconds = match &after_number[..after_number.len() - after_unit.len()] {
			"ms" | "msec" => 1,
			"" | "s" | "sec" | "second" | "seconds" => 1000,
			"m" | "min" | "minute" | "minutes" => 60 * 1000,
			"h" | "hr" | "hour" | "hours" => 60 * 60 * 1000,
			"d" | "day" | "days" => 24 * 60 * 60 * 1000,
			"w" | "week" | "weeks" => 7 * 24 * 60 * 60 * 1000,
			unit => return Err(format!("unknown time unit {unit:?}")),
		};

		total = number
			.checked_mul(milliseconds)
			.and_then(|milliseconds| total.checked_add(Duration::from_millis(milliseconds)))
			.ok_or("that's too long")?;
		rest = after_unit.trim_start();
	}

	Ok(total)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_time_spans() {
		assert_eq!(duration("90"), Ok(Duration::from_secs(90)));
		assert_eq!(duration("500ms"), Ok(Duration::from_millis(500)));
		assert_eq!(duration("1h 30min"), Ok(Duration::from_secs(5400)));
		assert_eq!(duration("1d2h3m4s"), Ok(Duration::from_secs(93_784)));
		for bad in ["", "s", "1.5s", "-1", "1M", "5 fortnights", "18446744073709551615w"] {
			assert!(duration(bad).is_err(), "{bad:?}");
		}
	}
}
