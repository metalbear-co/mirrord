//! Gives a UDP socket connected to the remote's echo server at 192.0.2.1:9191 an `SO_RCVTIMEO` of
//! 500 ms, and receives on it with the call in its argument, which the supervisor executes.
//! Nothing arrives, so the call must fail with `EAGAIN` after about 500 ms.

use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{net::set_receive_timeout, outgoing::connected_udp_socket};
use nix::{errno::Errno, sys::socket::MsgFlags};

use crate::net::Call;

#[derive(Parser)]
struct Args {
    /// The receive that the program checks.
    call: Call,
}

pub fn main() -> anyhow::Result<()> {
    /// The `SO_RCVTIMEO` of the receive.
    const RECEIVE_TIMEOUT: Duration = Duration::from_millis(500);

    let Args { call } = Args::parse();
    let socket = connected_udp_socket()?;
    call.warm_up(&socket);
    set_receive_timeout(&socket, RECEIVE_TIMEOUT).context("setsockopt(SO_RCVTIMEO)")?;

    let start = Instant::now();
    let received = call.receive(&socket, MsgFlags::empty()).map(drop);
    let elapsed = start.elapsed();
    assert_eq!(
        received,
        Err(Errno::EAGAIN),
        "{call} should fail with EAGAIN at the timeout, and returned after {elapsed:?}"
    );
    assert!(
        (RECEIVE_TIMEOUT * 4 / 5..=Duration::from_secs(3)).contains(&elapsed),
        "{call} should fail with EAGAIN after {RECEIVE_TIMEOUT:?}, and failed after {elapsed:?}"
    );

    Ok(())
}
