//! `-p KEY=VALUE`: launchd.plist(5) keys to set on the job.
//!
//! launchd silently ignores keys it doesn't know and values of the wrong type, so both
//! are checked here. Keys that are about the command rather than the job are kept back
//! for the supervisor to apply.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::client::STOP_TIMEOUT_MARGIN;
use crate::plist::{self, Dictionary, Value};
use crate::protocol::{Limit, Resource};

/// launchd gives no job longer than this between SIGTERM and SIGKILL, whatever its
/// `ExitTimeOut` says (as of macOS 27, in a graphical session).
const LAUNCHD_LONGEST_EXIT_TIMEOUT: u64 = 60;

/// The checked properties. Some go into the job definition; the rest are for
/// launchd-run to act on.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Properties {
	pub job: Dictionary,
	pub working_directory: Option<PathBuf>,
	/// Not put in the plist, where they would be on disk and apply to the supervisor.
	pub environment: BTreeMap<String, String>,
	/// launchd silently drops limits it can't set, and would set them on the supervisor.
	pub limits: BTreeMap<Resource, Limit>,
	pub exit_timeout: Option<u32>,
	pub abandon_process_group: bool,
}

#[derive(Debug, Clone, Copy)]
enum Kind {
	Boolean,
	AbandonProcessGroup,
	Nice,
	ExitTimeOut,
	Path,
	WorkingDirectory,
	ProcessType,
	Umask,
	/// `KEY.NAME=VALUE`
	Environment,
	/// `KEY.RESOURCE=NUMBER`
	SoftLimit,
	HardLimit,
}

const KEYS: &[(&str, Kind)] = &[
	("AbandonProcessGroup", Kind::AbandonProcessGroup),
	("Debug", Kind::Boolean),
	("EnvironmentVariables", Kind::Environment),
	("ExitTimeOut", Kind::ExitTimeOut),
	("HardResourceLimits", Kind::HardLimit),
	("LegacyTimers", Kind::Boolean),
	("LowPriorityBackgroundIO", Kind::Boolean),
	("LowPriorityIO", Kind::Boolean),
	("MaterializeDatalessFiles", Kind::Boolean),
	("Nice", Kind::Nice),
	("ProcessType", Kind::ProcessType),
	("SessionCreate", Kind::Boolean),
	("SoftResourceLimits", Kind::SoftLimit),
	("StandardErrorPath", Kind::Path),
	("StandardInPath", Kind::Path),
	("StandardOutPath", Kind::Path),
	("Umask", Kind::Umask),
	("WorkingDirectory", Kind::WorkingDirectory),
];

const PROCESS_TYPES: &[&str] = &["Background", "Standard", "Adaptive", "Interactive"];

/// Why a key that does mean something to launchd can't be set.
fn refusal(key: &str) -> Option<&'static str> {
	Some(match key {
		"Label" => "use --unit",
		"Program" | "ProgramArguments" => "give the command after the options",
		"RunAtLoad" | "KeepAlive" | "OnDemand" | "LaunchOnlyOnce" | "ThrottleInterval" => {
			"the command is started exactly once; restarting it isn't supported"
		},
		"StartInterval" | "StartCalendarInterval" | "StartOnMount" | "WatchPaths" | "QueueDirectories"
		| "Sockets" | "MachServices" | "LaunchEvents" | "inetdCompatibility" => {
			"launch triggers aren't supported; for a delay, use --on-active"
		},
		"LimitLoadToSessionType" => "it follows from --user or --system",
		// The supervisor would become that user too, and couldn't do its job.
		"UserName" | "GroupName" | "InitGroups" => "running as another user isn't supported yet",
		"RootDirectory" => "it would also chroot launchd-run's supervisor, which then couldn't start",
		"EnableTransactions" | "EnablePressuredExit" | "WaitForDebugger" => {
			"it would apply to launchd-run's supervisor rather than to your command"
		},
		"AssociatedBundleIdentifiers" | "BundleProgram" | "Disabled" | "EnableGlobbing" | "HopefullyExitsFirst"
		| "HopefullyExitsLast" | "LimitLoadFromHardware" | "LimitLoadFromHosts" | "LimitLoadToHardware"
		| "LimitLoadToHosts" | "ServiceIPC" | "TimeOut" => "it has no use for a transient job",
		_ => return None,
	})
}

