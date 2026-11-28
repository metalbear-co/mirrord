//! Connects to the program's own listeners. The layer must send these connections to the
//! listeners rather than through the remote, even when another process listens on the requested
//! port and the layer bound the listener to another port.
//!
//! `connect-to-own-listener <port> [<listen ip>,<connect ip>]...` listens on `<listen ip>:<port>`
//! for each pair, with 0.0.0.0,127.0.0.1 as the default pair, and with `IPV6_V6ONLY` for an IPv6
//! address. Then for each pair, it connects to `<connect ip>:<port>`, and sends a token of the
//! pair. Then for each pair, the pair's listener must accept the connection with the pair's token.

use std::{
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use anyhow::Context;
use clap::Parser;
use itertools::Itertools;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, READY_TIMEOUT, accept_token, bind_and_listen, connect_with_token},
    net::{tcp_socket, wait_readable},
};
use nix::{
    sys::socket::{
        AddressFamily, setsockopt,
        sockopt::{Ipv6V6Only, ReuseAddr},
    },
    unistd::getpid,
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    /// The addresses of the listeners and of the connections to them.
    #[arg(default_value = "0.0.0.0,127.0.0.1")]
    pairs: Vec<Pair>,
}

/// The address that a listener listens on, and the address that the program connects to, from an
/// argument `<listen ip>,<connect ip>`.
#[derive(Clone)]
struct Pair {
    listen_ip: IpAddr,
    connect_ip: IpAddr,
}

impl FromStr for Pair {
    type Err = anyhow::Error;

    fn from_str(pair: &str) -> anyhow::Result<Self> {
        let (listen_ip, connect_ip) = pair
            .split_once(',')
            .context("a pair is `<listen ip>,<connect ip>`")?;
        Ok(Self {
            listen_ip: listen_ip.parse()?,
            connect_ip: connect_ip.parse()?,
        })
    }
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port, pairs } = Args::parse();

    let listeners = pairs
        .iter()
        .map(|pair| {
            let address = SocketAddr::new(pair.listen_ip, port);
            let family = if address.is_ipv6() {
                AddressFamily::Inet6
            } else {
                AddressFamily::Inet
            };
            let listener = tcp_socket(family)?;
            setsockopt(&listener, ReuseAddr, &true).context("setsockopt(SO_REUSEADDR)")?;
            if address.is_ipv6() {
                setsockopt(&listener, Ipv6V6Only, &true).context("setsockopt(IPV6_V6ONLY)")?;
            }
            bind_and_listen(&listener, address, BACKLOG)
                .with_context(|| format!("bind/listen {address}"))?;

            anyhow::Ok(listener)
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let tokens = (0..pairs.len())
        .map(|index| format!("own-{}-{index}", getpid()))
        .collect_vec();
    // The clients stay open until the program ends, so that their tokens can arrive.
    let _clients = pairs
        .iter()
        .zip(&tokens)
        .map(|(pair, token)| {
            let address = SocketAddr::new(pair.connect_ip, port);
            connect_with_token(address, token).with_context(|| format!("connect to {address}"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    for ((pair, token), listener) in pairs.iter().zip(&tokens).zip(&listeners) {
        let listen_address = SocketAddr::new(pair.listen_ip, port);
        let connect_address = SocketAddr::new(pair.connect_ip, port);
        assert!(
            wait_readable(listener, READY_TIMEOUT),
            "the connection to {connect_address} should reach the listener on {listen_address}"
        );
        let accepted =
            accept_token(listener).with_context(|| format!("accept on {listen_address}"))?;
        assert_eq!(
            accepted.token, *token,
            "the listener on {listen_address} should accept the connection to {connect_address}"
        );
    }

    Ok(())
}
