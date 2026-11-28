//! Sends a datagram to the remote's echo server at 192.0.2.1:9191 from an unconnected UDP socket,
//! and then connects the socket to the same address, after which the socket must get the echo of
//! a `send`. The connect takes over the route of the datagram, with its intproxy connection, so
//! the remote keeps seeing the same source.

use std::os::fd::AsRawFd;

use anyhow::Context;
use layer_linux_apps_common::{
    net::set_timeouts,
    outgoing::{REMOTE_UDP_PORT, expect_datagram, remote, send_payload, udp_socket},
};
use nix::{
    sys::socket::{MsgFlags, connect, sendto},
    unistd::getpid,
};

use crate::net::Call;

pub fn main() -> anyhow::Result<()> {
    let socket = udp_socket()?;
    set_timeouts(&socket);
    let pid = getpid();

    let payload = format!("before-connect {pid}");
    sendto(
        socket.as_raw_fd(),
        payload.as_bytes(),
        &remote(REMOTE_UDP_PORT),
        MsgFlags::empty(),
    )
    .context("sendto")?;
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram(
        "the echo of the sendto",
        received,
        &payload,
        REMOTE_UDP_PORT,
    );

    connect(socket.as_raw_fd(), &remote(REMOTE_UDP_PORT)).context("connect")?;
    let payload = format!("after-connect {pid}");
    send_payload(&socket, &payload);
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram("the echo of the send", received, &payload, REMOTE_UDP_PORT);

    Ok(())
}
