//! The seccomp BPF program that the program runs under.
//!
//! The filter sends these syscalls to the supervisor:
//!
//! - the path syscalls ([`NOTIFY_PATHS`] and [`LEGACY_PATHS`]), see [`super::files`];
//! - the data syscalls of files ([`NOTIFY_DATA`]), on every descriptor: the dummy descriptors of
//!   remote files (see [`super::remote`]) are memfds, which BPF can't tell apart from other
//!   descriptors. They continue in the kernel right away unless the descriptor is a dummy. `fcntl`
//!   is trapped only for `F_SETFL`, which may change the `O_APPEND` of a dummy. `mmap` is
//!   trapped only for file mappings: without `MAP_ANONYMOUS`, and with a descriptor other than
//!   -1, which BPF checks, because programs call `mmap` often. When the fs configuration keeps
//!   every file local, no file is ever remote, so the filter lets the data syscalls through;
//! - `execve` and `execveat` ([`NOTIFY_EXEC`]), which change the program of a process, and with it
//!   whether the supervisor skips the process, see [`super::skip`]. They always continue;
//! - the socket syscalls that take or return an address, see [`super::net`], which the supervisor
//!   needs to fake the addresses of the remote traffic. When it handles the outgoing or the
//!   incoming traffic, the filter traps `connect`, `getsockname` and `getpeername`
//!   ([`NOTIFY_ADDRESSES`]). For the outgoing traffic ([`NOTIFY_OUTGOING`]), the filter traps
//!   `sendto` only with an address, which BPF checks, and always traps `sendmsg` and `sendmmsg`,
//!   because BPF can't look into a `msghdr`. On the receives ([`NOTIFY_RECV`]), the supervisor only
//!   fakes the sources of datagrams, so the filter traps them only with the outgoing traffic:
//!   `recvfrom` only with an address, and `recvmsg` and `recvmmsg` always. The outgoing traffic may
//!   receive datagrams from the remote even with `udp` off: the replies to the program's datagrams
//!   to port 53 (see [`super::net`]), and the answers of the supervisor's DNS server (see
//!   [`super::dns`]).
//!   For the incoming traffic ([`NOTIFY_INCOMING`]), the filter traps `bind`, `listen`, `accept`
//!   and `accept4` on every socket, so that every accept on a listener goes through the supervisor,
//!   see [`super::net`]. When the configuration keeps the outgoing or the incoming traffic local,
//!   the filter lets its syscalls through;
//! - `uname` ([`NOTIFY_HOSTNAME`]), which returns the remote hostname, when `feature.hostname` is
//!   on, see [`super::hostname`].
//!
//! The filter lets every other syscall through. It lets `close`, `dup*`, `fcntl`, `flock`, `ioctl`
//! and `fsync` through on purpose (see [`super::remote`] for what they do on dummies), and `send`
//! and `recv` without an address too, because a socket is never a dummy.
//! `io_uring_setup` fails with `ENOSYS`, because the operations of an io_uring don't go through
//! the filter, so a program could use one to bypass it. Along with the socket syscalls,
//! `socket(..., IPPROTO_MPTCP)` fails with `EPROTONOSUPPORT`, as on a kernel without MPTCP,
//! because the supervisor would never learn that an MPTCP socket is destroyed, see
//! [`super::sockdiag`]. A program that prefers MPTCP, like a Go listener, then falls back to TCP.
//! With `feature.network.ipv6` off, `socket(AF_INET6, ...)` goes to the supervisor, which fails it
//! with `EAFNOSUPPORT`, as in the `LD_PRELOAD` layer, unless the process is skipped, see
//! [`Traps::ipv6`].
//!
//! The checks of the syscalls are a binary search over their numbers, see [`dispatch`].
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
pub const DATA_NR: u32 = mem::offset_of!(libc::seccomp_data, nr) as u32;

/// The offset of the low half of the syscall argument `n` in `struct seccomp_data`. Both
/// architectures are little-endian.
const fn data_arg_lo(n: u32) -> u32 {
    mem::offset_of!(libc::seccomp_data, args) as u32 + 8 * n
}

/// `fchmodat2(2)`, which has the same number on every architecture, and which the libc crate
/// doesn't name.
pub const SYS_FCHMODAT2: libc::c_long = 452;

/// The path syscalls of both architectures, see [`super::files`], and [`LEGACY_PATHS`].
const NOTIFY_PATHS: &[libc::c_long] = &[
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
];

