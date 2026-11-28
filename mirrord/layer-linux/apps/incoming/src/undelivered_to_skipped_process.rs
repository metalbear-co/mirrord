//! Hands a remote connection that the supervisor couldn't deliver to the next accept, which is in a
//! process that the supervisor skips. That process gets the connection with its real peer.
//!
//! `undelivered-to-skipped-process <port>` listens on 0.0.0.0:`<port>`, and waits for a remote
//! connection, whose accept fails with `EFAULT` on an address that isn't mapped. Then the program
//! executes itself as `skipped-acceptor`, a name that the test skips, with
//! `--skipped-accept <fd>`. That process accepts the connection on the listener, and its peer,
//! including from `getpeername`, must be the real 127.0.0.1 of the intproxy's connection.

use core::assert_matches;
use std::{
    mem,
    net::Ipv4Addr,
    os::fd::{AsRawFd, BorrowedFd, RawFd},
};

use anyhow::{Context, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, READY_TIMEOUT, UNMAPPED, accept, accept_into, tcp_listener},
    net::{Address, expect_address, wait_readable},
    process::{Child, exec_self},
};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, fcntl},
    sys::wait::WaitStatus,
};

use crate::WATCHDOG_SECONDS;

#[derive(Parser)]
struct Args {
    port: u16,

    /// The listener on which the skipped process accepts. The program passes it when it executes
    /// that process.
    #[arg(long)]
    skipped_accept: Option<RawFd>,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    match Args::parse() {
        Args {
            skipped_accept: Some(listener),
            ..
        } => skipped_accept(listener),

        Args {
            port,
            skipped_accept: None,
        } => fail_and_execute_skipped(port),
    }
}

/// Listens on 0.0.0.0:`port`, fails the accept of the remote connection, and executes the skipped
/// process.
fn fail_and_execute_skipped(port: u16) -> anyhow::Result<()> {
    let listener = tcp_listener(port, BACKLOG)?;
    // The skipped process gets the listener through the exec.
    fcntl(&listener, FcntlArg::F_SETFD(FdFlag::empty())).context("fcntl(F_SETFD)")?;

    if !wait_readable(&listener, READY_TIMEOUT) {
        bail!("no remote connection within {READY_TIMEOUT:?}");
    }
    let mut len = mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    assert_matches!(
        // SAFETY: the kernel can't write to the address.
        unsafe { accept_into(&listener, UNMAPPED, &mut len) },
        Err(Errno::EFAULT),
        "accept with an invalid address should fail with EFAULT"
    );

    let port_arg = port.to_string();
    let listener_arg = listener.as_raw_fd().to_string();
    // SAFETY: the program doesn't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            let error = exec_self(
                "skipped-acceptor",
                &[&port_arg, "--skipped-accept", &listener_arg],
            );
            panic!("execute the skipped process: {error}");
        })
    }
    .context("fork")?;
    let status = child.wait().context("waitpid")?;
    assert_matches!(
        status,
        WaitStatus::Exited(_, 0),
        "the skipped process should exit with 0"
    );

    Ok(())
}

/// Accepts on the inherited `listener` in the skipped process.
fn skipped_accept(listener: RawFd) -> anyhow::Result<()> {
    // SAFETY: the parent passes its listener, which stays open across the exec.
    let listener = unsafe { BorrowedFd::borrow_raw(listener) };
    let (connection, peer) = accept(&listener).context("accept in the skipped process")?;
    expect_address(
        "the peer that the skipped process accepted",
        Ok(peer),
        Ipv4Addr::LOCALHOST,
        None,
    );
    expect_address(
        "getpeername in the skipped process",
        Address::peer(&connection),
        Ipv4Addr::LOCALHOST,
        None,
    );

    Ok(())
}
