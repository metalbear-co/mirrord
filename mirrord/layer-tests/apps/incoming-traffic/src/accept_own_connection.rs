//! Accepts the program's own connections to its listener, which keep their real peer, whether the
//! layer subscribed the listener's port or kept the listener local.
//!
//! `accept-own-connection <port> [--ip <ip>] [--rounds <rounds>] [--pause <pause>]` listens on
//! `<ip>:<port>`, with `<ip>` 0.0.0.0 by default, and prints `LISTEN OK <ms>`, where `<ms>` is how
//! many milliseconds `listen` took. Then `<rounds>` times, once by default, it connects to
//! 127.0.0.1:`<port>`, accepts, prints `ACCEPT OK <ms>`, where `<ms>` is how many milliseconds the
//! accept took, and sleeps `<pause>` milliseconds. The accepted peer must be the client's real
//! address.

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, accept, connect_with_token, listen, local_port},
    net::{expect_address, tcp_socket},
};
use nix::sys::socket::{AddressFamily, SockaddrIn, bind, setsockopt, sockopt::ReuseAddr};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    /// The IP that the listener listens on.
    #[arg(long, default_value_t = Ipv4Addr::UNSPECIFIED)]
    ip: Ipv4Addr,

    /// How many connections the program makes and accepts.
    #[arg(long, default_value_t = 1)]
    rounds: usize,

    /// The pause after each accept, in milliseconds.
    #[arg(long, default_value_t = 0)]
    pause: u64,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args {
        port,
        ip,
        rounds,
        pause,
    } = Args::parse();

    let listener = tcp_socket(AddressFamily::Inet)?;
    setsockopt(&listener, ReuseAddr, &true).context("setsockopt(SO_REUSEADDR)")?;
    bind(
        listener.as_raw_fd(),
        &SockaddrIn::from(SocketAddrV4::new(ip, port)),
    )
    .with_context(|| format!("bind {ip}:{port}"))?;
    let start = Instant::now();
    listen(&listener, BACKLOG).context("listen")?;
    println!("LISTEN OK {}", start.elapsed().as_millis());

    for _ in 0..rounds {
        let client = connect_with_token((Ipv4Addr::LOCALHOST, port), "own")
            .with_context(|| format!("connect to 127.0.0.1:{port}"))?;
        let start = Instant::now();
        let (_, peer) = accept(&listener).context("accept")?;
        println!("ACCEPT OK {}", start.elapsed().as_millis());
        expect_address(
            "the accepted peer, the client's real address",
            Ok(peer),
            Ipv4Addr::LOCALHOST,
            local_port(&client),
        );
        thread::sleep(Duration::from_millis(pause));
    }

    Ok(())
}
