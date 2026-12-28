//! The parts of the Darwin API that std doesn't cover. All of the `unsafe` lives here.

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use libc::{c_int, pid_t};

/// Turns libc's "-1 means look at errno" into a `Result`.
fn check<T: Copy + PartialEq + From<i8>>(returned: T) -> io::Result<T> {
	if returned == T::from(-1) {
		Err(io::Error::last_os_error())
	} else {
		Ok(returned)
	}
}

/// Retries a call for as long as signals keep interrupting it.
fn retry<T: Copy + PartialEq + From<i8>>(mut call: impl FnMut() -> T) -> io::Result<T> {
	loop {
		match check(call()) {
			Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
			result => return result,
		}
	}
}

pub fn effective_uid() -> u32 {
	unsafe { libc::geteuid() }
}

pub fn random_u32() -> u32 {
	unsafe { libc::arc4random() }
}

pub fn process_group() -> pid_t {
	unsafe { libc::getpgrp() }
}

pub fn is_executable(path: &Path) -> bool {
	path.is_file() && check_access(path, libc::X_OK).is_ok()
}

/// Whether we may use `path` in the ways `mode` names, as access(2) does.
pub fn check_access(path: &Path, mode: c_int) -> io::Result<()> {
	let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
	check(unsafe { libc::access(path.as_ptr(), mode) })?;
	Ok(())
}

/// The user on the other end of a Unix socket.
pub fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
	let (mut uid, mut gid) = (0, 0);
	check(unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) })?;
	Ok(uid)
}

/// Waits until any of `read` can be read from (or has hung up), any of `write` can be
/// written to, or the timeout passes. The results say which, in order.
/// `None` is never ready.
///
/// This is select(2) rather than poll(2) because on macOS, poll reports `POLLNVAL` for
/// `/dev/tty`, which may well be our stdin.
pub fn wait_ready<const R: usize, const W: usize>(
	read: [Option<RawFd>; R],
	write: [Option<RawFd>; W],
	timeout: Option<Duration>,
) -> io::Result<([bool; R], [bool; W])> {
	let highest = read.iter().chain(&write).flatten().copied().max().unwrap_or(-1);
	if !fits_select(highest) {
		return Err(io::Error::other("too many file descriptors are open"));
	}

	let set_of = |descriptors: &[Option<RawFd>]| unsafe {
		let mut set: libc::fd_set = mem::zeroed();
		descriptors.iter().flatten().for_each(|&fd| libc::FD_SET(fd, &mut set));
		set
	};

	let (mut readable, mut writable);
	loop {
		// select overwrites all of these, so they're rebuilt for each attempt.
		(readable, writable) = (set_of(&read), set_of(&write));
		let mut limit = timeout.map(|timeout| libc::timeval {
			// select rejects timeouts over 100,000,000 seconds. Waking early once a year
			// is harmless.
			tv_sec: timeout.as_secs().min(365 * 24 * 60 * 60) as libc::time_t,
			tv_usec: timeout.subsec_micros() as libc::suseconds_t,
		});
		let limit = limit.as_mut().map_or(ptr::null_mut(), |limit| limit as *mut _);

		match check(unsafe { libc::select(highest + 1, &mut readable, &mut writable, ptr::null_mut(), limit) }) {
			Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
			Err(e) => return Err(e),
			Ok(_) => break,
		}
	}

	let is_set = |descriptor: Option<RawFd>, set: &libc::fd_set| {
		descriptor.is_some_and(|fd| unsafe { libc::FD_ISSET(fd, set) })
	};
	Ok((read.map(|fd| is_set(fd, &readable)), write.map(|fd| is_set(fd, &writable))))
}

/// Whether `wait_ready` can watch this descriptor, which select's fixed-size sets limit.
pub fn fits_select(descriptor: RawFd) -> bool {
	descriptor < libc::FD_SETSIZE as RawFd
}

pub fn set_nonblocking(descriptor: RawFd) -> io::Result<()> {
	let flags = check(unsafe { libc::fcntl(descriptor, libc::F_GETFL) })?;
	check(unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
	Ok(())
}

fn set_close_on_exec(descriptor: RawFd) -> io::Result<()> {
	check(unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) })?;
	Ok(())
}

