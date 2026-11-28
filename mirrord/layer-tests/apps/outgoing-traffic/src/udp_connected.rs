//! Sends datagrams to the remote's UDP echo server at 192.0.2.1:9191 on a connected socket, and
//! receives the echoes: with `send` and `recv`, with `write` and `read`, and with `send` and
//! `recvfrom`. The source that `recvfrom` gives, and the peer that `getpeername` gives, must be the
//! remote's address.

use std::os::fd::AsRawFd;

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_timeouts},
    outgoing::{
        Datagram, REMOTE_IP, REMOTE_UDP_PORT, connected_udp_socket, expect_datagram, expect_payload,
    },
};
use nix::{
    sys::socket::{MsgFlags, recv, send},
    unistd::{getpid, read, write},
};

pub fn main() -> anyhow::Result<()> {
    let socket = connected_udp_socket()?;
    set_timeouts(&socket);
    expect_address(
        "getpeername",
        Address::peer(&socket),
        REMOTE_IP,
        Some(REMOTE_UDP_PORT),
    );

    let fd = socket.as_raw_fd();
    let pid = getpid();
    let mut buffer = [0; 2048];
    let payload = format!("send-recv {pid}");
    send(fd, payload.as_bytes(), MsgFlags::empty()).context("send")?;
    let received =
        recv(fd, &mut buffer, MsgFlags::empty()).map(|len| buffer.get(..len).unwrap_or_default());
    expect_payload("send/recv", received, &payload);

    let payload = format!("write-read {pid}");
    write(&socket, payload.as_bytes()).context("write")?;
    let received = read(&socket, &mut buffer).map(|len| buffer.get(..len).unwrap_or_default());
    expect_payload("write/read", received, &payload);

    let payload = format!("send-recvfrom {pid}");
    send(fd, payload.as_bytes(), MsgFlags::empty()).context("send")?;
    let received = Datagram::receive_from(&socket);
    expect_datagram("send/recvfrom", received, &payload, REMOTE_UDP_PORT);

    Ok(())
}
