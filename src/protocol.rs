//! What the client and the in-job supervisor say to each other over their socket.
//!
//! Each message is a little-endian u32 length followed by that much JSON.
//! File descriptors, if any, ride along with the length.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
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
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Report {
	Started,
	/// The command never ran.
	Failed(String),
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
