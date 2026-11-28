//! Thin wrappers over the Linux APIs that std, nix and rustix don't wrap the way the roles need.

use std::{
    io, mem,
    os::fd::{AsRawFd, BorrowedFd},
    sync::atomic::{AtomicUsize, Ordering},
};

use nix::errno::Errno;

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

/// Runs [`record_original_sigpipe`] before `main`, so before the Rust runtime sets `SIGPIPE` to
/// `SIG_IGN`. `#[unix_sigpipe]` and `-Zon-broken-pipe`, which would keep the disposition, aren't
/// stable.
#[used]
#[unsafe(link_section = ".init_array")]
static RECORD_ORIGINAL_SIGPIPE: extern "C" fn() = record_original_sigpipe;

extern "C" fn record_original_sigpipe() {
    // SAFETY: a zeroed `sigaction` is a valid value, which `sigaction` overwrites.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut action) } == 0 {
        ORIGINAL_SIGPIPE.store(action.sa_sigaction, Ordering::Relaxed);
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
    std::hint::black_box(&RECORD_ORIGINAL_SIGPIPE);

    ORIGINAL_SIGPIPE.load(Ordering::Relaxed)
}