/// What to do instead of setting a systemd property.
fn systemd_equivalent(key: &str) -> Option<&'static str> {
	Some(match key {
		"MemoryMax" | "MemoryHigh" | "MemoryLimit" => {
			"launchd can't limit a unit's memory"
		},
		"CPUQuota" | "CPUWeight" => "launchd has no CPU quota; the nearest are Nice and ProcessType=Background",
		"IOWeight" => "use LowPriorityIO=true",
		"TasksMax" | "LimitNPROC" => {
			"use SoftResourceLimits.NumberOfProcesses, which counts all your processes, not just the unit's"
		},
		"LimitCORE" => "use SoftResourceLimits.Core",
		"LimitCPU" => "use SoftResourceLimits.CPU",
		"LimitDATA" => "use SoftResourceLimits.Data",
		"LimitFSIZE" => "use SoftResourceLimits.FileSize",
		"LimitMEMLOCK" => "use SoftResourceLimits.MemoryLock",
		"LimitNOFILE" => "use SoftResourceLimits.NumberOfFiles",
		"LimitSTACK" => "use SoftResourceLimits.Stack",
		"Environment" => "use -E NAME=VALUE",
		"User" | "Group" => "running as another user isn't supported yet",
		"UMask" => "launchd spells it Umask",
		"StandardInput" => "use StandardInPath=FILE",
		"StandardOutput" => "use StandardOutPath=FILE",
		"StandardError" => "use StandardErrorPath=FILE",
		"TimeoutStopSec" => "use ExitTimeOut=SECONDS",
		"RemainAfterExit" => "use --remain-after-exit",
		"CollectMode" => "use --collect",
		"Restart" => "restarting isn't supported",
		_ => return None,
	})
}

impl Properties {
	/// Later assignments win. Relative paths are relative to `current_directory`.
	pub fn parse(assignments: &[String], current_directory: &Path) -> Result<Self, String> {
		let mut properties = Self::default();
		for assignment in assignments {
			properties
				.set(assignment, current_directory)
				.map_err(|reason| format!("-p {assignment}: {reason}"))?;
		}
		for (resource, limit) in &properties.limits {
			if let (Some(soft), Some(hard)) = (limit.soft, limit.hard)
				&& soft > hard
			{
				let name = resource.name();
				return Err(format!("-p SoftResourceLimits.{name}={soft} is above -p HardResourceLimits.{name}={hard}"));
			}
		}
		Ok(properties)
	}

