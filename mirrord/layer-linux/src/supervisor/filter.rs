//! The seccomp BPF program that the program runs under.
//!
//! The filter sends the syscalls in [`NOTIFY`] to the supervisor, and lets every other syscall
//! through. `io_uring_setup` fails with `ENOSYS`, because the operations of an io_uring don't go
//! through the filter, so a program could use one to bypass it.
//!
//! Only the native ABI of the architecture is supported, x86-64 or AArch64. The syscalls of other
//! ABIs (i386 and x32 on x86-64, AArch32 on AArch64) fail with `ENOSYS`, because their syscall
//! numbers differ, so the filter can't tell what they are.

use std::{
    io, mem,
    os::fd::{FromRawFd, OwnedFd},
};

use nix::errno::Errno;

#[cfg(test)]
mod tests;

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e; // `AUDIT_ARCH_X86_64`
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7; // `AUDIT_ARCH_AARCH64`
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the seccomp layer only supports x86-64 and AArch64");

/// The offset of the syscall number in `struct seccomp_data`.
const DATA_NR: u32 = mem::offset_of!(libc::seccomp_data, nr) as u32;

/// `fchmodat2(2)`, which has the same number on every architecture, and which the libc crate
/// doesn't name on AArch64.
const SYS_FCHMODAT2: libc::c_long = 452;

/// The path syscalls, which the supervisor lets the kernel execute.
///
/// AArch64 only has the `*at` variants of most of them, which x86-64 has too.
const NOTIFY: &[libc::c_long] = &[
    libc::SYS_openat,
    libc::SYS_openat2,
    libc::SYS_newfstatat,
    libc::SYS_statx,
    libc::SYS_statfs,
    libc::SYS_faccessat,
    libc::SYS_faccessat2,
    libc::SYS_readlinkat,
    libc::SYS_mkdirat,
    libc::SYS_unlinkat,
    libc::SYS_renameat,
    libc::SYS_renameat2,
    libc::SYS_truncate,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_fchownat,
    libc::SYS_utimensat,
    libc::SYS_symlinkat,
    libc::SYS_linkat,
    libc::SYS_getxattr,
    libc::SYS_lgetxattr,
    libc::SYS_listxattr,
    libc::SYS_llistxattr,
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_open,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_creat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_stat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lstat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_access,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_readlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_mkdir,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_rmdir,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_unlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_rename,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chmod,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_chown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_lchown,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_utime,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_utimes,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_futimesat,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_symlink,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_link,
];

/// The syscalls that fail with `ENOSYS`.
const DENY: &[libc::c_long] = &[libc::SYS_io_uring_setup];

const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const JEQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
#[cfg(target_arch = "x86_64")]
const JGE: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const RET: u32 = libc::BPF_RET | libc::BPF_K;

fn stmt(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Builds the BPF program. The supervisor builds it before it forks the program, so that the
/// child doesn't allocate.
pub fn build() -> Vec<libc::sock_filter> {
    let ret_allow = stmt(RET, libc::SECCOMP_RET_ALLOW);
    let ret_notify = stmt(RET, libc::SECCOMP_RET_USER_NOTIF);
    let ret_enosys = stmt(RET, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32);

    let mut program = vec![
        // The syscall's ABI, an `AUDIT_ARCH_*`.
        stmt(LOAD, mem::offset_of!(libc::seccomp_data, arch) as u32),
        jump(JEQ, AUDIT_ARCH, 1, 0),
        ret_enosys,
        stmt(LOAD, DATA_NR),
    ];

    #[cfg(target_arch = "x86_64")]
    {
        /// Set in the syscall numbers of the x32 ABI, which shares `AUDIT_ARCH_X86_64` with the
        /// native one.
        const X32_SYSCALL_BIT: u32 = 0x4000_0000;

        program.extend([jump(JGE, X32_SYSCALL_BIT, 0, 1), ret_enosys]);
    }

    // Each syscall matches one check at most, so the order of the checks doesn't change the
    // result.
    for &nr in NOTIFY {
        program.extend([jump(JEQ, nr as u32, 0, 1), ret_notify]);
    }

    for &nr in DENY {
        program.extend([jump(JEQ, nr as u32, 0, 1), ret_enosys]);
    }

    program.push(ret_allow);

    program
}

/// Installs the program in the calling thread, and returns the listener of its notifications.
///
/// The filter has `SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV`: once the supervisor has received a
/// notification, only a fatal signal aborts the syscall, so the supervisor's reply always reaches
/// the program. Without it, a signal could make the program discard a reply that
/// `SECCOMP_IOCTL_NOTIF_SEND` accepted, after the supervisor has already done what the syscall
/// asked for.
///
/// Async-signal-safe, for the forked child. The thread must have `no_new_privs` set.
pub fn install(program: &[libc::sock_filter]) -> io::Result<OwnedFd> {
    let flags =
        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER | libc::SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV;
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_ptr().cast_mut(),
    };

    let fd = Errno::result(unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            flags,
            &prog,
        )
    })?;

    // SAFETY: the kernel returned a new descriptor, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}