/// The path syscalls that only x86-64 has: AArch64 only has the `*at` variants of most of them,
/// which x86-64 has too, see [`NOTIFY_PATHS`].
#[cfg(target_arch = "x86_64")]
const LEGACY_PATHS: &[libc::c_long] = &[
    libc::SYS_open,
    libc::SYS_creat,
    libc::SYS_stat,
    libc::SYS_lstat,
    libc::SYS_access,
    libc::SYS_readlink,
    libc::SYS_mkdir,
    libc::SYS_rmdir,
    libc::SYS_unlink,
    libc::SYS_rename,
    libc::SYS_chmod,
    libc::SYS_chown,
    libc::SYS_lchown,
    libc::SYS_utime,
    libc::SYS_utimes,
    libc::SYS_futimesat,
    libc::SYS_symlink,
    libc::SYS_link,
];

/// AArch64 has no path syscalls besides [`NOTIFY_PATHS`].
#[cfg(target_arch = "aarch64")]
const LEGACY_PATHS: &[libc::c_long] = &[];

/// The data syscalls of files, which continue right away on descriptors other than dummies, see
/// [`super::remote`]. The `*at` syscalls that can operate on a dummy itself (`newfstatat`,
/// `statx`, `utimensat`, `fchownat`, ... with `AT_EMPTY_PATH` or a NULL path) are path syscalls.
const NOTIFY_DATA: &[libc::c_long] = &[
    libc::SYS_read,
    libc::SYS_write,
    libc::SYS_readv,
    libc::SYS_writev,
    libc::SYS_pread64,
    libc::SYS_pwrite64,
    libc::SYS_preadv,
    libc::SYS_pwritev,
    libc::SYS_preadv2,
    libc::SYS_pwritev2,
    libc::SYS_lseek,
    libc::SYS_fstat,
    libc::SYS_fstatfs,
    libc::SYS_ftruncate,
    libc::SYS_fchmod,
    libc::SYS_fchown,
    libc::SYS_fallocate,
    libc::SYS_fgetxattr,
    libc::SYS_fsetxattr,
    libc::SYS_flistxattr,
    libc::SYS_fremovexattr,
    libc::SYS_getdents64,
    libc::SYS_sendfile,
    libc::SYS_splice,
    libc::SYS_copy_file_range,
    #[cfg(target_arch = "x86_64")]
    libc::SYS_getdents,
];

/// Whether the syscall is a trapped path syscall, see [`super::files`].
pub fn is_path_syscall(nr: libc::c_long) -> bool {
    NOTIFY_PATHS.contains(&nr) || LEGACY_PATHS.contains(&nr)
}

/// The syscalls that execute another program, see [`super::skip`].
pub const NOTIFY_EXEC: &[libc::c_long] = &[libc::SYS_execve, libc::SYS_execveat];

/// The syscall that returns the hostname, see [`super::hostname`].
const NOTIFY_HOSTNAME: &[libc::c_long] = &[libc::SYS_uname];

/// The socket syscalls that go to the supervisor for the outgoing and for the incoming traffic,
/// see [`super::net`].
const NOTIFY_ADDRESSES: &[libc::c_long] = &[
    libc::SYS_connect,
    libc::SYS_getsockname,
    libc::SYS_getpeername,
];

/// The socket syscalls that always go to the supervisor for the outgoing traffic, see
/// [`super::net`].
const NOTIFY_OUTGOING: &[libc::c_long] = &[libc::SYS_sendmsg, libc::SYS_sendmmsg];

/// The receives that always go to the supervisor when it fakes the sources of datagrams of the
/// outgoing traffic, see [`super::net`].
const NOTIFY_RECV: &[libc::c_long] = &[libc::SYS_recvmsg, libc::SYS_recvmmsg];

/// The socket syscall that goes to the supervisor for the outgoing traffic only when its address
/// argument, `args[4]`, isn't NULL, see [`super::net`].
const SEND_WITH_ADDRESS: libc::c_long = libc::SYS_sendto;

/// The receive that goes to the supervisor only when its address argument, `args[4]`, isn't
/// NULL, and when the supervisor fakes the sources of datagrams of the outgoing traffic, see
/// [`super::net`].
const RECV_WITH_ADDRESS: libc::c_long = libc::SYS_recvfrom;

