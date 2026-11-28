//! Calls of the Linux APIs that std, nix and rustix don't wrap the way the roles need, readers of
//! `/proc`, and conversions of the kernel's socket addresses.

use std::{
    fs, io,
    mem::{self, MaybeUninit},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, OFlag, fcntl},
    sys::{signal::SigSet, stat::Mode},
    unistd::{dup2_stderr, dup2_stdin, dup2_stdout},
};
use procfs::{FromBufRead, ProcResult, process::Status};
use socket2::SockAddr;

#[cfg(test)]
mod tests;

/// The ioctls of a seccomp listener, see `seccomp_unotify(2)`, with libc's request numbers.
mod seccomp_ioctl {
    nix::ioctl_readwrite_bad!(recv, libc::SECCOMP_IOCTL_NOTIF_RECV, libc::seccomp_notif);
    nix::ioctl_write_ptr_bad!(
        send,
        libc::SECCOMP_IOCTL_NOTIF_SEND,
        libc::seccomp_notif_resp
    );
    nix::ioctl_write_ptr_bad!(
        addfd,
        libc::SECCOMP_IOCTL_NOTIF_ADDFD,
        libc::seccomp_notif_addfd
    );
    nix::ioctl_write_ptr_bad!(id_valid, libc::SECCOMP_IOCTL_NOTIF_ID_VALID, u64);
}

/// `SECCOMP_IOCTL_NOTIF_RECV`: receives a notification of the seccomp listener, and waits until
/// one comes.
///
/// Each of the listener's ioctls fails with `EINTR` when a signal comes while the kernel waits for
/// the listener's lock, which `SA_RESTART` doesn't restart. The callers decide whether to try
/// again.
pub fn seccomp_notif_recv(listener: BorrowedFd<'_>) -> nix::Result<libc::seccomp_notif> {
    // SAFETY: a zeroed `seccomp_notif` is a valid value, and the kernel requires the buffer to be
    // zeroed.
    let mut notif: libc::seccomp_notif = unsafe { mem::zeroed() };
    // SAFETY: `notif` is valid for writes.
    unsafe { seccomp_ioctl::recv(listener.as_raw_fd(), &mut notif) }?;

    Ok(notif)
}

/// `SECCOMP_IOCTL_NOTIF_SEND`: completes the syscall of a notification with `response`.
pub fn seccomp_notif_send(
    listener: BorrowedFd<'_>,
    response: &libc::seccomp_notif_resp,
) -> nix::Result<()> {
    // SAFETY: `response` is a valid `seccomp_notif_resp`, which the kernel only reads.
    unsafe { seccomp_ioctl::send(listener.as_raw_fd(), response) }?;

    Ok(())
}

/// `SECCOMP_IOCTL_NOTIF_ADDFD`: installs a descriptor in the thread of a notification, and with
/// `SECCOMP_ADDFD_FLAG_SEND` completes the syscall with its number too. Returns the number that the
/// descriptor gets in the thread.
pub fn seccomp_notif_addfd(
    listener: BorrowedFd<'_>,
    addfd: &libc::seccomp_notif_addfd,
) -> nix::Result<RawFd> {
    // SAFETY: `addfd` is a valid `seccomp_notif_addfd`, which the kernel only reads.
    unsafe { seccomp_ioctl::addfd(listener.as_raw_fd(), addfd) }
}

/// `SECCOMP_IOCTL_NOTIF_ID_VALID`: checks that the notification `id` still waits for its
/// response, and fails with `ENOENT` when it doesn't.
pub fn seccomp_notif_id_valid(listener: BorrowedFd<'_>, id: u64) -> nix::Result<()> {
    // SAFETY: `id` is a valid `u64`, which the kernel only reads.
    unsafe { seccomp_ioctl::id_valid(listener.as_raw_fd(), &id) }?;

    Ok(())
}

/// `pidfd_send_signal(2)` of any signal number, without a `siginfo_t`. The number may be 0, with
/// which the probe checks that it may signal a process, see [`mod@crate::probe`].
pub fn pidfd_send_signal(pidfd: BorrowedFd<'_>, signal: libc::c_int) -> io::Result<()> {
    Errno::result(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    })?;

    Ok(())
}

/// The sender and the value of a signal that a process queued with `sigqueue(3)`.
#[derive(Debug, Clone, Copy)]
pub struct Queued {
    pub pid: libc::pid_t,
    pub uid: libc::uid_t,

