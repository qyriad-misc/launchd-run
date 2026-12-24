//! The client's end of `--pty`: a new terminal for the command, and the shuttling of
//! bytes between it and ours.

use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use libc::{SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGWINCH, c_int, pid_t};

use crate::sys::{self, RawMode, Signals};

/// What ^D is by default, which is how the line discipline is told there's no more input.
const END_OF_INPUT: u8 = 0x04;

/// XNU holds at most 1024 bytes of an unfinished line and drops the rest, including the
/// newline that would finish it. A ^D partway through a line hands over what's there
/// without meaning end of input.
const LINE_PIECE: usize = 1000;

/// Once we've been asked to stop, how long our stdout may refuse output before we leave.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub struct Terminal {
	master: File,
}

/// How relaying ended.
#[derive(Debug)]
pub enum Relayed {
	/// The supervisor has something to say.
	Finished {
		/// Why our stdin couldn't be read to its end, which the command saw as the end.
		input_error: Option<io::Error>,
	},
	/// We were sent this signal, and our output wasn't going anywhere.
	Abandoned(c_int),
}

/// Creates a terminal with the same settings and size as ours, if we have one.
/// The second value is the end to give to the command.
pub fn open() -> io::Result<(Terminal, OwnedFd)> {
	let attributes = sys::terminal_attributes(io::stdin().as_raw_fd());
	let (master, slave) = sys::open_terminal(attributes, our_window_size())?;
	// Piped input isn't somebody typing, so don't echo it into the output.
	if attributes.is_none() {
		sys::disable_echo(slave.as_raw_fd())?;
	}
	// So that neither end of the relay can stall the other.
	sys::set_nonblocking(master.as_raw_fd())?;
	Ok((Terminal { master: File::from(master) }, slave))
}

fn our_window_size() -> Option<libc::winsize> {
	[0, 1, 2].into_iter().find_map(sys::window_size)
}

/// Input on its way to the command's terminal.
#[derive(Debug, Default)]
struct Input {
	/// Not yet accepted by the terminal.
	pending: Vec<u8>,
	/// Bytes queued since the last end of line.
	unfinished: usize,
}

impl Input {
	fn push(&mut self, bytes: &[u8], split_long_lines: bool) {
		for &byte in bytes {
			self.pending.push(byte);
			self.unfinished = match byte {
				b'\n' | b'\r' => 0,
				_ => self.unfinished + 1,
			};
			if split_long_lines && self.unfinished == LINE_PIECE {
				self.pending.push(END_OF_INPUT);
				self.unfinished = 0;
			}
		}
	}

	fn finish(&mut self) {
		// A second ^D is needed if the first only hands over an unfinished line.
		if self.unfinished > 0 {
			self.pending.push(END_OF_INPUT);
		}
		self.pending.push(END_OF_INPUT);
	}
}

/// An error that only means "not now".
fn is_transient(error: &io::Error) -> bool {
	matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
}

