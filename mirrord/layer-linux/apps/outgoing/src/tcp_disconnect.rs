//! Twice connects a TCP socket to the remote's HTTP server at 192.0.2.1:80, makes an HTTP request,
//! and disconnects the socket with `AF_UNSPEC`, after which `getpeername` must fail with
//! `ENOTCONN`.

use std::{net::TcpStream, os::fd::AsRawFd};

use anyhow::Context;
use layer_linux_apps_common::{
    net::{Address, expect_address, set_timeouts, tcp_socket},
    outgoing::{REMOTE_HTTP_PORT, REMOTE_IP, http_get, remote},
};
use nix::sys::socket::{AddressFamily, connect};

use crate::net::{disconnect, expect_not_connected};

pub fn main() -> anyhow::Result<()> {
    let stream = TcpStream::from(tcp_socket(AddressFamily::Inet)?);
    set_timeouts(&stream);
    for (attempt, path) in [(1, "/first"), (2, "/second")] {
        connect(stream.as_raw_fd(), &remote(REMOTE_HTTP_PORT))
            .with_context(|| format!("connect #{attempt}"))?;
        expect_address(
            "getpeername",
            Address::peer(&stream),
            REMOTE_IP,
            Some(REMOTE_HTTP_PORT),
        );
        http_get(&stream, path);
        disconnect(&stream);
        expect_not_connected(&stream, "the disconnected TCP socket");
    }

    Ok(())
}