/// The socket syscalls that go to the supervisor for the incoming traffic, see [`super::net`].
const NOTIFY_INCOMING: &[libc::c_long] = &[
    libc::SYS_bind,
    libc::SYS_listen,
    libc::SYS_accept,
    libc::SYS_accept4,
];

/// Whether the syscall is a trapped socket syscall, see [`super::net`].
pub fn is_socket_syscall(nr: libc::c_long) -> bool {
    [
        NOTIFY_ADDRESSES,
        NOTIFY_OUTGOING,
        NOTIFY_RECV,
        NOTIFY_INCOMING,
        &[SEND_WITH_ADDRESS, RECV_WITH_ADDRESS],
    ]
    .iter()
    .any(|syscalls| syscalls.contains(&nr))
}

/// Which syscalls the filter traps, see the module's docs.
#[derive(Debug, Clone, Copy)]
pub struct Traps {
    /// The data syscalls ([`NOTIFY_DATA`]).
    pub data: bool,

    /// The socket syscalls of the outgoing traffic.
    pub outgoing: bool,

    /// The receives of the outgoing traffic ([`NOTIFY_RECV`] and [`RECV_WITH_ADDRESS`]), which
    /// the filter traps only together with [`Traps::outgoing`].
    pub receives: bool,

    /// The socket syscalls of the incoming traffic.
    pub incoming: bool,

    /// Whether the program may create IPv6 sockets, `feature.network.ipv6`. Without it,
    /// `socket(AF_INET6, ...)` of a stream, a datagram or a sequenced-packet socket goes to the
    /// supervisor, which fails it with `EAFNOSUPPORT`, as in the `LD_PRELOAD` layer. The filter
    /// doesn't fail it itself, because a skipped process creates its sockets in the kernel, see
    /// [`super::skip`].
    pub ipv6: bool,

    /// `uname`, which returns the remote hostname, `feature.hostname`, see [`super::hostname`].
    pub hostname: bool,
}

/// The syscalls that fail with `ENOSYS`.
const DENY: &[libc::c_long] = &[libc::SYS_io_uring_setup];

pub const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
pub const JEQ: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const JGE: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const JA: u32 = libc::BPF_JMP | libc::BPF_JA;
const AND: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
const JSET: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
pub const RET: u32 = libc::BPF_RET | libc::BPF_K;

