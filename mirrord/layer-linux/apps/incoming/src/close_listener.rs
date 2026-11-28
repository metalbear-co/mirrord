//! Closes a listener whose port the supervisor subscribed, which the supervisor then unsubscribes
//! while the program still runs.
//!
//! `close-listener <port> <linger ms>` listens on 0.0.0.0:`<port>`, prints `LISTENING`, closes the
//! listener, prints `CLOSED`, and sleeps `<linger ms>`, so that the test can check the subscription
//! while the program runs.

use std::{thread, time::Duration};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, tcp_listener},
};
use nix::unistd;

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    linger: u64,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port, linger } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    println!("LISTENING");
    unistd::close(listener).context("close")?;
    println!("CLOSED");
    thread::sleep(Duration::from_millis(linger));

    Ok(())
}
