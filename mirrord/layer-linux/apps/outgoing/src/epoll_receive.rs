//! Adds a non-blocking UDP socket connected to the remote's echo server at 192.0.2.1:9191 to an
//! epoll, which must report no event while the socket is empty, and `EPOLLIN` once a datagram
//! arrives. The call in its argument, which the supervisor executes, must return the datagram,
//! with the remote's source, and then epoll must report no event, and the call must fail with
//! `EAGAIN`.

use std::os::fd::AsRawFd;

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    net::set_nonblocking,
    outgoing::{REMOTE_UDP_PORT, connected_udp_socket, expect_datagram, send_payload},
};
use nix::{
    sys::{
        epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout},
        socket::MsgFlags,
    },
    unistd::getpid,
};

use crate::net::{Call, READY_TIMEOUT};

#[derive(Parser)]
struct Args {
    /// The receive that the program checks.
    call: Call,
}

pub fn main() -> anyhow::Result<()> {
    let Args { call } = Args::parse();
    let socket = connected_udp_socket()?;
    call.warm_up(&socket);
    set_nonblocking(&socket, true).context("fcntl(O_NONBLOCK)")?;
    let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)
        .and_then(|epoll| {
            let event = EpollEvent::new(EpollFlags::EPOLLIN, socket.as_raw_fd() as u64);
            epoll.add(&socket, event).map(|()| epoll)
        })
        .context("epoll setup")?;

    let mut events = [EpollEvent::empty()];
    let waited = epoll.wait(&mut events, EpollTimeout::ZERO);
    assert_eq!(
        waited,
        Ok(0),
        "epoll_wait on the empty socket should return no events"
    );

    let payload = format!("epoll-{}", getpid());
    send_payload(&socket, &payload);
    let timeout = EpollTimeout::try_from(READY_TIMEOUT).expect("the timeout is 5 s");
    let waited = epoll.wait(&mut events, timeout);
    let [event] = &events;
    assert_eq!(
        waited,
        Ok(1),
        "epoll_wait should return an event within {READY_TIMEOUT:?}"
    );
    assert!(
        event.events().contains(EpollFlags::EPOLLIN),
        "epoll_wait should return EPOLLIN, and returns {:?}",
        event.events()
    );
    assert_eq!(
        event.data(),
        socket.as_raw_fd() as u64,
        "epoll_wait should return the socket's event"
    );
    let received = call.receive(&socket, MsgFlags::empty());
    expect_datagram("after epoll_wait", received, &payload, REMOTE_UDP_PORT);

    let waited = epoll.wait(&mut events, EpollTimeout::ZERO);
    assert_eq!(
        waited,
        Ok(0),
        "epoll_wait on the emptied socket should return no events"
    );
    call.expect_empty("the emptied socket", &socket, MsgFlags::empty());

    Ok(())
}
