//! Listens with two listeners that share an address with `SO_REUSEPORT`, and so share the
//! subscription of the address.
//!
//! `reuseport-listeners <port> <linger ms>` listens on 0.0.0.0:`<port>` with two listeners with
//! `SO_REUSEPORT`. It closes the second one, waits for a remote connection on the first one and
//! accepts it, and the connection's peer must be the tests' remote peer. Then it closes the first
//! one, prints `CLOSED`, and sleeps `<linger ms>`, so that the test can check the subscription
//! while the program runs.

use std::{thread, time::Duration};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{READY_TIMEOUT, REMOTE_PEER_IP, accept},
    net::{expect_address, wait_readable},
};
use nix::unistd;

use crate::{WATCHDOG_SECONDS, reuseport_listener};

#[derive(Parser)]
struct Args {
    port: u16,

    linger: u64,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port, linger } = Args::parse();

    let first = reuseport_listener(port)?;
    let second = reuseport_listener(port)?;
    unistd::close(second).context("close")?;

    if !wait_readable(&first, READY_TIMEOUT) {
        bail!("no remote connection on the first listener within {READY_TIMEOUT:?}");
    }
    let (_, peer) = accept(&first).context("accept")?;
    expect_address(
        "the peer of the remote connection on the first listener",
        Ok(peer),
        REMOTE_PEER_IP,
        None,
    );
    unistd::close(first).context("close")?;
    println!("CLOSED");
    thread::sleep(Duration::from_millis(linger));

    Ok(())
}