    /// The `sigval`, as its pointer, which holds all its bits.
    pub value: u64,
}

/// `pidfd_send_signal(2)` of a signal with the `siginfo_t` of `sigqueue(3)`: the receiver gets the
/// signal as if `queued.pid` had queued it itself.
///
/// The kernel takes the sender from a `siginfo_t` whose code is `SI_QUEUE`, as it does for
/// `rt_sigqueueinfo(2)`, which `sigqueue` makes.
pub fn pidfd_send_queued_signal(
    pidfd: BorrowedFd<'_>,
    signal: libc::c_int,
    queued: Queued,
) -> io::Result<()> {
    /// The start of the kernel's `siginfo_t` for `SI_QUEUE`.
    #[repr(C)]
    struct QueuedSiginfo {
        signo: libc::c_int,
        errno: libc::c_int,
        code: libc::c_int,

        /// The member `_rt` of the union `_sifields`, after a gap, because the union holds pointers.
        rt: Rt,
    }

    #[repr(C)]
    struct Rt {
        pid: libc::pid_t,
        uid: libc::uid_t,
        value: *mut libc::c_void,
    }

    // SAFETY: a zeroed `siginfo_t` is a valid value.
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
    let start = QueuedSiginfo {
        signo: signal,
        errno: 0,
        code: libc::SI_QUEUE,
        rt: Rt {
            pid: queued.pid,
            uid: queued.uid,
            value: queued.value as *mut libc::c_void,
        },
    };
    const { assert!(mem::size_of::<QueuedSiginfo>() <= mem::size_of::<libc::siginfo_t>()) };
    // SAFETY: the start fits in `info`, which is aligned for a pointer like the start.
    unsafe { std::ptr::write((&raw mut info).cast::<QueuedSiginfo>(), start) };

    Errno::result(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            signal,
            &raw const info,
            0,
        )
    })?;

    Ok(())
}

/// The disposition of `SIGPIPE` that this process was executed with, see [`original_sigpipe`].
static ORIGINAL_SIGPIPE: AtomicUsize = AtomicUsize::new(libc::SIG_DFL);

/// The signal mask that this process was executed with, in the kernel's format, see
/// [`original_sigmask`].
static ORIGINAL_SIGMASK: AtomicU64 = AtomicU64::new(0);

/// Runs [`record_original_signals`] before `main`, so before the Rust runtime changes the signals.
/// The runtime sets `SIGPIPE` to `SIG_IGN`, and installs handlers of its own, which in a program
/// built with musl unblocks the signals 32 to 34, see [`original_sigmask`].
#[used]
#[unsafe(link_section = ".init_array")]
static RECORD_ORIGINAL_SIGNALS: extern "C" fn() = record_original_signals;

extern "C" fn record_original_signals() {
    // SAFETY: a zeroed `sigaction` is a valid value, which `sigaction` overwrites.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut action) } == 0 {
        ORIGINAL_SIGPIPE.store(action.sa_sigaction, Ordering::Relaxed);
    }

    // Raw, because musl's `sigprocmask` leaves the signals 32 to 34 out of the mask that it
    // returns.
    let mut mask = 0u64;
    // SAFETY: without a new set, the kernel only writes the mask, of its size, into `mask`.
    let read = unsafe {
        libc::syscall(
            libc::SYS_rt_sigprocmask,
            libc::SIG_BLOCK,
            std::ptr::null::<u64>(),
            &raw mut mask,
            mem::size_of::<u64>(),
        )
    };
    if read == 0 {
        ORIGINAL_SIGMASK.store(mask, Ordering::Relaxed);
    }
}

/// Returns the disposition of `SIGPIPE` that this process was executed with, `SIG_DFL` or
/// `SIG_IGN`, because `execve` resets handlers.
///
/// The roles must restore it in the processes they execute, which would otherwise inherit the
/// `SIG_IGN` of the Rust runtime, or the `SIG_DFL` that [`std::process::Command`] sets. A program
/// started with `nohup`, for example, must keep ignoring it.
pub fn original_sigpipe() -> libc::sighandler_t {
    // The linker only takes an object file out of this crate's archive when something refers to
    // one of its symbols, and `#[used]` doesn't count. This refers to the constructor, so that it's
    // linked into every program that asks for the disposition.
    std::hint::black_box(&RECORD_ORIGINAL_SIGNALS);

    ORIGINAL_SIGPIPE.load(Ordering::Relaxed)
}

