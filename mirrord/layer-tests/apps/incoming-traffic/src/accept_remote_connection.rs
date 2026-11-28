//! Accepts a remote connection on a listener whose port the layer subscribes, and checks the
//! addresses that the program sees: the listener's own address, and the remote addresses of the
//! connection, which the layer fakes.
//!
//! `accept-remote-connection <port> [<peer ip> <local ip>]` listens on 0.0.0.0:`<port>`, whose
//! `getsockname` must give 0.0.0.0:`<port>`, and waits for a connection and accepts it. The
//! accepted peer and `getpeername` must give `<peer ip>`, and `getsockname` of the connection must
//! give `<local ip>:<port>`. The IPs are by default the ones of the tests' remote connections,
//! [`REMOTE_PEER_IP`] and [`POD_IP`].

use std::net::Ipv4Addr;

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, POD_IP, READY_TIMEOUT, REMOTE_PEER_IP, accept, tcp_listener},
    net::{Address, expect_address, wait_readable},
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    /// The peer that the connection should have.
    #[arg(default_value_t = REMOTE_PEER_IP)]
    peer_ip: Ipv4Addr,

    /// The IP of the connection's local address.
    #[arg(default_value_t = POD_IP)]
    local_ip: Ipv4Addr,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args {
        port,
        peer_ip,
        local_ip,
    } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    expect_address(
        "getsockname of the listener",
        Address::local(&listener),
        Ipv4Addr::UNSPECIFIED,
        Some(port),
    );

    assert!(
        wait_readable(&listener, READY_TIMEOUT),
        "a remote connection should arrive within {READY_TIMEOUT:?}"
    );
    let (connection, peer) = accept(&listener).context("accept")?;
    expect_address("the accepted peer", Ok(peer), peer_ip, None);
    expect_address(
        "getsockname of the connection",
        Address::local(&connection),
        local_ip,
        Some(port),
    );
    expect_address(
        "getpeername of the connection",
        Address::peer(&connection),
        peer_ip,
        None,
    );

    Ok(())
}
