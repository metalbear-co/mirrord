//! Restarts a blocking connect to the program's own listener, which the supervisor bound to
//! another port. The restarted connect must complete in the kernel, and no thread of the supervisor
//! may wait for it.
//!
//! `restarted-connect-to-own-listener <port>` listens on 0.0.0.0:`<port>` with a backlog of 0,
//! and fills the backlog with connections to 127.0.0.1:`<port>`. Then its blocking connect to
//! 127.0.0.1:`<port>`, which waits for room in the backlog, gets an `SA_RESTART` signal. Once the
//! connect has restarted, the test checks that no thread of the supervisor waits in a connect, see
//! [`supervisor`]. Then the program accepts, and the connect must return 0.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::{AsFd, AsRawFd},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{accept_without_address, tcp_listener},
    net::{tcp_socket, wait_readable},
    signals::{
        HANDLED, count_signal, expect_handled_once, handle_sigusr1, signal_thread,
        with_signals_blocked,
    },
    task::{BLOCK_TIMEOUT, BLOCKED_FOR, Task},
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
    sys::{
        signal::{SaFlags, Signal},
        socket::{
            AddressFamily, SockFlag, SockType, SockaddrIn, connect, getsockopt, socket,
            sockopt::SocketError,
        },
    },
    unistd::gettid,
};

use crate::{WATCHDOG_SECONDS, supervisor};

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    /// The maximum time that a connection to a listener whose backlog has room takes.
    const ESTABLISH_TIMEOUT: Duration = Duration::from_millis(300);

    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = tcp_listener(port, 0)?;
    let address = SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));

    // The kernel drops the SYN of a connection that doesn't fit in the backlog, so the first
    // connection that doesn't complete in time shows that the backlog is full. The ones that
    // complete stay open in the backlog.
    let mut queued = Vec::new();
    let mut full = false;
    for _ in 0..8 {
        let client = socket(
            AddressFamily::Inet,
            SockType::Stream,
            SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
            None,
        )
        .context("socket")?;
        match connect(client.as_raw_fd(), &address) {
            Ok(()) | Err(Errno::EINPROGRESS) => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("the non-blocking connect to {address}"));
            }
        }
        let mut fds = [PollFd::new(client.as_fd(), PollFlags::POLLOUT)];
        let established = poll(&mut fds, ESTABLISH_TIMEOUT.as_millis() as u16) == Ok(1)
            && getsockopt(&client, SocketError) == Ok(0);
        if !established {
            full = true;
            break;
        }
        queued.push(client);
    }
    if !full {
        bail!("the backlog of {address} never filled");
    }

    handle_sigusr1(count_signal, SaFlags::SA_RESTART)?;
    let main_thread = gettid();
    let task = Task::open(main_thread)?;
    let connected = AtomicBool::new(false);
    let client = tcp_socket(AddressFamily::Inet)?;
    let connect_result = thread::scope(|scope| {
        with_signals_blocked(|| {
            scope.spawn(|| {
                assert!(
                    task.wait_until_sleeping_in(&[libc::SYS_connect]),
                    "the main thread should block in connect within {BLOCK_TIMEOUT:?}"
                );
                thread::sleep(BLOCKED_FOR);
                signal_thread(main_thread, Signal::SIGUSR1).expect("tgkill");
                let deadline = Instant::now() + BLOCK_TIMEOUT;
                while HANDLED.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                assert!(
                    task.wait_until_sleeping_in(&[libc::SYS_connect]),
                    "the main thread should block in the restarted connect within \
                     {BLOCK_TIMEOUT:?}"
                );
                // The helper gives the supervisor time to receive the restarted connect.
                thread::sleep(Duration::from_millis(300));
                supervisor::wait_for_the_check("the restarted connect");

                // Makes room in the backlog until the connect returns.
                while !connected.load(Ordering::SeqCst) {
                    if wait_readable(&listener, Duration::from_millis(100)) {
                        // The connection only has to leave the backlog.
                        let _ = accept_without_address(&listener);
                    }
                }
            })
        });

        let result = connect(client.as_raw_fd(), &address);
        connected.store(true, Ordering::SeqCst);
        result
    });

    connect_result.with_context(|| format!("the restarted connect to {address}"))?;
    expect_handled_once();

    Ok(())
}