/// Returns the signal mask that this process was executed with, which the roles pass on to the
/// program.
///
/// The mask is recorded before `main`, because musl, which the roles' own binary is built with,
/// keeps the signals 32 to 34 for its threads. It unblocks them when the process installs its first
/// handler, as the Rust runtime does before `main`, so a program would lose a block of the signal
/// 34, which glibc and Go programs use like any other real-time signal.
pub fn original_sigmask() -> SigSet {
    // See `original_sigpipe`.
    std::hint::black_box(&RECORD_ORIGINAL_SIGNALS);

    // SAFETY: a zeroed `sigset_t` is a valid, empty set.
    let mut set: libc::sigset_t = unsafe { mem::zeroed() };
    // SAFETY: the kernel's signals are the first 64 bits of libc's `sigset_t`, on both supported
    // architectures, which are little-endian.
    unsafe {
        std::ptr::write_unaligned(
            (&raw mut set).cast::<u64>(),
            ORIGINAL_SIGMASK.load(Ordering::Relaxed),
        )
    };
    // SAFETY: the set is initialized.
    unsafe { SigSet::from_sigset_t_unchecked(set) }
}

/// Opens `/dev/null` in place of the closed stdio descriptors.
///
/// Must be called before the process opens anything. Otherwise a descriptor that it opens could
/// get a stdio number, and the supervisor would replace it with `/dev/null` when it detaches from
/// its stdio.
pub fn ensure_stdio_open() -> io::Result<()> {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1 {
            continue;
        }

        // The descriptor has no `O_CLOEXEC`, so that the processes that this one executes have it
        // too. The lowest free descriptor is `fd`, because the lower ones are open.
        let null = nix::fcntl::open(c"/dev/null", OFlag::O_RDWR, Mode::empty())?;
        // The descriptor stays open as stdio for the rest of the process.
        let _ = null.into_raw_fd();
    }

    Ok(())
}

/// Returns the descriptors that a program that this process executes would inherit, other than
/// stdio: the ones without `FD_CLOEXEC`, like the ones that the wrapper inherited from its parent.
pub fn inherited_fds() -> impl Iterator<Item = RawFd> {
    // The iterator's own descriptor is listed too, but it has `FD_CLOEXEC`.
    std::fs::read_dir("/proc/self/fd")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|&fd| {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            fd > libc::STDERR_FILENO && flags >= 0 && flags & libc::FD_CLOEXEC == 0
        })
}

/// Takes the inherited descriptor `fd`, and sets `FD_CLOEXEC` on it, so that the programs that this
/// process executes don't inherit it. Fails when `fd` isn't open.
///
/// # Safety
///
/// This process inherited `fd` for itself alone, and nothing else in it owns `fd`.
pub unsafe fn take_inherited_fd(fd: RawFd) -> nix::Result<OwnedFd> {
    // SAFETY: nothing else owns `fd`, and `fcntl` fails when it isn't open.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    fcntl(borrowed, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;

    // SAFETY: the caller guarantees that nothing else owns `fd`, which is open.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Replaces the given descriptors of stdio with `/dev/null`.
pub fn replace_with_null(fds: &[RawFd]) -> io::Result<()> {
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null")?;

    for &fd in fds {
        match fd {
            libc::STDIN_FILENO => dup2_stdin(&null)?,
            libc::STDOUT_FILENO => dup2_stdout(&null)?,
            libc::STDERR_FILENO => dup2_stderr(&null)?,
            _ => return Err(Errno::EBADF.into()),
        }
    }

    Ok(())
}

/// The `/proc/<tid>/status` of the thread `tid`.
///
/// procfs reads the file as lines of UTF-8, and would fail on the name of a thread that isn't
/// UTF-8, like one that the kernel cut in the middle of a character at 15 bytes, so the name is
/// converted lossily.
pub fn task_status(tid: libc::pid_t) -> ProcResult<Status> {
    let status = fs::read(format!("/proc/{tid}/status"))?;

    Status::from_buf_read(String::from_utf8_lossy(&status).as_bytes())
}

/// The thread group id, the pid, of the thread `tid`, or `tid` when the supervisor can't read it,
/// for example because the thread is gone.
pub fn task_tgid(tid: libc::pid_t) -> libc::pid_t {
    task_status(tid).map_or(tid, |status| status.tgid)
}

/// The bytes of a plain-old-data value, such as a libc struct.
pub fn as_bytes<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: `value` is a valid `T` of `size_of::<T>()` bytes, which lives as long as the slice.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), mem::size_of::<T>()) }
}

