use std::{
    collections::HashSet,
    fs::File,
    mem::DropGuard,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
        unix::net::UnixStream,
    },
    sync::atomic::{AtomicI64, Ordering},
    thread,
    time::{Duration, Instant},
};

use itertools::Itertools;
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        prctl,
        signal::{
            SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, kill, sigaction,
            sigprocmask,
        },
        socket::{MsgFlags, recv, send},
        wait::{WaitStatus, waitpid},
    },
    unistd::{ForkResult, fork},
};
use procfs::process::ProcState;
use rustix::process::{PidfdFlags, pidfd_open};
use serde::{Deserialize, Serialize};

use super::*;
use crate::{supervisor::wait::thread_state, sys};

/// No syscall matches two checks of [`build`], which can then come in any order.
#[test]
fn checks_are_disjoint() {
    let all = [
        NOTIFY_DATA,
        NOTIFY_PATHS,
        LEGACY_PATHS,
        NOTIFY_EXEC,
        NOTIFY_ADDRESSES,
        NOTIFY_OUTGOING,
        NOTIFY_RECV,
        NOTIFY_INCOMING,
        NOTIFY_HOSTNAME,
        &[SEND_WITH_ADDRESS, RECV_WITH_ADDRESS],
        DENY,
        &[libc::SYS_mmap, libc::SYS_socket],
    ]
    .concat();
    assert!(all.iter().all_unique());
}

/// Runs `program` like the kernel, on the syscall `nr` of the native ABI with `args`, and
/// returns its action.
fn run(program: &[libc::sock_filter], nr: libc::c_long, args: [u64; 6]) -> u32 {
    run_counted(program, nr, args).0
}

/// [`run`], which also returns how many instructions the program ran.
fn run_counted(program: &[libc::sock_filter], nr: libc::c_long, args: [u64; 6]) -> (u32, usize) {
    let data = libc::seccomp_data {
        nr: nr as i32,
        arch: AUDIT_ARCH,
        instruction_pointer: 0,
        args,
    };
    let data = sys::as_bytes(&data);
    let mut accumulator = 0;
    let mut pc = 0;
    let mut ran = 0;
    loop {
        let insn = program
            .get(pc)
            .expect("the program should end with a return");
        pc += 1;
        ran += 1;
        let taken = match u32::from(insn.code) {
            LOAD => {
                let at = insn.k as usize;
                let word = data
                    .get(at..at + 4)
                    .expect("a load should stay within `seccomp_data`");
                accumulator = u32::from_ne_bytes(word.try_into().unwrap());
                continue;
            }
            AND => {
                accumulator &= insn.k;
                continue;
            }
            JA => {
                pc += insn.k as usize;
                continue;
            }
            RET => return (insn.k, ran),
            JEQ => accumulator == insn.k,
            JGE => accumulator >= insn.k,
            JSET => accumulator & insn.k != 0,
            code => panic!("unexpected instruction {code:#x}"),
        };
        pc += usize::from(if taken { insn.jt } else { insn.jf });
    }
}

/// All the traps, the most that the filter can trap.
const ALL: Traps = Traps {
    data: true,
    outgoing: true,
    receives: true,
    incoming: true,
    ipv6: true,
    hostname: true,
};

/// Each syscall gets the action of its check, and the others are allowed.
#[test]
fn every_syscall_gets_its_action() {
    let program = build(ALL);
    let notified: HashSet<libc::c_long> = [
        NOTIFY_DATA,
        NOTIFY_PATHS,
        LEGACY_PATHS,
        NOTIFY_EXEC,
        NOTIFY_ADDRESSES,
        NOTIFY_OUTGOING,
        NOTIFY_RECV,
        NOTIFY_INCOMING,
        NOTIFY_HOSTNAME,
    ]
    .into_iter()
    .flatten()
    .copied()
    .collect();
    // The arguments let the syscalls whose checks look at them continue: no address, an anonymous
    // mapping, and a socket that is neither IPv6 nor MPTCP.
    let args = [0, 0, 0, libc::MAP_ANONYMOUS as u64, 0, 0];
    for nr in 0..512 {
        let expected = if notified.contains(&nr) {
            libc::SECCOMP_RET_USER_NOTIF
        } else if DENY.contains(&nr) {
            libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32
        } else {
            libc::SECCOMP_RET_ALLOW
        };
        assert_eq!(run(&program, nr, args), expected, "syscall {nr}");
    }

    // Without `feature.hostname`, `uname` costs no trap.
    let without_hostname = build(Traps {
        hostname: false,
        ..ALL
    });
    assert_eq!(
        run(&without_hostname, libc::SYS_uname, args),
        libc::SECCOMP_RET_ALLOW
    );
}

