use std::{
    cell::Cell,
    collections::HashSet,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nix::{
    sys::{
        signal::{SaFlags, SigAction, SigEvent, SigHandler, SigevNotify, sigaction},
        timer::{Expiration, Timer, TimerSetTimeFlags},
        wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid},
    },
    time::ClockId,
    unistd::gettid,
};

use super::*;
use crate::supervisor::notify::{Listener, Response};

/// Forks the child that executes `command`, and waits until it has installed the filter.
///
/// # Safety
///
/// The test must not have started any thread. nextest runs each test in a process of its own,
/// whose other thread, libtest's main thread, only waits for the test, without holding a lock or
/// reading the umask, so the process then has a single thread as far as [`Launch::fork`] and
/// [`Restore::record`] are concerned.
pub(in crate::supervisor) unsafe fn launch_ready(command: &[&str]) -> (Launched, Starter, OwnedFd) {
    let command: Vec<OsString> = command.iter().map(OsString::from).collect();
    // SAFETY: the caller guarantees it.
    let restore = unsafe { Restore::record() }.unwrap();
    let traps = filter::Traps {
        data: true,
        outgoing: true,
        receives: true,
        incoming: true,
        ipv6: true,
        hostname: true,
    };
    // SAFETY: the caller guarantees it.
    match unsafe { Launch::fork(&command, None, &restore, None, traps, None) }.unwrap() {
        Launch::Ready {
            launched,
            starter,
            listener,
        } => (launched, starter, listener),
        Launch::Died { wstatus } => panic!("the program died: {wstatus:#x}"),
    }
}

/// The program runs under the filter, and the supervisor gets its trapped syscalls.
#[test]
fn trapped_syscalls_are_delivered() {
    // SAFETY: the test hasn't started any thread.
    let (launched, starter, listener) =
        unsafe { launch_ready(&["sh", "-c", "cat /etc/hostname > /dev/null; exit 3"]) };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let trapped = runtime.block_on(async {
        let listener = Listener::new(listener).unwrap();
        starter.start().unwrap();

        let mut trapped = HashSet::new();
        while let Some(notif) = listener.recv().await.unwrap() {
            trapped.insert(notif.nr);
            // The task may be gone already.
            let _ = listener.respond(notif.id, Response::Continue);
        }
        trapped
    });

    let pid = Pid::from_raw(launched.pid);
    assert_eq!(waitpid(pid, None).unwrap(), WaitStatus::Exited(pid, 3));
    assert!(trapped.contains(&libc::SYS_openat), "{trapped:?}");
    assert!(!trapped.contains(&libc::SYS_getpid), "{trapped:?}");
}