/// The terminal settings of `descriptor`, or `None` if it isn't a terminal.
pub fn terminal_attributes(descriptor: RawFd) -> Option<libc::termios> {
	let mut attributes = unsafe { mem::zeroed() };
	(unsafe { libc::tcgetattr(descriptor, &mut attributes) } == 0).then_some(attributes)
}

pub fn window_size(descriptor: RawFd) -> Option<libc::winsize> {
	let mut size: libc::winsize = unsafe { mem::zeroed() };
	(unsafe { libc::ioctl(descriptor, libc::TIOCGWINSZ, &mut size) } == 0).then_some(size)
}

/// The kernel sends SIGWINCH to whoever is in the foreground of the terminal.
pub fn set_window_size(descriptor: RawFd, size: libc::winsize) -> io::Result<()> {
	check(unsafe { libc::ioctl(descriptor, libc::TIOCSWINSZ, &size) })?;
	Ok(())
}

/// Returns the master and slave ends of a new pseudo-terminal.
pub fn open_terminal(
	mut attributes: Option<libc::termios>,
	mut size: Option<libc::winsize>,
) -> io::Result<(OwnedFd, OwnedFd)> {
	let (mut master, mut slave) = (0, 0);
	let attributes = attributes.as_mut().map_or(ptr::null_mut(), |attributes| attributes as *mut _);
	let size = size.as_mut().map_or(ptr::null_mut(), |size| size as *mut _);
	check(unsafe { libc::openpty(&mut master, &mut slave, ptr::null_mut(), attributes, size) })?;

	let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
	set_close_on_exec(master.as_raw_fd())?;
	set_close_on_exec(slave.as_raw_fd())?;
	Ok((master, slave))
}

pub fn disable_echo(descriptor: RawFd) -> io::Result<()> {
	let mut attributes = terminal_attributes(descriptor).ok_or_else(io::Error::last_os_error)?;
	attributes.c_lflag &= !libc::ECHO;
	check(unsafe { libc::tcsetattr(descriptor, libc::TCSANOW, &attributes) })?;
	Ok(())
}

/// A terminal in raw mode, until this is dropped.
#[derive(Debug)]
pub struct RawMode {
	descriptor: RawFd,
	original: libc::termios,
}

impl RawMode {
	/// Does nothing, returning `None`, if `descriptor` isn't a terminal.
	pub fn enter(descriptor: RawFd) -> io::Result<Option<Self>> {
		let Some(original) = terminal_attributes(descriptor) else {
			return Ok(None);
		};
		let mut raw = original;
		unsafe { libc::cfmakeraw(&mut raw) };
		check(unsafe { libc::tcsetattr(descriptor, libc::TCSADRAIN, &raw) })?;
		Ok(Some(Self { descriptor, original }))
	}
}

impl Drop for RawMode {
	fn drop(&mut self) {
		unsafe { libc::tcsetattr(self.descriptor, libc::TCSADRAIN, &self.original) };
	}
}

/// Our own limit on a resource, which a command inherits.
pub fn resource_limit(resource: c_int) -> io::Result<libc::rlimit> {
	let mut limit: libc::rlimit = unsafe { mem::zeroed() };
	check(unsafe { libc::getrlimit(resource, &mut limit) })?;
	Ok(limit)
}

/// Has the command start with these resource limits.
pub fn limit_resources(command: &mut Command, limits: Vec<(c_int, libc::rlimit)>) {
	unsafe {
		command.pre_exec(move || {
			for (resource, limit) in &limits {
				check(libc::setrlimit(*resource, limit))?;
			}
			Ok(())
		});
	}
}

/// Has the command start a new session, with its stdin as the controlling terminal.
pub fn start_session_on_stdin(command: &mut Command) {
	unsafe {
		command.pre_exec(|| {
			start_session()?;
			check(libc::ioctl(0, libc::TIOCSCTTY.into(), 0))?;
			Ok(())
		});
	}
}