/// A syscall takes a few comparisons to its check, even one that the kernel runs the program
/// for on every call, because the check looks at its arguments.
#[test]
fn checks_are_found_quickly() {
    let program = build(ALL);
    let no_address = [3, 0, 0, 0, 0, 0];
    for nr in [
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_socket,
        libc::SYS_mmap,
        libc::SYS_read,
        libc::SYS_getpid,
    ] {
        let (_, ran) = run_counted(&program, nr, no_address);
        assert!(ran <= 24, "syscall {nr} ran {ran} instructions");
    }
}

/// With `ipv6` off, the IPv6 sockets of the types that the `LD_PRELOAD` layer handles go to the
/// supervisor, and the other sockets are allowed.
#[test]
fn ipv6_sockets_are_trapped_without_ipv6() {
    let without_ipv6 = build(Traps { ipv6: false, ..ALL });
    let with_ipv6 = build(ALL);
    let socket = |domain: libc::c_int, ty: libc::c_int| [domain as u64, ty as u64, 0, 0, 0, 0];

    for ty in [
        libc::SOCK_STREAM,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
        libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK,
    ] {
        let args = socket(libc::AF_INET6, ty);
        assert_eq!(
            run(&without_ipv6, libc::SYS_socket, args),
            libc::SECCOMP_RET_USER_NOTIF
        );
        assert_eq!(
            run(&with_ipv6, libc::SYS_socket, args),
            libc::SECCOMP_RET_ALLOW
        );
    }
    for args in [
        socket(libc::AF_INET6, libc::SOCK_RAW),
        socket(libc::AF_INET, libc::SOCK_STREAM),
        socket(libc::AF_UNIX, libc::SOCK_STREAM),
    ] {
        assert_eq!(
            run(&without_ipv6, libc::SYS_socket, args),
            libc::SECCOMP_RET_ALLOW
        );
    }
    let mptcp = [
        libc::AF_INET6 as u64,
        libc::SOCK_STREAM as u64,
        262,
        0,
        0,
        0,
    ];
    assert_eq!(
        run(&with_ipv6, libc::SYS_socket, mptcp),
        libc::SECCOMP_RET_ERRNO | libc::EPROTONOSUPPORT as u32
    );
}

/// The receives go to the supervisor only when it fakes the sources of datagrams, and
/// `recvfrom` only with an address. The other socket syscalls go to it for the streams too.
#[test]
fn receives_are_trapped_only_for_datagrams() {
    let notify = libc::SECCOMP_RET_USER_NOTIF;
    let allow = libc::SECCOMP_RET_ALLOW;
    let with_address = [3, 0, 0, 0, 0x1000, 16];
    let outgoing = |receives| Traps {
        data: false,
        outgoing: true,
        receives,
        incoming: false,
        ipv6: true,
        hostname: false,
    };
    let streams_only = build(outgoing(false));
    let datagrams = build(outgoing(true));

    for nr in [
        libc::SYS_connect,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_sendmsg,
        libc::SYS_sendmmsg,
        libc::SYS_sendto,
    ] {
        assert_eq!(run(&streams_only, nr, with_address), notify, "{nr}");
        assert_eq!(run(&datagrams, nr, with_address), notify, "{nr}");
    }
    for nr in [libc::SYS_recvmsg, libc::SYS_recvmmsg, libc::SYS_recvfrom] {
        assert_eq!(run(&streams_only, nr, with_address), allow, "{nr}");
        assert_eq!(run(&datagrams, nr, with_address), notify, "{nr}");
    }
    assert_eq!(
        run(&datagrams, libc::SYS_recvfrom, [3, 0, 0, 0, 0, 0]),
        allow
    );
    let incoming_only = Traps {
        data: false,
        outgoing: false,
        receives: true,
        incoming: true,
        ipv6: true,
        hostname: false,
    };
    assert_eq!(
        run(&build(incoming_only), libc::SYS_recvmsg, with_address),
        allow
    );
}

