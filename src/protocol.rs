//! What the client and the in-job supervisor say to each other over their socket.
//!
//! Each message is a little-endian u32 length followed by that much JSON.
//! File descriptors, if any, ride along with the length.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use libc::c_int;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::sys;

/// Everything the supervisor needs to start and look after the command.
/// Sent over the socket rather than put in the plist, so arguments and environment
/// never touch the disk and don't need to be UTF-8.
#[derive(Debug, Serialize, Deserialize)]
pub struct JobSpec {
	pub program: PathBuf,
	/// What the command sees as its name; `program` is what actually gets executed.
	pub argv0: OsString,
	pub arguments: Vec<OsString>,
	/// Added on top of the environment launchd gave the job.
	pub environment: Vec<(OsString, OsString)>,
	pub working_directory: PathBuf,
	/// Applied to the command alone, so that they can't hamper the supervisor.
	pub limits: BTreeMap<Resource, Limit>,
	pub remove_on_success: bool,
	pub remove_on_failure: bool,
	/// How long after SIGTERM to wait before SIGKILL.
	pub stop_timeout: Duration,
	/// Leave other processes running when the main one exits.
	pub abandon_process_group: bool,
	pub stdio: StdioTarget,
	/// Wait this long before starting the command.
	pub delay: Option<Duration>,
}

/// A resource launchd.plist(5) can limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Resource {
	Cpu,
	Core,
	Data,
	FileSize,
	MemoryLock,
	NumberOfFiles,
	NumberOfProcesses,
	ResidentSetSize,
	Stack,
}

impl Resource {
	pub const ALL: [Self; 9] = [
		Self::Cpu, Self::Core, Self::Data, Self::FileSize, Self::MemoryLock,
		Self::NumberOfFiles, Self::NumberOfProcesses, Self::ResidentSetSize, Self::Stack,
	];

	/// The name launchd.plist(5) gives it.
	pub fn name(self) -> &'static str {
		match self {
			Self::Cpu => "CPU",
			Self::Core => "Core",
			Self::Data => "Data",
			Self::FileSize => "FileSize",
			Self::MemoryLock => "MemoryLock",
			Self::NumberOfFiles => "NumberOfFiles",
			Self::NumberOfProcesses => "NumberOfProcesses",
			Self::ResidentSetSize => "ResidentSetSize",
			Self::Stack => "Stack",
		}
	}

	/// What setrlimit(2) calls it.
	pub fn rlimit(self) -> c_int {
		match self {
			Self::Cpu => libc::RLIMIT_CPU,
			Self::Core => libc::RLIMIT_CORE,
			Self::Data => libc::RLIMIT_DATA,
			Self::FileSize => libc::RLIMIT_FSIZE,
			Self::MemoryLock => libc::RLIMIT_MEMLOCK,
			Self::NumberOfFiles => libc::RLIMIT_NOFILE,
			Self::NumberOfProcesses => libc::RLIMIT_NPROC,
			Self::ResidentSetSize => libc::RLIMIT_RSS,
			Self::Stack => libc::RLIMIT_STACK,
		}
	}
}

/// The limits asked for on one resource. What isn't given is left alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
	pub soft: Option<u64>,
	pub hard: Option<u64>,
}

/// Where the command's stdin, stdout and stderr go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StdioTarget {
	/// Wherever the job's own go, which is the log file.
	Log,
	/// The client's, sent along with the `JobSpec` as three descriptors.
	Client,
	/// A new terminal, whose end is sent along with the `JobSpec`.
	Terminal,
}

impl JobSpec {
	/// Whether the unit is to be unloaded once the command has ended like this.
	pub fn removes_after(&self, ending: Ending) -> bool {
		match ending.success() {
			true => self.remove_on_success,
			false => self.remove_on_failure,
		}
	}
}

/// What the supervisor says about starting the command.
#[derive(Debug, Serialize, Deserialize)]
pub enum StartReport {
	/// The command will start after this delay. Nothing more is reported.
	Scheduled { delay: Duration },
	/// The command is running. Signals for it are sent to the supervisor.
	Started { supervisor_pid: i32 },
	/// The command never ran.
	Failed(String),
}

/// What it says once a command it reported as started has exited, and what that left
/// behind has been dealt with.
#[derive(Debug, Serialize, Deserialize)]
pub struct FinishReport {
	pub outcome: Outcome,
	/// Why the unit couldn't be removed, if it was meant to be.
	pub cleanup_error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Outcome {
	pub ending: Ending,
	pub runtime: Duration,
	/// User and system time of the main process and the children it waited for.
	pub cpu_time: Duration,
	/// Peak resident size of the largest single one of those processes.
	pub peak_memory: u64,
}

/// How a command came to an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ending {
	Exited(u8),
	/// The signal that killed it.
	Signaled(c_int),
}

impl Ending {
	/// From what wait(2) reports about a process that's gone, as opposed to stopped.
	pub fn from_wait_status(status: c_int) -> Self {
		match libc::WIFSIGNALED(status) {
			true => Self::Signaled(libc::WTERMSIG(status)),
			false => Self::Exited(libc::WEXITSTATUS(status) as u8),
		}
	}

	pub fn success(self) -> bool {
		self == Self::Exited(0)
	}

	/// The exit code a shell would report this as.
	pub fn exit_code(self) -> u8 {
		match self {
			Self::Exited(code) => code,
			Self::Signaled(signal) => 128 + signal as u8,
		}
	}
}

pub fn send<T: Serialize>(mut socket: &UnixStream, message: &T, descriptors: &[RawFd]) -> io::Result<()> {
	let body = serde_json::to_vec(message)?;
	let length = u32::try_from(body.len()).map_err(io::Error::other)?;

	sys::send_with_descriptors(socket, &length.to_le_bytes(), descriptors)?;
	socket.write_all(&body)
}

pub fn receive<T: DeserializeOwned>(mut socket: &UnixStream) -> io::Result<(T, Vec<OwnedFd>)> {
	let mut length = [0; 4];
	let (read, descriptors) = sys::receive_with_descriptors(socket, &mut length)?;
	if read == 0 {
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	socket.read_exact(&mut length[read..])?;

	let mut body = vec![0; u32::from_le_bytes(length) as usize];
	socket.read_exact(&mut body)?;

	Ok((serde_json::from_slice(&body)?, descriptors))
}