/// A signal that interrupts the listener's check for a pending notification doesn't make the
/// listener wait for a notification, which would block the runtime's thread, and with it the
/// reply that the program waits for, and doesn't make a notification look invalid, which
/// would leave its thread without a reply.
///
/// A timer signals the listener's thread every 20 µs, so that some of the checks, of the
/// thousands of notifications, are interrupted. Other threads take the listener's lock all the
/// time, so that the kernel sometimes waits for it during a check, and a signal then
/// interrupts that wait too. The program traps one syscall at a time, so a notification whose
/// readiness the listener misses would never be received.
#[test]
fn signals_do_not_block_the_listener() {
    extern "C" fn ignore(_: libc::c_int) {}

    // SAFETY: the test hasn't started any thread.
    let (launched, starter, listener) = unsafe {
        launch_ready(&[
            "sh",
            "-c",
            "i=0; while [ $i -lt 3000 ]; do : < /dev/null; i=$((i + 1)); done",
        ])
    };
    let pid = Pid::from_raw(launched.pid);

    let contending = Arc::new(AtomicBool::new(true));
    for _ in 0..3 {
        let listener = listener.try_clone().unwrap();
        let contending = contending.clone();
        std::thread::spawn(move || {
            // No notification has the id 0, so the kernel only takes the lock.
            let id = 0u64;
            while contending.load(Ordering::Relaxed) {
                let _ = sys::seccomp_notif_id_valid(listener.as_fd(), id);
            }
        });
    }
    // The listener's thread sends the program's wait status to the test.
    let (status_tx, status_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The handler has `SA_RESTART`, like the handlers of Tokio's signals: `poll` still fails
        // with `EINTR`, but a receive of a notification that waits keeps waiting.
        let action = SigAction::new(
            SigHandler::Handler(ignore),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: the handler does nothing.
        unsafe { sigaction(Signal::SIGUSR2, &action) }.unwrap();
        // The timer signals the thread until it ends.
        let mut timer = Timer::new(
            ClockId::CLOCK_MONOTONIC,
            SigEvent::new(SigevNotify::SigevThreadId {
                signal: Signal::SIGUSR2,
                thread_id: gettid().as_raw(),
                si_value: 0,
            }),
        )
        .unwrap();
        timer
            .set(
                Expiration::Interval(Duration::from_micros(20).into()),
                TimerSetTimeFlags::empty(),
            )
            .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // Nothing kills the program's threads, so every notification stays valid.
        let invalid = Rc::new(Cell::new(0));
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let listener = Listener::new(listener).unwrap();
            starter.start().unwrap();
            while let Some(notif) = listener.recv().await.unwrap() {
                // The checks run in another task, like the supervisor's handlers.
                let listener = listener.clone();
                let invalid = invalid.clone();
                tokio::task::spawn_local(async move {
                    // The task checks the notification many times, like the samples of a
                    // notification that the supervisor holds, see `super::wait`.
                    let invalid_checks = (0..50).filter(|_| !listener.is_valid(notif.id)).count();
                    invalid.set(invalid.get() + invalid_checks);
                    let _ = listener.respond(notif.id, Response::Continue);
                });
            }
        });

        // The timer still interrupts the wait.
        let status = loop {
            match waitpid(pid, None) {
                Err(Errno::EINTR) => {}
                status => break status,
            }
        };
        let _ = status_tx.send((status, invalid.get()));
    });

    let status = status_rx.recv_timeout(Duration::from_secs(20));
    contending.store(false, Ordering::Relaxed);

    let (status, invalid) =
        status.expect("the listener blocked its thread, or missed a notification");
    assert_eq!(invalid, 0, "valid notifications were reported invalid");
    assert_eq!(status, Ok(WaitStatus::Exited(pid, 0)));
}

/// A program that is never started is killed and reaped, instead of waiting forever.
#[test]
fn unstarted_program_is_killed() {
    // The `Starter` is dropped at the end of the block.
    let pid = {
        // SAFETY: the test hasn't started any thread.
        let (launched, _starter, _listener) = unsafe { launch_ready(&["true"]) };
        Pid::from_raw(launched.pid)
    };

    assert_eq!(waitpid(pid, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
}

/// When the program dies before it's started, for example if it was killed by a signal,
/// starting it succeeds, and its real status can be reaped.
#[test]
fn starting_a_killed_program_succeeds() {
    // SAFETY: the test hasn't started any thread.
    let (launched, starter, _listener) = unsafe { launch_ready(&["true"]) };
    let pid = Pid::from_raw(launched.pid);
    kill(pid, Signal::SIGTERM).unwrap();

    // Waits until it's dead, so that the write fails with `EPIPE`.
    waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT).unwrap();
    starter.start().unwrap();

    assert_eq!(
        waitpid(pid, None).unwrap(),
        WaitStatus::Signaled(pid, Signal::SIGTERM, false)
    );
}

/// A program that a service manager's socket activation started through the wrapper finds itself
/// named in `LISTEN_PID`, rather than the wrapper, and gets no `LISTEN_PIDFDID`, which would
/// identify the wrapper's pidfd. The wrapper is the supervisor's parent, which is the test's
/// parent here.
#[test]
fn socket_activation_names_the_program() {
    // SAFETY: nextest runs each test in a process of its own, whose other thread, libtest's main
    // thread, doesn't read the environment.
    unsafe {
        std::env::set_var(LISTEN_PID, getppid().to_string());
        std::env::set_var(LISTEN_PIDFDID, "1");
    }
    // SAFETY: the test hasn't started any thread.
    let (launched, starter, listener) = unsafe {
        launch_ready(&[
            "sh",
            "-c",
            r#"[ "$LISTEN_PID" = $$ ] && [ -z "${LISTEN_PIDFDID+set}" ]"#,
        ])
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = Listener::new(listener).unwrap();
        starter.start().unwrap();
        while let Some(notif) = listener.recv().await.unwrap() {
            // The task may be gone already.
            let _ = listener.respond(notif.id, Response::Continue);
        }
    });

    let pid = Pid::from_raw(launched.pid);
    assert_eq!(
        waitpid(pid, None).unwrap(),
        WaitStatus::Exited(pid, 0),
        "the program should find its own pid in LISTEN_PID, and no LISTEN_PIDFDID"
    );
}