/// `preadv2(2)` of a single buffer, at `offset`, or at the file's offset when it's -1. The buffer
/// may be uninitialized, and the kernel initializes the bytes that it reads, whose number this
/// returns.
pub fn preadv2(
    fd: BorrowedFd<'_>,
    buf: &mut [MaybeUninit<u8>],
    offset: i64,
    flags: libc::c_int,
) -> io::Result<usize> {
    let iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };

    // The offset's high half, which 64-bit kernels ignore, is 0.
    let read = Errno::result(unsafe {
        libc::syscall(libc::SYS_preadv2, fd.as_raw_fd(), &iov, 1, offset, 0, flags)
    })?;

    Ok(read as usize)
}

/// The kernel's `ERESTARTSYS`: a syscall that the supervisor answers with it is restarted after a
/// signal handler with `SA_RESTART`, and fails with `EINTR` otherwise. Only for a thread that wants
/// attention, see [`crate::supervisor`]'s `wait`: the program of any other thread would see the
/// errno 512.
pub const ERESTARTSYS: i32 = 512;

/// The kernel's `ERESTARTNOINTR`: like [`ERESTARTSYS`], but always restarted.
pub const ERESTARTNOINTR: i32 = 513;

/// Parses a raw IP socket address, and unmaps an IPv4-mapped IPv6 address, see [`unmap`].
///
/// Returns [`None`] for the other families, and for addresses that are too short.
pub fn parse_sockaddr(raw: &[u8]) -> Option<SocketAddr> {
    /// The size of a `sockaddr_in6` without `sin6_scope_id`, from RFC 2133, which the kernel also
    /// accepts.
    const SIN6_LEN_RFC2133: usize = 24;

    let family = libc::sa_family_t::from_ne_bytes(*raw.first_chunk()?);
    let addr = match libc::c_int::from(family) {
        libc::AF_INET if raw.len() >= mem::size_of::<libc::sockaddr_in>() => {
            // SAFETY: `raw` holds at least a `sockaddr_in`, which may be unaligned.
            let sin = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<libc::sockaddr_in>()) };
            SocketAddr::new(
                Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)).into(),
                u16::from_be(sin.sin_port),
            )
        }
        libc::AF_INET6 if raw.len() >= SIN6_LEN_RFC2133 => {
            let mut padded = [0u8; mem::size_of::<libc::sockaddr_in6>()];
            let len = raw.len().min(padded.len());
            padded.get_mut(..len)?.copy_from_slice(raw.get(..len)?);
            // SAFETY: `padded` holds a `sockaddr_in6`, which may be unaligned.
            let sin6 =
                unsafe { std::ptr::read_unaligned(padded.as_ptr().cast::<libc::sockaddr_in6>()) };
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(sin6.sin6_addr.s6_addr),
                u16::from_be(sin6.sin6_port),
                sin6.sin6_flowinfo,
                sin6.sin6_scope_id,
            ))
        }
        _ => return None,
    };

    Some(unmap(addr))
}

/// Turns an IPv4-mapped IPv6 address into the IPv4 address, so that the address of an IPv6
/// socket that communicates over IPv4 compares equal to the IPv4 address.
pub fn unmap(mut addr: SocketAddr) -> SocketAddr {
    addr.set_ip(addr.ip().to_canonical());

    addr
}

/// The socket address `addr` for a socket of `family`: an IPv4 address becomes an IPv4-mapped
/// IPv6 address for an `AF_INET6` socket.
pub fn sockaddr_for(addr: SocketAddr, family: libc::c_int) -> SockAddr {
    let addr = match (addr, family) {
        (SocketAddr::V4(v4), libc::AF_INET6) => {
            SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
        }
        _ => addr,
    };

    SockAddr::from(addr)
}

/// The bytes of [`sockaddr_for`], to write into the program's memory.
pub fn encode_sockaddr(addr: SocketAddr, family: libc::c_int) -> Vec<u8> {
    let addr = sockaddr_for(addr, family);
    // SAFETY: the storage holds `len` initialized bytes, which live as long as `addr`.
    unsafe { std::slice::from_raw_parts(addr.as_ptr().cast::<u8>(), addr.len() as usize) }.to_vec()
}