impl Terminal {
	/// Relays until the supervisor has something to say, passing signals on to it.
	///
	/// Nothing here blocks except the wait itself, so that a reader which has stopped
	/// reading can't keep input or signals from getting through.
	pub fn relay(&mut self, signals: &Signals, supervisor: &UnixStream, supervisor_pid: pid_t) -> io::Result<Relayed> {
		// Puts our terminal back when dropped, however we leave.
		let _raw = RawMode::enter(io::stdin().as_raw_fd())?;
		let piped = !io::stdin().is_terminal();
		// Duplicates, because std's own handles buffer.
		let mut source = Some(File::from(io::stdin().as_fd().try_clone_to_owned()?));
		let mut output = File::from(io::stdout().as_fd().try_clone_to_owned()?);

		let mut input = Input::default();
		let mut input_error = None;
		// Read from the command's terminal, but not yet accepted by our stdout.
		let mut outgoing: Vec<u8> = Vec::new();
		let mut master_open = true;
		let mut exited = false;
		// Set by the first signal that asks us to stop, along with which one it was.
		let mut give_up: Option<(Instant, c_int)> = None;
		let mut buffer = [0; 4096];

		// In case it changed while the job was starting up.
		if let Some(size) = our_window_size() {
			sys::set_window_size(self.master.as_raw_fd(), size)?;
		}

		loop {
			if exited && outgoing.is_empty() {
				// The command has exited, so this stops at what can be read now.
				// Anything that got away from the unit may still have the terminal,
				// but isn't waited for.
				if master_open {
					master_open = self.read_output(&mut buffer, &mut outgoing)?;
				}
				if outgoing.is_empty() {
					return Ok(Relayed::Finished { input_error });
				}
			}

			let master = self.master.as_raw_fd();
			let read = [
				(!exited).then(|| supervisor.as_raw_fd()),
				Some(signals.descriptor()),
				(master_open && outgoing.is_empty()).then_some(master),
				source.as_ref().filter(|_| !exited && input.pending.is_empty()).map(AsRawFd::as_raw_fd),
			];
			let write = [
				(master_open && !input.pending.is_empty()).then_some(master),
				(!outgoing.is_empty()).then(|| output.as_raw_fd()),
			];
			let timeout = give_up
				.filter(|_| !outgoing.is_empty())
				.map(|(at, _)| at.saturating_duration_since(Instant::now()));
			let ([reported, _, command_wrote, have_input], [command_takes_input, we_can_write]) =
				sys::wait_ready(read, write, timeout)?;

			for signal in signals.drain() {
				if signal == SIGWINCH {
					if let Some(size) = our_window_size() {
						sys::set_window_size(master, size)?;
					}
					continue;
				}
				sys::send_signal(supervisor_pid, signal);
				if [SIGHUP, SIGINT, SIGQUIT, SIGTERM].contains(&signal) {
					give_up.get_or_insert((Instant::now() + PATIENCE, signal));
				}
			}

			if command_wrote {
				master_open = self.read_output(&mut buffer, &mut outgoing)?;
			}
			if we_can_write {
				// No more than a pipe promises room for, so that this can't block.
				let piece = outgoing.len().min(libc::PIPE_BUF);
				match output.write(&outgoing[..piece]) {
					Ok(written) => {
						outgoing.drain(..written);
						give_up = give_up.map(|(_, signal)| (Instant::now() + PATIENCE, signal));
					},
					Err(e) if is_transient(&e) => {},
					Err(e) => return Err(e),
				}
			} else if let Some((at, signal)) = give_up.filter(|_| !outgoing.is_empty())
				&& Instant::now() >= at
			{
				return Ok(Relayed::Abandoned(signal));
			}
			if command_takes_input {
				match self.master.write(&input.pending) {
					Ok(written) => drop(input.pending.drain(..written)),
					Err(e) if is_transient(&e) => {},
					// The command is gone, along with any use for this input.
					Err(_) => input.pending.clear(),
				}
			}
			if let Some(file) = source.as_mut().filter(|_| have_input) {
				match file.read(&mut buffer) {
					Ok(read @ 1..) => {
						// Only input that isn't being typed, and only while the
						// command's terminal is assembling lines.
						let split_long_lines = piped
							&& sys::terminal_attributes(master).is_some_and(|a| a.c_lflag & libc::ICANON != 0);
						input.push(&buffer[..read], split_long_lines);
					},
					Err(e) if is_transient(&e) => {},
					end => {
						input_error = end.err();
						input.finish();
						source = None;
					},
				}
			}
			if reported {
				exited = true;
			}
		}
	}

	/// Moves one read's worth of the command's output into `outgoing`.
	/// Returns false once there's nothing left to have the terminal open.
	fn read_output(&mut self, buffer: &mut [u8], outgoing: &mut Vec<u8>) -> io::Result<bool> {
		match self.master.read(buffer) {
			Ok(read @ 1..) => {
				outgoing.extend_from_slice(&buffer[..read]);
				Ok(true)
			},
			Err(e) if is_transient(&e) => Ok(true),
			// EOF, or EIO, which is what a terminal nobody has open gives.
			_ => Ok(false),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ends_of_input(pending: &[u8]) -> Vec<usize> {
		(0..pending.len()).filter(|&at| pending[at] == END_OF_INPUT).collect()
	}

	#[test]
	fn splits_long_lines() {
		let mut input = Input::default();
		input.push(&[b'a'; 2500], true);
		input.finish();
		// Two splits, then one ^D for the rest of the line and one for the end.
		assert_eq!(ends_of_input(&input.pending), [1000, 2001, 2502, 2503]);
	}

	#[test]
	fn ends_input_once_at_the_start_of_a_line() {
		for line in [&b"short\n"[..], &[b'a'; 1000][..]] {
			let mut input = Input::default();
			input.push(line, true);
			let before = ends_of_input(&input.pending).len();
			input.finish();
			assert_eq!(ends_of_input(&input.pending).len(), before + 1);
		}
	}
}
