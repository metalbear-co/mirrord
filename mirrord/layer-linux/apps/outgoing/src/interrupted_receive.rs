//! Makes the receive in its first argument, which the supervisor executes, on a UDP socket
//! connected to the remote's echo server at 192.0.2.1:9191, and interrupts it with a signal, which
//! must interrupt it as it would without the layer. The call blocks, and a helper thread sends a
//! signal once the main thread has been blocked in it for 500 ms, as
//! `/proc/self/task/<tid>/{stat,syscall}` show. The modes, see [`InterruptMode`]:
//!
//! - `eintr`: a `SIGUSR1` handler without `SA_RESTART`, so the call must fail with `EINTR`;
//! - `eintr-again`: like `eintr`, and then the program makes the call twice more, with a datagram
//!   queued each time, which the call must return, with nothing lost or duplicated;
//! - `restart`: a `SIGUSR1` handler with `SA_RESTART`, so the call restarts, and must return the
//!   datagram that the helper sends once the restarted call has been blocked for 500 ms;
//! - `restart-early`: like `restart`, but the handler sends the datagram and waits until it's
//!   queued, so the restarted call must return it;
//! - `term`: `SIGTERM`, with its default action, which must kill the program;
//! - `timeo-restart`: `SA_RESTART`, and an `SO_RCVTIMEO` of 5 s, so the call must fail with
//!   `EINTR`, because the kernel doesn't restart the calls on a socket with a timeout.

use std::{
    os::fd::{AsRawFd, BorrowedFd, RawFd},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    net::{set_receive_timeout, wait_readable},
    outgoing::{REMOTE_UDP_PORT, connected_udp_socket, expect_datagram, send_payload},
    signals::{
        HANDLED, InterruptMode, count_signal, expect_handled_once, handle_sigusr1, signal_thread,
        with_signals_blocked,
    },
    task::{BLOCK_TIMEOUT, BLOCKED_FOR, Task},
};
use nix::{
    errno::Errno,
    sys::{
        signal::{SaFlags, SigHandler, Signal, kill, signal},
        socket::{MsgFlags, send},
    },
    unistd::{getpid, gettid},
};

use crate::net::{Call, READY_TIMEOUT};

#[derive(Parser)]
struct Args {
    /// The receive that the signal interrupts.
    call: Call,

    mode: InterruptMode,
}

/// The datagram that the `restart-early` handler sends.
#[derive(Debug)]
struct EarlyDatagram {
    /// The socket of the interrupted call.
    socket: RawFd,

    /// What the datagram carries.
    payload: String,

    /// Whether the handler saw the echo queued on the socket.
    queued: AtomicBool,
}

/// The datagram of the `restart-early` handler, which [`main`] sets before it installs the
/// handler.
static EARLY_DATAGRAM: OnceLock<EarlyDatagram> = OnceLock::new();

/// The `SIGUSR1` handler of `restart-early`: the first time it runs, it sends the
/// [`EARLY_DATAGRAM`], and waits until the echo is queued.
extern "C" fn send_early(_: libc::c_int) {
    if HANDLED.fetch_add(1, Ordering::SeqCst) != 0 {
        return;
    }
    let Some(early) = EARLY_DATAGRAM.get() else {
        return;
    };

    let errno = Errno::last_raw();
    let _ = send(early.socket, early.payload.as_bytes(), MsgFlags::empty());
    // SAFETY: `main` keeps the socket open while the handler may run.
    let socket = unsafe { BorrowedFd::borrow_raw(early.socket) };
    early
        .queued
        .store(wait_readable(&socket, READY_TIMEOUT), Ordering::SeqCst);
    Errno::set_raw(errno);
}

