//! Binds a socket to the address of another listener of the program, which fails with `EADDRINUSE`
//! as it does without the layer, and succeeds once the program has closed that listener.
//!
//! `bind-to-own-listener-address <port>` listens on 0.0.0.0:`<port>` with `SO_REUSEADDR`. A bind
//! of another socket to the same address, with `SO_REUSEADDR` too, must fail with `EADDRINUSE`.
//! Then the program closes the listener, and the bind of the other socket must succeed right away.
//! The other socket then listens, and must accept the program's connection to 127.0.0.1:`<port>`.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{
        BACKLOG, READY_TIMEOUT, accept_token, bind_and_listen, connect_with_token, tcp_listener,
    },
    net::{tcp_socket, wait_readable},
};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, SockaddrIn, bind, setsockopt, sockopt::ReuseAddr},
    unistd,
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let first = tcp_listener(port, BACKLOG)?;
    let second = tcp_socket(AddressFamily::Inet)?;
    setsockopt(&second, ReuseAddr, &true).context("setsockopt(SO_REUSEADDR)")?;
    let address = SockaddrIn::from(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
    assert_eq!(
        bind(second.as_raw_fd(), &address),
        Err(Errno::EADDRINUSE),
        "the bind of another socket to the listener's address should fail with EADDRINUSE"
    );

    unistd::close(first).context("close")?;
    bind_and_listen(&second, (Ipv4Addr::UNSPECIFIED, port).into(), BACKLOG)
        .with_context(|| format!("bind/listen 0.0.0.0:{port} once the listener is closed"))?;
    let _client = connect_with_token((Ipv4Addr::LOCALHOST, port), "second")
        .with_context(|| format!("connect to 127.0.0.1:{port}"))?;
    assert!(
        wait_readable(&second, READY_TIMEOUT),
        "the connection should reach the new listener"
    );
    let accepted = accept_token(&second).context("accept")?;
    assert_eq!(
        accepted.token, "second",
        "the new listener should accept the program's connection"
    );

    Ok(())
}
