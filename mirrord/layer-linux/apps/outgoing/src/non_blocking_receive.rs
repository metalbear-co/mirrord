//! Receives on a UDP socket connected to the remote's echo server at 192.0.2.1:9191 with the call
//! in its first argument, which the supervisor executes, made non-blocking with `O_NONBLOCK` or
//! `MSG_DONTWAIT`. On the empty socket, the call must fail with `EAGAIN` immediately. After `poll`
//! reports a datagram, the call must return it, with the remote's source, and then fail again.

use core::assert_matches;
use std::os::fd::AsFd;

use anyhow::Context;
use clap::{Parser, ValueEnum};
use layer_linux_apps_common::{
    net::set_nonblocking,
    outgoing::{REMOTE_UDP_PORT, connected_udp_socket, expect_datagram, send_payload},
};
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::MsgFlags,
    unistd::getpid,
};

use crate::net::{Call, READY_TIMEOUT};

/// How the program makes its receives non-blocking.
#[derive(Clone, Copy, ValueEnum)]
enum NonBlocking {
    /// `O_NONBLOCK` on the socket.
    #[value(name = "o_nonblock")]
    ONonblock,

    /// `MSG_DONTWAIT` on each receive.
    #[value(name = "dontwait")]
    DontWait,
}

#[derive(Parser)]
struct Args {
    /// The receive that the program checks.
    call: Call,

    how: NonBlocking,
}

pub fn main() -> anyhow::Result<()> {
    let Args { call, how } = Args::parse();
    let socket = connected_udp_socket()?;
    call.warm_up(&socket);
    let flags = match how {
        NonBlocking::ONonblock => {
            set_nonblocking(&socket, true).context("fcntl(O_NONBLOCK)")?;
            MsgFlags::empty()
        }
        NonBlocking::DontWait => MsgFlags::MSG_DONTWAIT,
    };

    call.expect_empty("an empty socket", &socket, flags);

    let payload = format!("nonblock-{}", getpid());
    send_payload(&socket, &payload);
    let mut fds = [PollFd::new(socket.as_fd(), PollFlags::POLLIN)];
    let timeout = PollTimeout::try_from(READY_TIMEOUT).expect("the timeout is 5 s");
    let polled = poll(&mut fds, timeout);
    let [fd] = &fds;
    assert_eq!(
        polled,
        Ok(1),
        "poll should return POLLIN within {READY_TIMEOUT:?}"
    );
    assert_matches!(
        fd.revents(),
        Some(events) if events.contains(PollFlags::POLLIN),
        "poll should return POLLIN within {READY_TIMEOUT:?}"
    );
    expect_datagram(
        "after poll",
        call.receive(&socket, flags),
        &payload,
        REMOTE_UDP_PORT,
    );

    call.expect_empty("the emptied socket", &socket, flags);
    let polled = poll(&mut fds, PollTimeout::ZERO);
    let [fd] = &fds;
    assert_eq!(
        polled,
        Ok(0),
        "poll on the emptied socket should return no events, and returns the revents {:?}",
        fd.revents()
    );

    Ok(())
}
