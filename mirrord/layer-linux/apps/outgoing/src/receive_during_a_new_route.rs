//! Receives with the call in its argument, which the supervisor executes, in a thread, on a new
//! unconnected UDP socket, before the first `sendto` to 192.0.2.1:9191 creates the socket's route,
//! and again before the first `sendto` to 192.0.2.1:9192 creates another. Each call must return
//! the echo, with the remote's source.

use std::{os::fd::AsRawFd, sync::mpsc, thread};

use clap::Parser;
use layer_linux_apps_common::{
    net::set_timeouts,
    outgoing::{REMOTE_OTHER_UDP_PORT, REMOTE_UDP_PORT, expect_datagram, remote, udp_socket},
    signals::with_signals_blocked,
    task::{BLOCK_TIMEOUT, Task},
};
use nix::{
    sys::socket::{MsgFlags, sendto},
    unistd::{getpid, gettid},
};

use crate::net::Call;

#[derive(Parser)]
struct Args {
    /// The receive that the program checks.
    call: Call,
}

pub fn main() -> anyhow::Result<()> {
    let Args { call } = Args::parse();
    let socket = udp_socket()?;
    set_timeouts(&socket);
    let pid = getpid();

    // Receives in a thread, which blocks before the `sendto` of `payload` to the remote's `port`
    // creates the route, and expects the echo from that port.
    let receive_during_route = |what: &str, port, payload: &str| {
        let (tid_tx, tid_rx) = mpsc::channel();
        let received = thread::scope(|scope| {
            let receiver = with_signals_blocked(|| {
                scope.spawn(|| {
                    let _ = tid_tx.send(gettid());
                    call.receive(&socket, MsgFlags::empty())
                })
            });
            let tid = tid_rx.recv().expect("the receiver sends its tid");
            let task = Task::open(tid).expect("open the receiving thread's files");
            assert!(
                task.wait_until_sleeping_in(&[call.syscall()]),
                "{what}: the receiving thread should block in {call} within {BLOCK_TIMEOUT:?}"
            );
            sendto(
                socket.as_raw_fd(),
                payload.as_bytes(),
                &remote(port),
                MsgFlags::empty(),
            )
            .unwrap_or_else(|error| panic!("{what}: sendto: {error}"));
            receiver.join().expect("the receiver doesn't panic")
        });
        expect_datagram(what, received, payload, port);
    };

    receive_during_route(
        "the receive before the first route",
        REMOTE_UDP_PORT,
        &format!("first-route {pid}"),
    );
    receive_during_route(
        "the receive before the second route",
        REMOTE_OTHER_UDP_PORT,
        &format!("second-route {pid}"),
    );

    Ok(())
}
