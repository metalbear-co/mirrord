//! Listens on a bound socket only a while after the bind, which the supervisor must still
//! subscribe when it reads the live sockets from `/proc/net` rather than from `sock_diag`.
//!
//! `late-listen <port> <pause ms>` binds a TCP socket to 0.0.0.0:`<port>`, and listens only after
//! `<pause ms>`. Then it waits for a remote connection and accepts it, and the connection's peer
//! must be the tests' remote peer.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
    thread,
    time::Duration,
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, READY_TIMEOUT, REMOTE_PEER_IP, accept, listen},
    net::{expect_address, tcp_socket, wait_readable},
};
use nix::sys::socket::{AddressFamily, SockaddrIn, bind};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    pause: u64,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port, pause } = Args::parse();

    let listener = tcp_socket(AddressFamily::Inet)?;
    let address = SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
    bind(listener.as_raw_fd(), &address).with_context(|| format!("bind 0.0.0.0:{port}"))?;
    thread::sleep(Duration::from_millis(pause));
    listen(&listener, BACKLOG).context("listen")?;

    if !wait_readable(&listener, READY_TIMEOUT) {
        bail!("no remote connection within {READY_TIMEOUT:?}");
    }
    let (_, peer) = accept(&listener).context("accept")?;
    expect_address("the accepted peer", Ok(peer), REMOTE_PEER_IP, None);

    Ok(())
}
