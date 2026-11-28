//! Thin wrappers over the Linux APIs that std, nix and rustix don't wrap the way the roles need.

use std::{
    mem,
    os::fd::{AsRawFd, BorrowedFd},
};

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