pub fn main() -> anyhow::Result<()> {
    /// The `SO_RCVTIMEO` of `timeo-restart`, longer than the test.
    const LONG_RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);

    let Args { call, mode } = Args::parse();
    let pid = getpid();
    let payload = format!("interrupt-{pid}");
    let socket = connected_udp_socket()?;
    call.warm_up(&socket);
    if mode == InterruptMode::TimeoRestart {
        set_receive_timeout(&socket, LONG_RECEIVE_TIMEOUT).context("setsockopt(SO_RCVTIMEO)")?;
    }

    let (handler, flags): (extern "C" fn(libc::c_int), _) = match mode {
        InterruptMode::Eintr | InterruptMode::EintrAgain | InterruptMode::Term => {
            (count_signal, SaFlags::empty())
        }
        InterruptMode::Restart | InterruptMode::TimeoRestart => (count_signal, SaFlags::SA_RESTART),
        InterruptMode::RestartEarly => {
            let early = EarlyDatagram {
                socket: socket.as_raw_fd(),
                payload: payload.clone(),
                queued: AtomicBool::new(false),
            };
            EARLY_DATAGRAM.set(early).expect("`main` runs once");
            (send_early, SaFlags::SA_RESTART)
        }
    };
    handle_sigusr1(handler, flags)?;
    // The program may inherit `SIGTERM` ignored.
    // SAFETY: the default action is no handler.
    unsafe { signal(Signal::SIGTERM, SigHandler::SigDfl) }.context("signal(SIGTERM)")?;

    let main_thread = gettid();
    let task = Task::open(main_thread)?;
    let syscall = [call.syscall()];
    let helper_socket = socket.as_raw_fd();
    let helper_payload = payload.clone();
    // The helper thread's checks panic, which ends the program even though the main thread is
    // blocked in the call under test, because the programs are built with `panic=abort`.
    with_signals_blocked(|| {
        thread::spawn(move || {
            assert!(
                task.wait_until_sleeping_in(&syscall),
                "the main thread should block in {call} within {BLOCK_TIMEOUT:?}"
            );
            thread::sleep(BLOCKED_FOR);
            assert!(
                task.sleeps_in(&syscall),
                "the main thread should still be blocked in {call}"
            );

            if mode == InterruptMode::Term {
                kill(pid, Signal::SIGTERM).expect("kill");
                return;
            }
            signal_thread(main_thread, Signal::SIGUSR1).expect("tgkill");
            if mode != InterruptMode::Restart {
                return;
            }

            // Waits until the handler has run, and the restarted call has been blocked for
            // `BLOCKED_FOR`.
            let deadline = Instant::now() + BLOCK_TIMEOUT;
            while HANDLED.load(Ordering::SeqCst) == 0 {
                assert!(
                    Instant::now() <= deadline,
                    "the SIGUSR1 handler should run within {BLOCK_TIMEOUT:?}"
                );
                thread::sleep(Duration::from_millis(1));
            }
            assert!(
                task.wait_until_sleeping_in(&syscall),
                "the main thread should block in the restarted {call} within {BLOCK_TIMEOUT:?}"
            );
            thread::sleep(BLOCKED_FOR);
            assert!(
                task.sleeps_in(&syscall),
                "the main thread should still be blocked in the restarted {call}"
            );
            send(helper_socket, helper_payload.as_bytes(), MsgFlags::empty())
                .expect("send from the helper thread");
        })
    });

    let received = call.receive(&socket, MsgFlags::empty());
    match mode {
        InterruptMode::Eintr | InterruptMode::TimeoRestart => {
            assert_eq!(
                received.map(drop),
                Err(Errno::EINTR),
                "{call} should fail with EINTR"
            );
        }
        InterruptMode::EintrAgain => {
            assert_eq!(
                received.map(drop),
                Err(Errno::EINTR),
                "{call} should fail with EINTR"
            );
            for again in 1..=2 {
                let payload = format!("again-{again}-{pid}");
                let what = format!("{call} #{again} after EINTR");
                send_payload(&socket, &payload);
                assert!(
                    wait_readable(&socket, READY_TIMEOUT),
                    "{what}: the echo of \"{payload}\" should be queued"
                );
                let received = call.receive(&socket, MsgFlags::empty());
                expect_datagram(&what, received, &payload, REMOTE_UDP_PORT);
            }
        }
        InterruptMode::Restart => {
            expect_datagram("restarted call", received, &payload, REMOTE_UDP_PORT);
        }
        InterruptMode::RestartEarly => {
            let early = EARLY_DATAGRAM.get().expect("set before the handler");
            assert!(
                early.queued.load(Ordering::SeqCst),
                "the echo of the datagram that the handler sent should be queued"
            );
            expect_datagram("restarted call", received, &payload, REMOTE_UDP_PORT);
        }
        InterruptMode::Term => bail!("still alive after SIGTERM"),
    }
    expect_handled_once();
    call.expect_empty(
        "nothing left or duplicated",
        &socket,
        MsgFlags::MSG_DONTWAIT,
    );

    Ok(())
}
