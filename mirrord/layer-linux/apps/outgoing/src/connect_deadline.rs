//! Connects a UDP socket to the remote's echo server at 192.0.2.1:9191, whose intproxy request the
//! test never answers. The connect must fail with `ENETUNREACH`, like a connect to a destination
//! without a route, once the remote timeout has passed, and within 2 s after it. The program takes
//! the remote timeout, in milliseconds.
//!
//! The intproxy answers a TCP connect itself, before the agent has connected, so only a datagram
//! socket's connect waits for the agent.

use std::{
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

use clap::Parser;
use layer_linux_apps_common::outgoing::{REMOTE_UDP_PORT, remote, udp_socket};
use nix::{errno::Errno, sys::socket::connect};

#[derive(Parser)]
struct Args {
    /// The remote timeout that the test gives the supervisor, in milliseconds.
    remote_timeout_ms: u64,
}

pub fn main() -> anyhow::Result<()> {
    let Args { remote_timeout_ms } = Args::parse();
    let remote_timeout = Duration::from_millis(remote_timeout_ms);

    let socket = udp_socket()?;
    let start = Instant::now();
    let result = connect(socket.as_raw_fd(), &remote(REMOTE_UDP_PORT));
    let elapsed = start.elapsed();
    assert_eq!(
        result,
        Err(Errno::ENETUNREACH),
        "the connect should fail after the remote timeout, and returned after {elapsed:?}"
    );
    assert!(
        (remote_timeout..=remote_timeout + Duration::from_secs(2)).contains(&elapsed),
        "the connect should fail after the remote timeout of {remote_timeout:?}, but failed after \
         {elapsed:?}"
    );

    Ok(())
}
