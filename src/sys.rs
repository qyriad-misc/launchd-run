//! The parts of the Darwin API that std doesn't cover. All of the `unsafe` lives here.

use std::io;
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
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

/// Waits until any of `descriptors` can be read (or has hung up), or the timeout passes.
/// The result says which ones, in order.
pub fn wait_readable(descriptors: &[RawFd], timeout: Option<Duration>) -> io::Result<Vec<bool>> {
	let mut polled: Vec<libc::pollfd> = descriptors
		.iter()
		.map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
		.collect();

	// Round up, so a nearly-expired timeout doesn't turn into a busy loop.
	let milliseconds = timeout.map_or(-1, |timeout| {
		c_int::try_from(timeout.as_micros().div_ceil(1000)).unwrap_or(c_int::MAX)
	});
	retry(|| unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, milliseconds) })?;

	Ok(polled.iter().map(|polled| polled.revents != 0).collect())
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
	/// Only call this once per process.
	pub fn catch(signals: &[c_int]) -> io::Result<Self> {
		let mut ends = [0; 2];
		check(unsafe { libc::pipe(ends.as_mut_ptr()) })?;
		for end in ends {
			check(unsafe { libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC) })?;
			check(unsafe { libc::fcntl(end, libc::F_SETFL, libc::O_NONBLOCK) })?;
		}
		SIGNAL_PIPE.store(ends[1], Ordering::Relaxed);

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
	pub fn release(self) -> Vec<c_int> {
		for &signal in &self.caught {
			unsafe { libc::signal(signal, libc::SIG_DFL) };
		}
		self.drain()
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

/// Reaps `pid` if it has exited, returning its wait status and resource usage.
pub fn try_wait(pid: pid_t) -> io::Result<Option<(c_int, libc::rusage)>> {
	let mut status = 0;
	let mut usage: libc::rusage = unsafe { mem::zeroed() };
	let reaped = retry(|| unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) })?;
	Ok((reaped == pid).then_some((status, usage)))
}

/// Every process in `group` other than this one.
pub fn others_in_group(group: pid_t) -> Vec<pid_t> {
	// The return value's unit differs between libproc versions, so find the entries by
	// looking for them instead. Unfilled slots stay zero.
	let mut members = vec![0 as pid_t; 4096];
	let size = mem::size_of_val(members.as_slice()) as c_int;
	unsafe { libc::proc_listpgrppids(group, members.as_mut_ptr().cast(), size) };

	let ourselves = unsafe { libc::getpid() };
	members.retain(|&pid| pid != 0 && pid != ourselves);
	members
}

pub fn signal_others_in_group(group: pid_t, signal: c_int) {
	for pid in others_in_group(group) {
		send_signal(pid, signal);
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
					check(libc::fcntl(descriptor.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC))?;
					descriptors.push(descriptor);
				}
			}
			header = libc::CMSG_NXTHDR(&message, header);
		}
	}

	Ok((read as usize, descriptors))
}
