//! Accepts while the test stops and continues the program, which must not interrupt an accept
//! that the supervisor emulates, as it doesn't interrupt an accept without the layer.
//!
//! `stopped-accept <port>` prints `BLOCKING <pid> <tid>`, and accepts on 0.0.0.0:`<port>`, while
//! the test stops and continues the program, and then connects with the token `stop-token`. The
//! accept must return that connection, because `SIGSTOP` and `SIGTSTP` have no handler, so the
//! kernel restarts the call after `SIGCONT`.

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, accept_token, tcp_listener},
};
use nix::{
    sys::signal::{SigHandler, Signal, signal},
    unistd::{getpid, gettid},
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    // The test stops the program with `SIGTSTP` too, which the program may inherit ignored.
    // SAFETY: the default action is no handler.
    unsafe { signal(Signal::SIGTSTP, SigHandler::SigDfl) }.context("signal(SIGTSTP)")?;
    let listener = tcp_listener(port, BACKLOG)?;
    println!("BLOCKING {} {}", getpid(), gettid());

    let accepted = accept_token(&listener).context("accept, which a stop must not interrupt")?;
    assert_eq!(
        accepted.token, "stop-token",
        "the accepted connection should carry the test's token"
    );

    Ok(())
}
