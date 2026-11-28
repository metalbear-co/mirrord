//! Thin wrappers over the Linux APIs that std, nix and rustix don't wrap the way the roles need.

use std::{
    io, mem,
    os::fd::{AsRawFd, BorrowedFd},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use nix::{errno::Errno, sys::signal::SigSet};

/// The ioctls of a seccomp listener, see `seccomp_unotify(2)`, with libc's request numbers.
mod seccomp_ioctl {
    nix::ioctl_readwrite_bad!(recv, libc::SECCOMP_IOCTL_NOTIF_RECV, libc::seccomp_notif);
    nix::ioctl_write_ptr_bad!(
        send,
        libc::SECCOMP_IOCTL_NOTIF_SEND,
        libc::seccomp_notif_resp
    );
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

/// `pidfd_send_signal(2)`, without a `siginfo_t`.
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
