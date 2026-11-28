//! Accepts with an `SO_RCVTIMEO`, which ends an accept that the supervisor emulates as it ends an
//! accept without the layer.
//!
//! `accept-timeout <port>` gives a TCP listener on 0.0.0.0:`<port>` an `SO_RCVTIMEO` of 500 ms,
//! and nothing arrives, so the accept must fail with `EAGAIN` after about 500 ms.

use core::assert_matches;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, RECEIVE_TIMEOUT, accept, tcp_listener},
    net::set_receive_timeout,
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
    set_receive_timeout(&listener, RECEIVE_TIMEOUT).context("setsockopt(SO_RCVTIMEO)")?;

    let start = Instant::now();
    let accepted = accept(&listener);
    let elapsed = start.elapsed();
    assert_matches!(
        accepted,
        Err(Errno::EAGAIN),
        "accept should fail with EAGAIN after {RECEIVE_TIMEOUT:?}, and returned after {elapsed:?}"
    );
    assert!(
        elapsed >= RECEIVE_TIMEOUT * 4 / 5 && elapsed <= Duration::from_millis(1500),
        "accept should fail with EAGAIN after {RECEIVE_TIMEOUT:?}, and failed after {elapsed:?}"
    );

    Ok(())
}
