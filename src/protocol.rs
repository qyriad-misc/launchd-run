//! What the client and the in-job supervisor say to each other over their socket.
//!
//! Each message is a little-endian u32 length followed by that much JSON.
//! File descriptors, if any, ride along with the length.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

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
	pub remove_on_success: bool,
	pub remove_on_failure: bool,
	/// How long after SIGTERM to wait before SIGKILL.
	pub stop_timeout: Duration,
	/// Leave other processes running when the main one exits.
	pub abandon_process_group: bool,
	pub stdio: Stdio,
}

/// Where the command's stdin, stdout and stderr go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stdio {
	/// Wherever the job's own go, which is the log file.
	Job,
	/// The client's, sent along with the `JobSpec` as three descriptors.
	Client,
	/// A new terminal, whose end is sent along with the `JobSpec`.
	Terminal,
}

impl JobSpec {
	/// Whether the unit is to be unloaded once the command has exited like this.
	pub fn removes_after(&self, status: ExitStatus) -> bool {
		match status.success() {
			true => self.remove_on_success,
			false => self.remove_on_failure,
		}
	}
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Report {
	/// Carries the supervisor's process ID, which the client sends signals on to.
	Started(i32),
	/// The command never ran.
	Failed(String),
	/// The command has exited, and what it left behind has been dealt with.
	Exited {
		outcome: Outcome,
		/// Why the unit couldn't be removed, if it was meant to be.
		cleanup_error: Option<String>,
	},
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Outcome {
	/// As returned by wait(2); see `status`.
	pub wait_status: i32,
	pub runtime: Duration,
	/// User and system time of the main process and the children it waited for.
	pub cpu_time: Duration,
	/// Peak resident size of the largest single one of those processes.
	pub peak_memory: u64,
}

impl Outcome {
	pub fn status(&self) -> ExitStatus {
		ExitStatus::from_raw(self.wait_status)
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
