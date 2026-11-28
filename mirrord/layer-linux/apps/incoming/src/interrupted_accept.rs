//! Interrupts with a signal an accept that the supervisor emulates, and the signal must interrupt
//! the accept as it interrupts an accept without the layer.
//!
//! `interrupted-accept <mode> <port>` accepts on a TCP listener on 0.0.0.0:`<port>`. The accept
//! blocks, and a helper thread sends a signal once the main thread has been blocked in it for
//! 500 ms, as `/proc/self/task/<tid>/{stat,syscall}` show. The modes:
//!
//! - `eintr`: a `SIGUSR1` handler without `SA_RESTART`, so the accept must fail with `EINTR`;
//! - `eintr-again`: like `eintr`, and then the program connects to the listener, waits until
//!   `poll` reports the connection, and accepts it, with nothing lost;
//! - `restart`: a `SIGUSR1` handler with `SA_RESTART`, so the accept restarts. Once the restarted
//!   accept blocks, the program prints `ACCEPTING AGAIN`, and the accept must return the remote
//!   connection that the test sends then;
//! - `restart-early`: like `restart`, but the handler connects to the listener and waits until the
//!   connection is pending, so the restarted accept must return that connection;
//! - `term`: `SIGTERM`, with its default action, which must kill the program;
//! - `timeo-restart`: `SA_RESTART`, and an `SO_RCVTIMEO` of 5 s, so the accept must fail with
//!   `EINTR`, because the kernel doesn't restart the calls on a socket with a timeout.

use core::assert_matches;
use std::{
    net::{Ipv4Addr, SocketAddr},
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{
        ACCEPT, BACKLOG, READY_TIMEOUT, REMOTE_PEER_IP, accept, connect_with_token, local_port,
        tcp_listener,
    },
    net::{Address, expect_address, set_receive_timeout, wait_readable},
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
        socket::{MsgFlags, recv},
    },
    unistd::{getpid, gettid},
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    mode: InterruptMode,

    port: u16,
}

/// The connection that the `restart-early` handler makes to the listener of the interrupted
/// accept.
#[derive(Debug)]
struct EarlyConnection {
    /// The listener of the interrupted accept.
    listener: RawFd,

    /// The listener's address.
    address: SocketAddr,

    /// What the connection sends.
    token: String,

    /// The connection's descriptor, or -1 before the handler has connected.
    client: AtomicI32,

    /// Whether the handler saw the connection pending on the listener.
    pending: AtomicBool,
}

/// The connection of the `restart-early` handler, which `main` sets before it installs the
/// handler.
static EARLY_CONNECTION: OnceLock<EarlyConnection> = OnceLock::new();

/// The `SIGUSR1` handler of `restart-early`: the first time it runs, it makes the
/// [`EARLY_CONNECTION`], and waits until the connection is pending.
extern "C" fn connect_early(_: libc::c_int) {
    if HANDLED.fetch_add(1, Ordering::SeqCst) != 0 {
        return;
    }
    let Some(early) = EARLY_CONNECTION.get() else {
        return;
    };

    let errno = Errno::last_raw();
    if let Ok(client) = connect_with_token(early.address, &early.token) {
        early.client.store(client.into_raw_fd(), Ordering::SeqCst);
    }
    // SAFETY: `main` keeps the listener open while the handler may run.
    let listener = unsafe { BorrowedFd::borrow_raw(early.listener) };
    early
        .pending
        .store(wait_readable(&listener, READY_TIMEOUT), Ordering::SeqCst);
    Errno::set_raw(errno);
}

