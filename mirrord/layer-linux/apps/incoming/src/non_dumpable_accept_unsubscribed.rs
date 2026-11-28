//! Accepts in a process that isn't dumpable, on a listener whose subscription failed. The
//! supervisor still emulates the accepts on the listener, so the accept still fails rather than
//! taking a connection in the kernel.
//!
//! `non-dumpable-accept-unsubscribed <port>` listens on 0.0.0.0:`<port>` without blocking, and
//! forks a child that makes itself non-dumpable. The test refuses the subscription of the port. For
//! 2 s, every accept of the child must fail with `EPERM`, even after the subscription has failed. A
//! process with `CAP_SYS_PTRACE` skips the check, because the supervisor can take its sockets
//! anyway.

use core::assert_matches;
use std::{
    os::fd::AsFd,
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, accept, tcp_listener},
    net::set_nonblocking,
    process::Child,
};
use nix::{
    errno::Errno,
    sys::{prctl, wait::WaitStatus},
};
use procfs::process::Process;

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port } = Args::parse();

    let listener = tcp_listener(port, BACKLOG)?;
    set_nonblocking(&listener, true).context("set the listener non-blocking")?;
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

    Ok(())
}

/// Makes the child non-dumpable, and accepts on `listener` for a while, see the module's docs.
fn accept_while_non_dumpable(listener: &impl AsFd) {
    /// How long the child accepts. The test refuses the subscription right away, so the
    /// supervisor learns about the failure well within this time.
    const WATCH: Duration = Duration::from_secs(2);

    /// The pause between two accepts.
    const PAUSE: Duration = Duration::from_millis(10);

    /// The bit of `CAP_SYS_PTRACE`, from `linux/capability.h`.
    const CAP_SYS_PTRACE: u32 = 19;

    prctl::set_dumpable(false).expect("prctl(PR_SET_DUMPABLE)");
    let capabilities = Process::myself()
        .and_then(|process| process.status())
        .expect("read /proc/self/status")
        .capeff;
    if capabilities & (1 << CAP_SYS_PTRACE) != 0 {
        return;
    }

    let start = Instant::now();
    while start.elapsed() < WATCH {
        match accept(listener) {
            Err(Errno::EPERM) => thread::sleep(PAUSE),
            Ok((_, peer)) => {
                panic!(
                    "the accept of the non-dumpable process should fail with EPERM, and accepted \
                     {peer} itself"
                )
            }
            Err(error) => panic!(
                "an accept of the non-dumpable process should fail with EPERM, and failed with \
                 {error} after {:?}",
                start.elapsed()
            ),
        }
    }
}