	fn set(&mut self, assignment: &str, current_directory: &Path) -> Result<(), String> {
		let (name, value) = assignment.split_once('=').ok_or("expected KEY=VALUE")?;
		let (key, member) = match name.split_once('.') {
			Some((key, member)) => (key, Some(member)),
			None => (name, None),
		};
		if !plist::is_representable(name) || !plist::is_representable(value) {
			return Err("control characters can't be written to a plist".to_string());
		}

		let Some(&(_, kind)) = KEYS.iter().find(|(known, _)| *known == key) else {
			return Err(unknown(key));
		};
		let value: Value = match (kind, member) {
			(Kind::Environment, Some(member)) if !member.is_empty() => {
				self.environment.insert(member.to_string(), value.to_string());
				return Ok(());
			},
			(Kind::Environment, _) => return Err(format!("write it as {key}.NAME=VALUE")),
			(Kind::SoftLimit, member) => {
				let (resource, number) = resource_limit(key, member, value)?;
				self.limits.entry(resource).or_default().soft = Some(number);
				return Ok(());
			},
			(Kind::HardLimit, member) => {
				let (resource, number) = resource_limit(key, member, value)?;
				self.limits.entry(resource).or_default().hard = Some(number);
				return Ok(());
			},
			(_, Some(_)) => return Err(format!("{key} has no members")),
			(Kind::WorkingDirectory, None) => {
				self.working_directory = Some(current_directory.join(value));
				return Ok(());
			},
			(Kind::ExitTimeOut, None) => {
				self.exit_timeout = Some(exit_timeout(value)?);
				return Ok(());
			},
			(Kind::AbandonProcessGroup, None) => {
				self.abandon_process_group = boolean(value)?;
				self.abandon_process_group.into()
			},
			(Kind::Boolean, None) => boolean(value)?.into(),
			// setpriority(2)'s range. launchd quietly clamps what's outside it.
			(Kind::Nice, None) => match value.parse::<i64>() {
				Ok(nice @ -20..=20) => nice.into(),
				_ => return Err("expected a whole number from -20 to 20".to_string()),
			},
			(Kind::Path, None) => current_directory.join(value).to_str().ok_or("the path isn't UTF-8")?.into(),
			(Kind::ProcessType, None) if !PROCESS_TYPES.contains(&value) => {
				return Err(format!("expected one of {PROCESS_TYPES:?}"));
			},
			(Kind::ProcessType, None) => value.into(),
			// launchd reads it with strtoul(3), so without the leading 0 it would be decimal.
			(Kind::Umask, None) => {
				match value.starts_with('0') && u16::from_str_radix(value, 8).is_ok_and(|mask| mask <= 0o777) {
					true => value.into(),
					false => return Err("expected an octal mask with a leading 0, such as 022".to_string()),
				}
			},
		};

		self.job.insert(key.to_string(), value);
		Ok(())
	}
}

/// The value of `SoftResourceLimits.RESOURCE=NUMBER` or its `Hard` counterpart.
fn resource_limit(key: &str, member: Option<&str>, value: &str) -> Result<(Resource, u64), String> {
	let resource = Resource::ALL.into_iter().find(|resource| member == Some(resource.name()));
	let resource = resource.ok_or_else(|| {
		let names = Resource::ALL.map(Resource::name);
		format!("write it as {key}.RESOURCE=NUMBER, with one of {names:?}")
	})?;
	// Anything larger means no limit at all to setrlimit(2).
	let number = value.parse::<u64>().ok().filter(|&number| i64::try_from(number).is_ok());
	Ok((resource, number.ok_or("expected a whole number")?))
}

/// The value of `ExitTimeOut`, which has to leave the supervisor time to do its own killing.
fn exit_timeout(value: &str) -> Result<u32, String> {
	let longest = LAUNCHD_LONGEST_EXIT_TIMEOUT - STOP_TIMEOUT_MARGIN.as_secs();
	match value.parse::<u64>() {
		Ok(0) => Err("launchd.plist(5) says 0 means no limit, but launchd then kills the unit at once \
			(as of macOS 27)".to_string()),
		Ok(seconds) if seconds > longest => Err(format!("the most is {longest}: launchd gives a job no more than \
			{LAUNCHD_LONGEST_EXIT_TIMEOUT} seconds to stop, and launchd-run needs some of them")),
		Ok(seconds) => Ok(seconds as u32),
		Err(_) => Err("expected a number of seconds".to_string()),
	}
}

fn unknown(key: &str) -> String {
	if let Some(reason) = refusal(key) {
		return format!("{key} can't be set: {reason}");
	}
	if let Some(instead) = systemd_equivalent(key) {
		return format!("{key} is a systemd property: {instead}");
	}
	match KEYS.iter().find(|(known, _)| known.eq_ignore_ascii_case(key)) {
		Some((known, _)) => format!("unknown key {key}; did you mean {known}?"),
		None => format!("unknown key {key}, which launchd would silently ignore; see launchd.plist(5)"),
	}
}