/// The calls of the signal handler of [`held_thread_wants_attention`]'s child.
static HANDLED: AtomicI64 = AtomicI64::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    HANDLED.fetch_add(1, Ordering::Relaxed);
}

/// What [`trapping_child`] sends after its trapped syscall.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Report {
    /// The result of the trapped syscall.
    result: i64,

    /// The calls of the signal handler.
    handled: i64,
}

/// The longest encoding of a [`Report`].
const MAX_REPORT: usize = 32;

/// The child of [`held_thread_wants_attention`]: installs a filter that traps `getppid` with
/// [`install`], sends the listener's number over `sock`, makes the trapped syscall, and sends a
/// [`Report`]. It makes only async-signal-safe calls, and never returns.
///
/// # Safety
///
/// Only the child of the test's fork may call this, because it changes the state of the whole
/// process and ends it.
unsafe fn trapping_child(program: &[libc::sock_filter], sock: &UnixStream) -> ! {
    // SAFETY: `_exit` ends the child without running anything of the test's.
    let exit = |code: i32| -> ! { unsafe { libc::_exit(code) } };

    // The handler has no `SA_RESTART`, and `-ERESTARTNOINTR` restarts the call anyway.
    let action = SigAction::new(
        SigHandler::Handler(on_signal),
        SaFlags::empty(),
        SigSet::empty(),
    );
    // SAFETY: the handler only counts its calls.
    if unsafe { sigaction(Signal::SIGUSR1, &action) }.is_err()
        || sigprocmask(SigmaskHow::SIG_SETMASK, Some(&SigSet::empty()), None).is_err()
        || prctl::set_no_new_privs().is_err()
    {
        exit(1);
    }
    let Ok(listener) = install(program) else {
        exit(2);
    };
    let raw = listener.as_raw_fd().to_ne_bytes();
    if send(sock.as_raw_fd(), &raw, MsgFlags::MSG_NOSIGNAL) != Ok(raw.len()) {
        exit(3);
    }

    // The variadic arguments are 64-bit: an `i32` would leave the upper half of its slot
    // undefined.
    // SAFETY: the test replies to the trapped syscall, which ignores its arguments.
    let result = unsafe { libc::syscall(libc::SYS_getppid, 1i64, 2i64, 3i64, 4i64, 5i64, 6i64) };
    let report = Report {
        result: result as i64,
        handled: HANDLED.load(Ordering::Relaxed),
    };
    // The encoding into a buffer on the stack neither allocates nor takes a lock.
    let mut buffer = [0u8; MAX_REPORT];
    let Ok(len) =
        bincode::serde::encode_into_slice(report, &mut buffer, bincode::config::standard())
    else {
        exit(4);
    };
    let encoded = buffer.get(..len).unwrap_or_default();
    if send(sock.as_raw_fd(), encoded, MsgFlags::MSG_NOSIGNAL) != Ok(len) {
        exit(4);
    }

    exit(0)
}

/// Receives a notification, failing after a few seconds.
fn receive(listener: BorrowedFd<'_>) -> libc::seccomp_notif {
    let mut pollfds = [PollFd::new(listener, PollFlags::POLLIN)];
    assert_eq!(
        poll(&mut pollfds, PollTimeout::from(5000u16)),
        Ok(1),
        "no notification"
    );

    sys::seccomp_notif_recv(listener).expect("the notification should be received")
}

fn respond(listener: BorrowedFd<'_>, id: u64, val: i64, error: i32) {
    let resp = libc::seccomp_notif_resp {
        id,
        val,
        error,
        flags: 0,
    };
    sys::seccomp_notif_send(listener, &resp).expect("the response should be sent");
}

