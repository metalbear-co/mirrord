//! Accepts with invalid address buffers on a listener whose accepts the supervisor emulates, which
//! must fail as they fail without the layer.
//!
//! `invalid-address-length <port>` accepts connections to a TCP listener on 0.0.0.0:`<port>` in
//! three ways. An accept with an address and a NULL length must fail with `EFAULT`, one with a
//! negative length must fail with `EINVAL`, and one with neither must succeed, as in the kernel.

use core::assert_matches;
use std::{mem::MaybeUninit, net::Ipv4Addr, ptr};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{BACKLOG, accept_into, accept_without_address, connect_with_token, tcp_listener},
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

    // The kernel drops the connection of a failed accept, and the supervisor keeps it for the
    // next accept, so each accept gets a new pending connection.
    let _clients = (0..3)
        .map(|_| connect_with_token((Ipv4Addr::LOCALHOST, port), "invalid-address-length"))
        .collect::<nix::Result<Vec<_>>>()
        .with_context(|| format!("connect to 127.0.0.1:{port}"))?;

    let mut address = MaybeUninit::<libc::sockaddr_storage>::uninit();
    assert_matches!(
        // SAFETY: the kernel can't write without a length.
        unsafe { accept_into(&listener, address.as_mut_ptr().cast(), ptr::null_mut()) },
        Err(Errno::EFAULT),
        "accept with an address and a NULL length should fail with EFAULT"
    );
    let mut negative = -1i32 as libc::socklen_t;
    assert_matches!(
        // SAFETY: the kernel doesn't write with a negative length.
        unsafe { accept_into(&listener, address.as_mut_ptr().cast(), &mut negative) },
        Err(Errno::EINVAL),
        "accept with a negative length should fail with EINVAL"
    );
    accept_without_address(&listener).context("accept without an address")?;

    Ok(())
}