fn boolean(value: &str) -> Result<bool, String> {
	match value {
		"true" | "yes" | "on" | "1" => Ok(true),
		"false" | "no" | "off" | "0" => Ok(false),
		_ => Err("expected true or false".to_string()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parse(assignments: &[&str]) -> Result<Properties, String> {
		let assignments: Vec<String> = assignments.iter().map(|a| a.to_string()).collect();
		Properties::parse(&assignments, Path::new("/here"))
	}

	#[test]
	fn types_values_by_key() {
		let parsed = parse(&[
			"Nice=5",
			"LowPriorityIO=yes",
			"Umask=027",
			"SoftResourceLimits.NumberOfFiles=1024",
			"SoftResourceLimits.Core=0",
			"HardResourceLimits.Core=10",
			"EnvironmentVariables.A=b=c",
			"StandardOutPath=out.log",
		])
		.unwrap();

		let text = |value: &str| Value::from(value);
		assert_eq!(parsed.job["Nice"], Value::Integer(5));
		assert_eq!(parsed.job["LowPriorityIO"], Value::Boolean(true));
		assert_eq!(parsed.job["Umask"], text("027"));
		assert_eq!(parsed.job["StandardOutPath"], text("/here/out.log"));
	}

	#[test]
	fn keeps_back_what_the_supervisor_handles() {
		let parsed = parse(&[
			"WorkingDirectory=sub",
			"ExitTimeOut=30",
			"AbandonProcessGroup=true",
			"SoftResourceLimits.NumberOfFiles=1024",
			"HardResourceLimits.NumberOfFiles=2048",
			"EnvironmentVariables.A=b=c",
		])
		.unwrap();

		assert_eq!(parsed.working_directory, Some(PathBuf::from("/here/sub")));
		assert_eq!(parsed.exit_timeout, Some(30));
		assert!(parsed.abandon_process_group);
		assert_eq!(parsed.environment, BTreeMap::from([("A".to_string(), "b=c".to_string())]));
		let files = Limit { soft: Some(1024), hard: Some(2048) };
		assert_eq!(parsed.limits, BTreeMap::from([(Resource::NumberOfFiles, files)]));
		// Only AbandonProcessGroup is launchd's business too.
		assert_eq!(parsed.job.keys().collect::<Vec<_>>(), ["AbandonProcessGroup"]);
	}

	#[test]
	fn rejects_a_soft_limit_above_the_hard_one() {
		let error = parse(&["HardResourceLimits.CPU=5", "SoftResourceLimits.CPU=6"]).unwrap_err();
		assert!(error.contains("SoftResourceLimits.CPU=6 is above"), "{error}");
	}

	#[test]
	fn explains_what_it_rejects() {
		for (assignment, expected) in [
			("Nice", "expected KEY=VALUE"),
			("Nice=high", "whole number"),
			("Nice.x=1", "has no members"),
			("Nice=21", "-20 to 20"),
			("ExitTimeOut=0", "kills the unit at once"),
			("ExitTimeOut=56", "the most is 55"),
			("Umask=22", "leading 0"),
			("ProcessType=Fast", "Interactive"),
			("processtype=Background", "did you mean ProcessType?"),
			("Frobnicate=1", "silently ignore"),
			("KeepAlive=true", "can't be set"),
			("MemoryMax=1G", "systemd property"),
			("UserName=root", "isn't supported yet"),
			("SoftResourceLimits=1", "SoftResourceLimits.RESOURCE=NUMBER"),
			("SoftResourceLimits.Files=1", "NumberOfFiles"),
			("EnvironmentVariables=1", "EnvironmentVariables.NAME=VALUE"),
		] {
			let error = parse(&[assignment]).unwrap_err();
			assert!(error.starts_with(&format!("-p {assignment}: ")) && error.contains(expected), "{error}");
		}
	}
}