/// Makes sure that we lead a session, as taking a controlling terminal needs.
///
/// launchd starts a system job as the leader of one already. It starts other jobs as the
/// leader of a process group only, which setsid(2) refuses, so we first move to another
/// group, made for the purpose by a child that does nothing else.
fn start_session() -> io::Result<()> {
	let parent = unsafe { libc::getpid() };
	if unsafe { libc::getsid(0) } == parent {
		return Ok(());
	}
	let child = check(unsafe { libc::fork() })?;
	if child == 0 {
		// We're killed in a moment. Leaving if the parent goes first means that we're never
		// left behind, holding its descriptors.
		while unsafe { libc::getppid() } == parent {
			unsafe { libc::usleep(1000) };
		}
		unsafe { libc::_exit(0) };
	}
	let started = check(unsafe { libc::setpgid(child, child) })
		.and_then(|_| check(unsafe { libc::setpgid(0, child) }))
		.and_then(|_| check(unsafe { libc::setsid() }));
	// Gone without a trace, before we become a command that never asked for a child.
	unsafe { libc::kill(child, libc::SIGKILL) };
	let mut status = 0;
	retry(|| unsafe { libc::waitpid(child, &mut status, 0) })?;
	started?;
	Ok(())
}

/// Leaves our session and process group for new ones of our own. Not for a group leader.
pub fn new_session() -> io::Result<()> {
	check(unsafe { libc::setsid() })?;
	Ok(())
}

/// Which side of `fork_orphan` this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Forked {
	Original,
	Orphan,
}

/// Splits off a process that isn't our child, so that whatever we exec finds no child it
/// doesn't know about.
///
/// Only sound while we have a single thread.
pub fn fork_orphan() -> io::Result<Forked> {
	let middle = check(unsafe { libc::fork() })?;
	if middle == 0 {
		// Forks the orphan, then gets out of the way, which is what orphans it.
		match unsafe { libc::fork() } {
			0 => return Ok(Forked::Orphan),
			-1 => unsafe { libc::_exit(1) },
			_ => unsafe { libc::_exit(0) },
		}
	}
	let mut status = 0;
	retry(|| unsafe { libc::waitpid(middle, &mut status, 0) })?;
	if status != 0 {
		return Err(io::Error::other("the second fork failed"));
	}
	Ok(Forked::Original)
}

/// Waits for a process that needn't be our child to exit, and learns how it did.
#[derive(Debug)]
pub struct ExitWatch {
	queue: OwnedFd,
}

impl ExitWatch {
	/// Only a process we could kill may be watched this way. That's checked here, once, so
	/// it can go on to exec something we couldn't, such as a setuid program.
	pub fn new(pid: pid_t) -> io::Result<Self> {
		let queue = unsafe { OwnedFd::from_raw_fd(check(libc::kqueue())?) };
		let change = libc::kevent {
			ident: pid as libc::uintptr_t,
			filter: libc::EVFILT_PROC,
			flags: libc::EV_ADD,
			fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
			data: 0,
			udata: ptr::null_mut(),
		};
		check(unsafe { libc::kevent(queue.as_raw_fd(), &change, 1, ptr::null_mut(), 0, ptr::null()) })?;
		Ok(Self { queue })
	}

	/// Readable once the process has exited.
	pub fn descriptor(&self) -> RawFd {
		self.queue.as_raw_fd()
	}

	/// The process's wait status, if it has exited. Only says so once.
	pub fn status(&self) -> io::Result<Option<c_int>> {
		let mut event: libc::kevent = unsafe { mem::zeroed() };
		let at_once = libc::timespec { tv_sec: 0, tv_nsec: 0 };
		let count = retry(|| unsafe { libc::kevent(self.queue.as_raw_fd(), ptr::null(), 0, &mut event, 1, &at_once) })?;
		Ok((count == 1).then_some(event.data as c_int))
	}
}