pub fn main() -> anyhow::Result<()> {
    /// The `SO_RCVTIMEO` of `timeo-restart`, longer than the test.
    const LONG_RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);

    arm_watchdog(WATCHDOG_SECONDS);
    let Args { mode, port } = Args::parse();

    let token = format!("interrupt-{}", getpid());
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = tcp_listener(port, BACKLOG)?;
    if mode == InterruptMode::TimeoRestart {
        set_receive_timeout(&listener, LONG_RECEIVE_TIMEOUT).context("setsockopt(SO_RCVTIMEO)")?;
    }

    let (handler, flags): (extern "C" fn(libc::c_int), _) = match mode {
        InterruptMode::Eintr | InterruptMode::EintrAgain | InterruptMode::Term => {
            (count_signal, SaFlags::empty())
        }
        InterruptMode::Restart | InterruptMode::TimeoRestart => (count_signal, SaFlags::SA_RESTART),
        InterruptMode::RestartEarly => {
            let early = EarlyConnection {
                listener: listener.as_raw_fd(),
                address,
                token: token.clone(),
                client: AtomicI32::new(-1),
                pending: AtomicBool::new(false),
            };
            EARLY_CONNECTION.set(early).expect("`main` runs once");
            (connect_early, SaFlags::SA_RESTART)
        }
    };
    handle_sigusr1(handler, flags)?;
    // The program may inherit `SIGTERM` ignored.
    // SAFETY: the default action is no handler.
    unsafe { signal(Signal::SIGTERM, SigHandler::SigDfl) }.context("signal(SIGTERM)")?;

    let main_thread = gettid();
    let task = Task::open(main_thread)?;
    with_signals_blocked(|| {
        thread::spawn(move || {
            assert!(
                task.wait_until_sleeping_in(&ACCEPT),
                "the main thread should block in accept within {BLOCK_TIMEOUT:?}"
            );
            thread::sleep(BLOCKED_FOR);
            assert!(
                task.sleeps_in(&ACCEPT),
                "the main thread should still be blocked in accept"
            );
            let sent = if mode == InterruptMode::Term {
                kill(getpid(), Signal::SIGTERM)
            } else {
                signal_thread(main_thread, Signal::SIGUSR1)
            };
            sent.expect("send the signal");

            if mode == InterruptMode::Restart {
                let deadline = Instant::now() + BLOCK_TIMEOUT;
                while HANDLED.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    task.wait_until_sleeping_in(&ACCEPT),
                    "the main thread should block in the restarted accept within \
                     {BLOCK_TIMEOUT:?}"
                );
                println!("ACCEPTING AGAIN");
            }
        })
    });

    let accepted = accept(&listener);
    match mode {
        InterruptMode::Eintr | InterruptMode::TimeoRestart => {
            assert_matches!(accepted, Err(Errno::EINTR), "accept should fail with EINTR");
        }
        InterruptMode::EintrAgain => {
            assert_matches!(accepted, Err(Errno::EINTR), "accept should fail with EINTR");
            accept_after_eintr(&listener, address, &token)?;
        }
        InterruptMode::Restart => {
            let (_, peer) = accepted.context("the restarted accept")?;
            expect_address(
                "the peer of the restarted accept, a remote connection",
                Ok(peer),
                REMOTE_PEER_IP,
                None,
            );
        }
        InterruptMode::RestartEarly => {
            let early = EARLY_CONNECTION.get().expect("set before the handler");
            let client = early.client.load(Ordering::SeqCst);
            if client < 0 {
                bail!("the handler failed to connect to the listener");
            }
            // SAFETY: the handler stored the descriptor of the connection that it made.
            let client = unsafe { OwnedFd::from_raw_fd(client) };
            assert!(
                early.pending.load(Ordering::SeqCst),
                "the connection that the handler made should be pending"
            );
            let (connection, peer) = accepted.context("the restarted accept")?;
            expect_own_connection("the restarted accept", &connection, peer, &client, &token)?;
        }
        InterruptMode::Term => bail!("still alive after SIGTERM"),
    }
    expect_handled_once();

    Ok(())
}

/// Connects to the listener of the interrupted accept at `address`, and accepts the connection,
/// which must be the program's, with `token`.
fn accept_after_eintr(listener: &OwnedFd, address: SocketAddr, token: &str) -> anyhow::Result<()> {
    let client = connect_with_token(address, token).context("connect to the listener")?;
    if !wait_readable(listener, READY_TIMEOUT) {
        bail!("accept after EINTR: the connection was never pending");
    }
    let (connection, peer) = accept(listener).context("accept after EINTR")?;

    expect_own_connection("accept after EINTR", &connection, peer, &client, token)
}

/// Checks that `connection`, which an accept returned with `peer`, is the connection of `client`,
/// which sent `token`.
fn expect_own_connection(
    what: &str,
    connection: &OwnedFd,
    peer: Address,
    client: &OwnedFd,
    token: &str,
) -> anyhow::Result<()> {
    expect_address(
        &format!("{what}: the real peer, with the client's port"),
        Ok(peer),
        Ipv4Addr::LOCALHOST,
        local_port(client),
    );
    if !wait_readable(connection, READY_TIMEOUT) {
        bail!("{what}: no data on the accepted connection, which isn't the client's");
    }
    let mut buf = [0; 128];
    let len = recv(connection.as_raw_fd(), &mut buf, MsgFlags::empty())
        .with_context(|| format!("{what}: recv, expected \"{token}\""))?;
    let received = buf.get(..len).unwrap_or_default();
    assert_eq!(
        String::from_utf8_lossy(received),
        token,
        "{what} should receive the client's token"
    );
    Ok(())
}
