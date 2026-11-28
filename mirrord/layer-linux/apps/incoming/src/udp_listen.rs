//! Calls `listen` on a UDP socket that the supervisor bound to another port, which must fail as it
//! fails without the layer, and keep the socket's faked address.
//!
//! `udp-listen <port>` binds a UDP socket to 0.0.0.0:`<port>`, which another process holds, so the
//! supervisor binds another port. `listen` must fail with `EOPNOTSUPP`, and `getsockname` must
//! return `<port>` before and after it.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, listen, local_port},
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, SockFlag, SockType, SockaddrIn, bind, socket},
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let socket = socket(
        AddressFamily::Inet,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .context("socket")?;
    let address = SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
    bind(socket.as_raw_fd(), &address).with_context(|| format!("bind 0.0.0.0:{port}"))?;
    assert_eq!(
        local_port(&socket),
        Some(port),
        "getsockname should return the requested port"
    );

    assert_eq!(listen(&socket, BACKLOG), Err(Errno::EOPNOTSUPP));
    assert_eq!(
        local_port(&socket),
        Some(port),
        "getsockname should still return the requested port after the failed listen"
    );

    Ok(())
}