static SIGNAL_PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn record_signal(signal: c_int) {
	let byte = signal as u8;
	unsafe {
		let errno = *libc::__error();
		// A full pipe drops the byte, which is fine: the reader already has plenty to wake it.
		libc::write(SIGNAL_PIPE.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
		*libc::__error() = errno;
	}
}

/// Signals delivered as bytes in a pipe, so they can be waited for alongside sockets.
#[derive(Debug)]
pub struct Signals {
	reader: OwnedFd,
	caught: Vec<c_int>,
}

impl Signals {
	/// Panics if signals are already being caught: the handler has only one pipe to write
	/// to, so a second `Signals` would take over from the first.
	pub fn catch(signals: &[c_int]) -> io::Result<Self> {
		let mut ends = [0; 2];
		check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
		for end in ends {
			set_close_on_exec(end)?;
			set_nonblocking(end)?;
		}
		let previous = SIGNAL_PIPE.swap(ends[1], Ordering::Relaxed);
		assert_eq!(previous, -1, "signals are already being caught");

		for &signal in signals {
			let mut action: libc::sigaction = unsafe { mem::zeroed() };
			action.sa_sigaction = record_signal as extern "C" fn(c_int) as libc::sighandler_t;
			action.sa_flags = libc::SA_RESTART;
			check(unsafe { libc::sigaction(signal, &action, ptr::null_mut()) })?;
		}

		Ok(Self { reader: unsafe { OwnedFd::from_raw_fd(ends[0]) }, caught: signals.to_vec() })
	}

	/// Like `catch`, but whatever our caller had us ignore, as `nohup` does, stays
	/// ignored.
	pub fn catch_unless_ignored(signals: &[c_int]) -> io::Result<Self> {
		let mut wanted = Vec::new();
		for &signal in signals {
			let mut current: libc::sigaction = unsafe { mem::zeroed() };
			check(unsafe { libc::sigaction(signal, ptr::null(), &mut current) })?;
			if current.sa_sigaction != libc::SIG_IGN {
				wanted.push(signal);
			}
		}
		Self::catch(&wanted)
	}

	/// Puts the default actions back, returning any signals that arrived in the meantime.
	/// Signals can be caught anew after this.
	pub fn release(self) -> Vec<c_int> {
		for &signal in &self.caught {
			unsafe { libc::signal(signal, libc::SIG_DFL) };
		}
		let arrived = self.drain();
		unsafe { libc::close(SIGNAL_PIPE.swap(-1, Ordering::Relaxed)) };
		arrived
	}

	pub fn descriptor(&self) -> RawFd {
		self.reader.as_raw_fd()
	}

	/// The signals that have arrived since the last call.
	pub fn drain(&self) -> Vec<c_int> {
		let mut bytes = [0u8; 64];
		let read = unsafe { libc::read(self.descriptor(), bytes.as_mut_ptr().cast(), bytes.len()) };
		bytes[..usize::try_from(read).unwrap_or(0)].iter().map(|&byte| c_int::from(byte)).collect()
	}
}

/// Puts a signal back to its default action and sends it to ourselves.
pub fn die_by_signal(signal: c_int) {
	unsafe {
		libc::signal(signal, libc::SIG_DFL);
		libc::raise(signal);
	}
}

pub fn ignore_signal(signal: c_int) {
	unsafe { libc::signal(signal, libc::SIG_IGN) };
}

pub fn send_signal(pid: pid_t, signal: c_int) {
	if unsafe { libc::kill(pid, signal) } == -1 {
		let error = io::Error::last_os_error();
		// ESRCH means it's already gone, which is as good as delivered. Anything else,
		// such as a process now running as another user under sudo, is worth knowing.
		if error.raw_os_error() != Some(libc::ESRCH) {
			note!("launchd-run: cannot signal process {pid}: {error}");
		}
	}
}

/// The processes that make up a unit, as nearly as macOS can tell us without cgroups.
#[derive(Debug, Clone, Copy)]
pub enum Members {
	/// A process group.
	Group(pid_t),
	/// A terminal session, whose job control splits it into many process groups.
	Session(pid_t),
}

/// Every member other than this process.
pub fn other_members(of: Members) -> Vec<pid_t> {
	// The return values' units differ between libproc versions, so find the entries by
	// looking for them instead. Unfilled slots stay zero.
	let mut pids = vec![0 as pid_t; 16 * 1024];
	let size = mem::size_of_val(pids.as_slice()) as c_int;
	let buffer = pids.as_mut_ptr().cast();
	unsafe {
		match of {
			Members::Group(group) => libc::proc_listpgrppids(group, buffer, size),
			Members::Session(_) => libc::proc_listallpids(buffer, size),
		}
	};

	let ourselves = unsafe { libc::getpid() };
	pids.retain(|&pid| pid != 0 && pid != ourselves);
	if let Members::Session(session) = of {
		pids.retain(|&pid| unsafe { libc::getsid(pid) } == session);
	}
	pids
}

/// The caller mustn't be in the process group, if it's one of those.
pub fn signal_other_members(of: Members, signal: c_int) {
	match of {
		Members::Group(group) => {
			// All in one go: listing them and then signalling each would miss any that was
			// started in between.
			unsafe { libc::killpg(group, signal) };
			// Which doesn't say whether some of them weren't ours to signal.
			other_members(of).into_iter().for_each(|pid| send_signal(pid, 0));
		},
		Members::Session(_) => other_members(of).into_iter().for_each(|pid| send_signal(pid, signal)),
	}
}

const MOST_DESCRIPTORS: usize = 3;

/// Room for one `SCM_RIGHTS` control message, aligned the way `cmsghdr` needs.
#[derive(Debug)]
#[repr(C, align(8))]
struct ControlBuffer([u8; 64]);

pub fn send_with_descriptors(socket: &UnixStream, bytes: &[u8], descriptors: &[RawFd]) -> io::Result<()> {
	assert!(descriptors.len() <= MOST_DESCRIPTORS);

	let mut part = libc::iovec { iov_base: bytes.as_ptr().cast_mut().cast(), iov_len: bytes.len() };
	let mut control = ControlBuffer([0; 64]);
	let mut message: libc::msghdr = unsafe { mem::zeroed() };
	message.msg_iov = &mut part;
	message.msg_iovlen = 1;

	if !descriptors.is_empty() {
		let payload = mem::size_of_val(descriptors) as u32;
		message.msg_control = control.0.as_mut_ptr().cast();
		unsafe {
			message.msg_controllen = libc::CMSG_SPACE(payload) as _;
			let header = libc::CMSG_FIRSTHDR(&message);
			(*header).cmsg_level = libc::SOL_SOCKET;
			(*header).cmsg_type = libc::SCM_RIGHTS;
			(*header).cmsg_len = libc::CMSG_LEN(payload) as _;
			ptr::copy_nonoverlapping(descriptors.as_ptr(), libc::CMSG_DATA(header).cast(), descriptors.len());
		}
	}

	let sent = retry(|| unsafe { libc::sendmsg(socket.as_raw_fd(), &message, 0) })?;
	if sent as usize != bytes.len() {
		return Err(io::Error::other("short write on the control socket"));
	}
	Ok(())
}

pub fn receive_with_descriptors(socket: &UnixStream, bytes: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
	let mut part = libc::iovec { iov_base: bytes.as_mut_ptr().cast(), iov_len: bytes.len() };
	let mut control = ControlBuffer([0; 64]);
	let mut message: libc::msghdr = unsafe { mem::zeroed() };
	message.msg_iov = &mut part;
	message.msg_iovlen = 1;
	message.msg_control = control.0.as_mut_ptr().cast();
	message.msg_controllen = control.0.len() as _;

	let read = retry(|| unsafe { libc::recvmsg(socket.as_raw_fd(), &mut message, 0) })?;

	let mut descriptors = Vec::new();
	unsafe {
		let mut header = libc::CMSG_FIRSTHDR(&message);
		while !header.is_null() {
			if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
				let payload = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
				let first = libc::CMSG_DATA(header).cast::<RawFd>();
				for index in 0..payload / mem::size_of::<RawFd>() {
					let descriptor = OwnedFd::from_raw_fd(first.add(index).read_unaligned());
					set_close_on_exec(descriptor.as_raw_fd())?;
					descriptors.push(descriptor);
				}
			}
			header = libc::CMSG_NXTHDR(&message, header);
		}
	}

	Ok((read as usize, descriptors))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A launchd job leads a process group, and in the system domain a session too, which
	/// changes what it takes to give a command a terminal.
	#[test]
	fn a_terminal_can_be_taken_from_wherever_a_job_starts() {
		for start in ["leading nothing", "leading a process group", "leading a session"] {
			let (_master, its_end) = open_terminal(None, None).unwrap();
			let mut command = Command::new("/bin/sh");
			// Only a process with a controlling terminal can open this.
			command.args(["-c", ": </dev/tty"]).stdin(its_end);
			match start {
				"leading a process group" => {
					command.process_group(0);
				},
				"leading a session" => unsafe {
					command.pre_exec(|| {
						check(libc::setsid())?;
						Ok(())
					});
				},
				_ => {},
			}
			start_session_on_stdin(&mut command);

			let status = command.status().unwrap_or_else(|e| panic!("{start}: {e}"));
			assert!(status.success(), "{start}: {status}");
		}
	}
}
