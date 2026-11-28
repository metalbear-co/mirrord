//! Accepts without blocking on a listener whose accepts the supervisor emulates.
//!
//! `non-blocking-accept <port>` makes a TCP listener on 0.0.0.0:`<port>` non-blocking, so the
//! accept must fail with `EAGAIN` immediately. Then the program prints `POLLING`, and once `poll`
//! reports the remote connection that the test sends then, the accept must return it.

use core::assert_matches;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, READY_TIMEOUT, REMOTE_PEER_IP, accept, tcp_listener},
    net::{expect_address, set_nonblocking, wait_readable},
};
use nix::errno::Errno;

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    set_nonblocking(&listener, true).context("fcntl(O_NONBLOCK)")?;

    let start = Instant::now();
    let accepted = accept(&listener);
    let elapsed = start.elapsed();
    assert_matches!(
        accepted,
        Err(Errno::EAGAIN),
        "the non-blocking accept should fail with EAGAIN"
    );
    assert!(
        elapsed <= Duration::from_secs(1),
        "the non-blocking accept should fail with EAGAIN right away, and took {elapsed:?}"
    );

    println!("POLLING");
    if !wait_readable(&listener, READY_TIMEOUT) {
        bail!("poll: no remote connection within {READY_TIMEOUT:?}");
    }
    let (_, peer) = accept(&listener).context("accept after poll")?;
    expect_address(
        "the peer of the accept after poll",
        Ok(peer),
        REMOTE_PEER_IP,
        None,
    );

    Ok(())
}
