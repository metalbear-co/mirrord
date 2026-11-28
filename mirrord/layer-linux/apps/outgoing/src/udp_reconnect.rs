//! Connects a UDP socket to the remote's echo server at 192.0.2.1:9191. A `sendto` to the peer must
//! get the echo, and a connect that the kernel rejects must keep the peer. Then 6 reconnects
//! alternate between 9192 and 9191, each with an echo, and the program prints `RECONNECTED` and
//! keeps the socket open for 1.5 s, so that the test can check the intproxy's connections. Then
//! `AF_UNSPEC` must disconnect the socket.

use std::{os::fd::AsRawFd, thread, time::Duration};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_timeouts},
    outgoing::{
        REMOTE_IP, REMOTE_OTHER_UDP_PORT, REMOTE_UDP_PORT, connected_udp_socket, expect_datagram,
        remote, send_payload,
    },
};
use nix::{
    errno::Errno,
    sys::socket::{MsgFlags, SockaddrLike, connect, sendto},
    unistd::getpid,
};

use crate::net::{Call, disconnect, expect_not_connected};

pub fn main() -> anyhow::Result<()> {
    /// How many times the program reconnects the socket.
    const RECONNECTS: usize = 6;

    /// How long the program keeps the socket open after the reconnects.
    const RECONNECTED_HOLD: Duration = Duration::from_millis(1500);

    let socket = connected_udp_socket()?;
    set_timeouts(&socket);
    let remote_address = remote(REMOTE_UDP_PORT);
    let pid = getpid();

    // Sends `payload` on the connected socket, and expects its echo from the remote's `port`.
    let expect_echo_from = |payload: &str, port| {
        send_payload(&socket, payload);
        let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
        expect_datagram(payload, received, payload, port);
    };

    // A `sendto` to the peer, whose echo the connected socket must accept.
    let payload = format!("sendto-peer {pid}");
    sendto(
        socket.as_raw_fd(),
        payload.as_bytes(),
        &remote_address,
        MsgFlags::empty(),
    )
    .context("sendto the peer")?;
    let received = Call::Recvfrom.receive(&socket, MsgFlags::empty());
    expect_datagram("sendto the peer", received, &payload, REMOTE_UDP_PORT);

    // A connect that the kernel rejects keeps the peer.
    // SAFETY: the kernel reads only 4 bytes of the address, which holds more.
    let rejected =
        Errno::result(unsafe { libc::connect(socket.as_raw_fd(), remote_address.as_ptr(), 4) });
    assert_eq!(
        rejected,
        Err(Errno::EINVAL),
        "connect with a 4-byte address should fail with EINVAL"
    );
    expect_address(
        "getpeername after the failed connect",
        Address::peer(&socket),
        REMOTE_IP,
        Some(REMOTE_UDP_PORT),
    );
    expect_echo_from(&format!("after-einval {pid}"), REMOTE_UDP_PORT);

    // Reconnects to the two peers in turn. Each reconnect closes the intproxy's connection to the
    // previous peer, so only one connection stays open.
    for reconnect in 0..RECONNECTS {
        let port = if reconnect % 2 == 0 {
            REMOTE_OTHER_UDP_PORT
        } else {
            REMOTE_UDP_PORT
        };
        connect(socket.as_raw_fd(), &remote(port))
            .with_context(|| format!("reconnect #{reconnect} to port {port}"))?;
        expect_echo_from(&format!("reconnect-{reconnect} {pid}"), port);
    }
    println!("RECONNECTED");
    thread::sleep(RECONNECTED_HOLD);

    disconnect(&socket);
    expect_not_connected(&socket, "the disconnected UDP socket");

    Ok(())
}
