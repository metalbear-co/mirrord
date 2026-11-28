//! Sends datagrams to the remote's UDP echo server at the address in its argument on an
//! unconnected socket, and receives the echoes: with `sendto` and `recvfrom`, with `sendmsg` of
//! scattered buffers and `recvmsg`, and with two echoes that wait to be received at the same time.
//! The source of each echo must be the server's address.

use std::{
    io::{IoSlice, IoSliceMut},
    net::SocketAddrV4,
    os::fd::AsRawFd,
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    net::{Address, set_timeouts},
    outgoing::{Datagram, expect_datagram, udp_socket},
};
use nix::{
    sys::socket::{MsgFlags, RecvMsg, SockaddrIn, SockaddrStorage, recvmsg, sendmsg, sendto},
    unistd::getpid,
};

#[derive(Parser)]
struct Args {
    /// The address of the echo server.
    server: SocketAddrV4,
}

pub fn main() -> anyhow::Result<()> {
    let Args { server } = Args::parse();
    let socket = udp_socket()?;
    set_timeouts(&socket);
    let fd = socket.as_raw_fd();
    let address = SockaddrIn::from(server);
    let pid = getpid();

    let payload = format!("sendto-recvfrom {pid}");
    sendto(fd, payload.as_bytes(), &address, MsgFlags::empty()).context("sendto")?;
    let received = Datagram::receive_from(&socket);
    expect_datagram("sendto/recvfrom", received, &payload, server.port());

    let (first, second) = ("sendmsg-", format!("recvmsg {pid}"));
    let slices = [
        IoSlice::new(first.as_bytes()),
        IoSlice::new(second.as_bytes()),
    ];
    sendmsg(fd, &slices, &[], MsgFlags::empty(), Some(&address)).context("sendmsg")?;
    let mut buffer = [0; 2048];
    let mut slices = [IoSliceMut::new(&mut buffer)];
    let RecvMsg {
        bytes,
        address: source,
        flags,
        ..
    } = recvmsg::<SockaddrStorage>(fd, &mut slices, None, MsgFlags::empty()).context("recvmsg")?;
    assert!(
        !flags.contains(MsgFlags::MSG_TRUNC),
        "recvmsg should not set MSG_TRUNC"
    );
    let received = Datagram {
        payload: buffer.get(..bytes).unwrap_or_default().to_vec(),
        source: Address(source),
    };
    expect_datagram(
        "sendmsg/recvmsg",
        Ok(received),
        &format!("{first}{second}"),
        server.port(),
    );

    // Two datagrams that wait at the same time.
    let (first, second) = (format!("burst-1 {pid}"), format!("burst-2 {pid}"));
    sendto(fd, first.as_bytes(), &address, MsgFlags::empty())
        .and_then(|_| sendto(fd, second.as_bytes(), &address, MsgFlags::empty()))
        .context("sendto of the burst")?;
    for payload in [&first, &second] {
        let received = Datagram::receive_from(&socket);
        expect_datagram("burst recvfrom", received, payload, server.port());
    }

    Ok(())
}