pub fn stmt(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

pub fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Builds the BPF program that traps the syscalls of `traps`, see the module's docs. The
/// supervisor builds it before it forks the program, so that the child doesn't allocate.
pub fn build(traps: Traps) -> Vec<libc::sock_filter> {
    let ret_allow = stmt(RET, libc::SECCOMP_RET_ALLOW);
    let ret_notify = stmt(RET, libc::SECCOMP_RET_USER_NOTIF);
    let ret_enosys = stmt(RET, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32);

    let trap_net = traps.outgoing || traps.incoming;
    let trap_receives = traps.outgoing && traps.receives;
    let data = if traps.data { NOTIFY_DATA } else { &[] };
    let addresses = if trap_net { NOTIFY_ADDRESSES } else { &[] };
    let outgoing = if traps.outgoing { NOTIFY_OUTGOING } else { &[] };
    let receives = if trap_receives { NOTIFY_RECV } else { &[] };
    let incoming = if traps.incoming { NOTIFY_INCOMING } else { &[] };
    let hostname = if traps.hostname { NOTIFY_HOSTNAME } else { &[] };

    // The checks of the syscalls, each of which expects the syscall number in the accumulator,
    // and ends with a return.
    let mut checks: Vec<(u32, Vec<libc::sock_filter>)> = data
        .iter()
        .chain(NOTIFY_PATHS)
        .chain(LEGACY_PATHS)
        .chain(NOTIFY_EXEC)
        .chain(addresses)
        .chain(outgoing)
        .chain(receives)
        .chain(incoming)
        .chain(hostname)
        .map(|&nr| (nr as u32, vec![ret_notify]))
        .collect();
    checks.extend(DENY.iter().map(|&nr| (nr as u32, vec![ret_enosys])));

    let mut socket = Vec::new();
    if trap_net {
        // `socket(_, _, IPPROTO_MPTCP)` fails with `EPROTONOSUPPORT`.
        socket.extend([
            stmt(LOAD, data_arg_lo(2)),
            jump(JEQ, libc::IPPROTO_MPTCP as u32, 0, 1),
            stmt(RET, libc::SECCOMP_RET_ERRNO | libc::EPROTONOSUPPORT as u32),
        ]);
    }
    if !traps.ipv6 {
        // `socket(AF_INET6, type, _)` of the types of the `LD_PRELOAD` layer's sockets goes to the
        // supervisor, see `Traps::ipv6`. The low bits of `type` hold it, without the flags.
        socket.extend([
            stmt(LOAD, data_arg_lo(0)),
            jump(JEQ, libc::AF_INET6 as u32, 0, 6),
            stmt(LOAD, data_arg_lo(1)),
            stmt(AND, 0xf),
            jump(JEQ, libc::SOCK_STREAM as u32, 2, 0),
            jump(JEQ, libc::SOCK_DGRAM as u32, 1, 0),
            jump(JEQ, libc::SOCK_SEQPACKET as u32, 0, 1),
            ret_notify,
        ]);
    }
    if !socket.is_empty() {
        socket.push(ret_allow);
        checks.push((libc::SYS_socket as u32, socket));
    }

    if traps.outgoing {
        // A call has an address when either half of the 64-bit pointer isn't 0.
        let with_address: &[libc::c_long] = if trap_receives {
            &[SEND_WITH_ADDRESS, RECV_WITH_ADDRESS]
        } else {
            &[SEND_WITH_ADDRESS]
        };
        for &nr in with_address {
            let check = vec![
                stmt(LOAD, data_arg_lo(4)),
                jump(JEQ, 0, 0, 3),
                // The high half.
                stmt(LOAD, data_arg_lo(4) + 4),
                jump(JEQ, 0, 0, 1),
                ret_allow,
                ret_notify,
            ];
            checks.push((nr as u32, check));
        }
    }

    if traps.data {
        // `fcntl(F_SETFL)`, which may change the `O_APPEND` of a dummy.
        let fcntl = vec![
            stmt(LOAD, data_arg_lo(1)),
            jump(JEQ, libc::F_SETFL as u32, 0, 1),
            ret_notify,
            ret_allow,
        ];
        checks.push((libc::SYS_fcntl as u32, fcntl));
    }

    // `mmap` of a file: `MAP_ANONYMOUS` isn't set in `args[3]`, and `args[4]`, an `int` for the
    // kernel, isn't -1.
    if traps.data {
        let check = vec![
            stmt(LOAD, data_arg_lo(3)),
            jump(JSET, libc::MAP_ANONYMOUS as u32, 3, 0),
            stmt(LOAD, data_arg_lo(4)),
            jump(JEQ, u32::MAX, 1, 0),
            ret_notify,
            ret_allow,
        ];
        checks.push((libc::SYS_mmap as u32, check));
    }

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

    checks.sort_unstable_by_key(|(nr, _)| *nr);
    program.extend(dispatch(&checks));

    program
}

/// The code that runs the check of the syscall in the accumulator among `checks`, which are
/// sorted by syscall number, and allows the syscalls without one.
///
/// A binary search over the syscall numbers, so that every syscall, even a frequent one that
/// isn't trapped, takes a few comparisons, rather than one for each check before its own. The
/// kernel caches the verdict of a syscall whose check doesn't look at its arguments, but runs the
/// program for every call of the others, like `sendto`, `recvfrom`, `mmap` and `socket`.
fn dispatch(checks: &[(u32, Vec<libc::sock_filter>)]) -> Vec<libc::sock_filter> {
    /// The maximum number of checks that the code makes one after the other, rather than splitting
    /// them.
    const LINEAR_CHECKS: usize = 4;

    let mut code = Vec::new();
    if checks.len() <= LINEAR_CHECKS {
        for (nr, check) in checks {
            let skip = u8::try_from(check.len()).expect("a check is shorter than 256 instructions");
            code.push(jump(JEQ, *nr, 0, skip));
            code.extend_from_slice(check);
        }
        code.push(stmt(RET, libc::SECCOMP_RET_ALLOW));
        return code;
    }

    let (low, high) = checks.split_at(checks.len() / 2);
    let (split, _) = high.first().expect("the upper half has checks");
    let low = dispatch(low);
    let high = dispatch(high);
    // Jumps past the code of `low` for the syscall numbers from the first check of `high` on.
    code.extend([jump(JGE, *split, 0, 1), stmt(JA, low.len() as u32)]);
    code.extend(low);
    code.extend(high);

    code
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