/// Waits until the task is in `state`, see [`thread_state`].
fn wait_state(stat: &File, state: ProcState) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current = thread_state(stat);
        if current == Some(state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {state:?}, the state is {current:?}"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

/// The kernel behavior that the D rule relies on (see [`super::super::wait`]), with the flags
/// of [`install`]: a thread whose notification the supervisor received sleeps in `S`, switches
/// to `D` when it gets a handled signal, and `-ERESTARTNOINTR` then runs the handler and
/// restarts the syscall with the same arguments, even without `SA_RESTART`. Any other reply,
/// which file syscalls get, completes the syscall, and the handler runs after it.
#[test]
fn held_thread_wants_attention() {
    let program = [
        stmt(LOAD, DATA_NR),
        jump(JEQ, libc::SYS_getppid as u32, 0, 1),
        stmt(RET, libc::SECCOMP_RET_USER_NOTIF),
        stmt(RET, libc::SECCOMP_RET_ALLOW),
    ];
    // The test's copy of the child's end closes at the end of the block, so that the test reads EOF
    // when the child dies.
    let (sock, child) = {
        let (sock, child_sock) = UnixStream::pair().unwrap();
        // SAFETY: the child makes only async-signal-safe calls, so it can't wait for a lock that
        // another thread of the test held during the fork.
        let pid = match unsafe { fork() }.unwrap() {
            ForkResult::Parent { child } => child,
            // SAFETY: this is the child of the fork.
            ForkResult::Child => unsafe { trapping_child(&program, &child_sock) },
        };
        // Kills and reaps the child when the test fails.
        let child = DropGuard::new(pid, |pid| {
            if thread::panicking() {
                let _ = kill(pid, Signal::SIGKILL);
                let _ = waitpid(pid, None);
            }
        });
        (sock, child)
    };
    let pid = *child;

    let mut raw = [0u8; 4];
    let read = recv(sock.as_raw_fd(), &mut raw, MsgFlags::empty());
    assert_eq!(read, Ok(4), "the child failed to install the filter");
    let pidfd = pidfd_open(
        rustix::process::Pid::from_raw(pid.as_raw()).unwrap(),
        PidfdFlags::empty(),
    )
    .unwrap();
    let listener = rustix::process::pidfd_getfd(
        pidfd.as_fd(),
        RawFd::from_ne_bytes(raw),
        rustix::process::PidfdGetfdFlags::empty(),
    )
    .unwrap();
    let stat = File::open(format!("/proc/{pid}/stat")).unwrap();

    let notif = receive(listener.as_fd());
    assert_eq!(notif.pid as libc::pid_t, pid.as_raw());
    assert_eq!(notif.data.nr as libc::c_long, libc::SYS_getppid);
    // Held without a signal: an interruptible sleep, which a restart code must not answer.
    wait_state(&stat, ProcState::Sleeping);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(thread_state(&stat), Some(ProcState::Sleeping));

    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, pid.as_raw(), pid.as_raw(), libc::SIGUSR1) },
        0
    );
    wait_state(&stat, ProcState::Waiting);
    respond(listener.as_fd(), notif.id, 0, -sys::ERESTARTNOINTR);

    let restarted = receive(listener.as_fd());
    assert_ne!(restarted.id, notif.id);
    assert_eq!(restarted.pid, notif.pid);
    assert_eq!(restarted.data.nr, notif.data.nr);
    assert_eq!(restarted.data.args, [1, 2, 3, 4, 5, 6]);
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, pid.as_raw(), pid.as_raw(), libc::SIGUSR1) },
        0
    );
    wait_state(&stat, ProcState::Waiting);
    respond(listener.as_fd(), restarted.id, 42, 0);

    let mut buffer = [0u8; MAX_REPORT];
    let read = recv(sock.as_raw_fd(), &mut buffer, MsgFlags::empty()).unwrap();
    let encoded = buffer.get(..read).unwrap();
    let (report, _): (Report, _) =
        bincode::serde::decode_from_slice(encoded, bincode::config::standard()).unwrap();
    assert_eq!(
        report,
        Report {
            result: 42,
            handled: 2
        }
    );
    assert_eq!(waitpid(pid, None), Ok(WaitStatus::Exited(pid, 0)));
}
