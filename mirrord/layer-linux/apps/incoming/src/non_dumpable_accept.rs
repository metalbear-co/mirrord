//! Accepts in a process that isn't dumpable, on a listener that it shares with a dumpable one. The
//! supervisor can't take such a process's sockets, so the accept fails rather than taking the
//! connection in the kernel, which could block the supervisor's own accept.
//!
//! `non-dumpable-accept <port>` listens on 0.0.0.0:`<port>`, and forks a child that makes itself
//! non-dumpable, and accepts a remote connection. The accept must fail with `EPERM`, unless the
//! supervisor can take the socket anyway, and then the accept returns the faked peer. Then the
//! parent accepts a remote connection, whose peer must be the tests' remote peer.

use core::assert_matches;
use std::os::fd::OwnedFd;

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, READY_TIMEOUT, REMOTE_PEER_IP, accept, tcp_listener},
    net::{expect_address, wait_readable},
    process::Child,
};
use nix::{
    errno::Errno,
    sys::{prctl, wait::WaitStatus},
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    // A failed check panics in the child, which ends with `SIGABRT`.
    // SAFETY: the program doesn't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            accept_while_non_dumpable(&listener);
            0
        })
    }
    .context("fork")?;
    let status = child.wait().context("waitpid")?;
    assert_matches!(
        status,
        WaitStatus::Exited(_, 0),
        "the non-dumpable child should exit with 0"
    );

    // The listener still works for the dumpable process.
    let (_, peer) = accept(&listener).context("the accept of the dumpable process")?;
    expect_address(
        "the peer that the dumpable process accepted",
        Ok(peer),
        REMOTE_PEER_IP,
        None,
    );

    Ok(())
}

/// Makes the child non-dumpable, and accepts a remote connection on `listener`.
fn accept_while_non_dumpable(listener: &OwnedFd) {
    prctl::set_dumpable(false).expect("prctl(PR_SET_DUMPABLE)");
    assert!(
        wait_readable(listener, READY_TIMEOUT),
        "a remote connection should come"
    );
    match accept(listener) {
        Err(Errno::EPERM) => {}
        // With `CAP_SYS_PTRACE`, the supervisor can take the socket anyway, and then the accept
        // returns the faked peer.
        Ok((_, peer)) => expect_address(
            "the peer that the non-dumpable process accepted",
            Ok(peer),
            REMOTE_PEER_IP,
            None,
        ),
        Err(error) => {
            panic!(
                "the accept of the non-dumpable process should fail with EPERM, and failed with \
                 {error}"
            )
        }
    }
}
