use std::{
    fs::File,
    mem::DropGuard,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
        unix::{fs::FileExt, net::UnixStream},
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
use rustix::process::{PidfdFlags, pidfd_open};
use serde::{Deserialize, Serialize};

use super::*;
use crate::sys;

/// The kernel's `ERESTARTNOINTR`: a syscall replied with it is restarted after the signal
/// handler, see [`super::super::wait`].
const ERESTARTNOINTR: i32 = 513;

/// No syscall matches two checks of [`build`], which can then come in any order.
#[test]
fn checks_are_disjoint() {
    let all = [
        NOTIFY_DATA,
        NOTIFY_PATHS,
        LEGACY_PATHS,
        NOTIFY_EXEC,
        DENY,
        &[libc::SYS_mmap],
    ]
    .concat();
    assert!(all.iter().all_unique());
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

/// The state of a task from its `/proc/<tid>/stat`, like `S`, `D` or `T`: the first field
/// after the last `)`, because the name before it may contain one.
fn thread_state(stat: &File) -> Option<u8> {
    let mut buf = [0u8; 128];
    let len = stat.read_at(&mut buf, 0).ok()?;
    let stat = buf.get(..len)?;
    let name_end = stat.iter().rposition(|&byte| byte == b')')?;
    stat.get(name_end + 1..)?
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
}

/// Waits until the task is in `state`, see [`thread_state`].
fn wait_state(stat: &File, state: u8) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current = thread_state(stat);
        if current == Some(state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {:?}, the state is {:?}",
            state as char,
            current.map(char::from)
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
    wait_state(&stat, b'S');
    thread::sleep(Duration::from_millis(50));
    assert_eq!(thread_state(&stat), Some(b'S'));

    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, pid.as_raw(), pid.as_raw(), libc::SIGUSR1) },
        0
    );
    wait_state(&stat, b'D');
    respond(listener.as_fd(), notif.id, 0, -ERESTARTNOINTR);

    let restarted = receive(listener.as_fd());
    assert_ne!(restarted.id, notif.id);
    assert_eq!(restarted.pid, notif.pid);
    assert_eq!(restarted.data.nr, notif.data.nr);
    assert_eq!(restarted.data.args, [1, 2, 3, 4, 5, 6]);
    assert_eq!(
        unsafe { libc::syscall(libc::SYS_tgkill, pid.as_raw(), pid.as_raw(), libc::SIGUSR1) },
        0
    );
    wait_state(&stat, b'D');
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
