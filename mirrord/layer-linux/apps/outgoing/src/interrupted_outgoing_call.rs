//! Makes a blocking connect of a UDP socket to the remote's echo server at 192.0.2.1:9191, or a
//! `sendto` of a datagram to it on an unconnected socket, while the test delays the answer to the
//! intproxy's connect request. `SIGUSR1` interrupts the call once it has been blocked for 500 ms.
//! With `restart`, the handler has `SA_RESTART`, so the call must complete. With `eintr`, the
//! `sendto` must fail with `EINTR`, and complete once the program repeats it, while the connect
//! must complete anyway, because a datagram connect never waits in the kernel, so it never fails
//! with `EINTR`. Then the remote must echo a datagram once.
//!
//! The intproxy answers a TCP connect itself, before the agent has connected, so only the
//! datagrams wait for the agent.
use std::{os::fd::AsRawFd, thread};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use layer_linux_apps_common::{
    net::wait_readable,
    outgoing::{REMOTE_UDP_PORT, expect_datagram, remote, send_payload, udp_socket},
    signals::{
        count_signal, expect_handled_once, handle_sigusr1, signal_thread, with_signals_blocked,
    },
    task::{BLOCK_TIMEOUT, BLOCKED_FOR, Task},
};
use nix::{
    errno::Errno,
    sys::{
        signal::{SaFlags, Signal},
        socket::{MsgFlags, connect, sendto},
    },
    unistd::{getpid, gettid},
};

use crate::net::{Call, READY_TIMEOUT};

/// The outgoing call that the signal interrupts.
#[derive(Clone, Copy, ValueEnum)]
enum OutgoingCall {
    /// A connect to the remote's echo server.
    Connect,

    /// A `sendto` to the remote's echo server.
    Sendto,
}

impl OutgoingCall {
    /// The number of the call's syscall.
    fn syscall(self) -> libc::c_long {
        match self {
            Self::Connect => libc::SYS_connect,
            Self::Sendto => libc::SYS_sendto,
        }
    }
}

/// How the program installs its `SIGUSR1` handler.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// With `SA_RESTART`, so the call must complete.
    Restart,

    /// Without `SA_RESTART`, so the call must fail with `EINTR`, and complete when the program
    /// makes it again.
    Eintr,
}

#[derive(Parser)]
struct Args {
    call: OutgoingCall,

    mode: Mode,
}

pub fn main() -> anyhow::Result<()> {
    let Args { call, mode } = Args::parse();
    let restart = mode == Mode::Restart;
    let flags = if restart {
        SaFlags::SA_RESTART
    } else {
        SaFlags::empty()
    };
    handle_sigusr1(count_signal, flags)?;

    let socket = udp_socket()?;
    let payload = format!("outgoing-{}", getpid());
    let syscall = call.syscall();

    let main_thread = gettid();
    let task = Task::open(main_thread)?;
    // The helper thread's checks panic, which ends the program even though the main thread is
    // blocked in the call under test, because the programs are built with `panic=abort`.
    with_signals_blocked(|| {
        thread::spawn(move || {
            assert!(
                task.wait_until_sleeping_in(&[syscall]),
                "the main thread should block in the call within {BLOCK_TIMEOUT:?}"
            );
            thread::sleep(BLOCKED_FOR);
            assert!(
                task.sleeps_in(&[syscall]),
                "the main thread should still be blocked in the call, until the intproxy answers"
            );
            signal_thread(main_thread, Signal::SIGUSR1).expect("tgkill");
        })
    });

    // A datagram connect never waits in the kernel, so the supervisor restarts it in either mode.
    let interrupted = !restart && matches!(call, OutgoingCall::Sendto);
    let attempts = if interrupted { 2 } else { 1 };
    for attempt in 1..=attempts {
        let result = match call {
            OutgoingCall::Connect => connect(socket.as_raw_fd(), &remote(REMOTE_UDP_PORT)),
            OutgoingCall::Sendto => sendto(
                socket.as_raw_fd(),
                payload.as_bytes(),
                &remote(REMOTE_UDP_PORT),
                MsgFlags::empty(),
            )
            .map(drop),
        };
        if interrupted && attempt == 1 {
            assert_eq!(
                result,
                Err(Errno::EINTR),
                "the call #{attempt} should fail with EINTR"
            );
        } else {
            result.with_context(|| {
                format!("the call #{attempt} should complete while the request is still running")
            })?;
        }
    }
    expect_handled_once();

    if let OutgoingCall::Connect = call {
        send_payload(&socket, &payload);
    }
    assert!(
        wait_readable(&socket, READY_TIMEOUT),
        "the echo of \"{payload}\" should arrive"
    );
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram("echo", received, &payload, REMOTE_UDP_PORT);
    Call::Recvfrom.expect_empty("a single echo", &socket, MsgFlags::MSG_DONTWAIT);

    Ok(())
}
