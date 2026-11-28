//! Connects a UDP socket to the remote's echo server at 192.0.2.1:9191, and executes itself as
//! `skipped-disconnecter`, a name that the test skips, with the socket's descriptor as its
//! argument. That process disconnects the socket with `AF_UNSPEC`, which disconnects it for the
//! program too: `getpeername` must then fail with `ENOTCONN`.

use core::assert_matches;
use std::os::fd::{AsRawFd, BorrowedFd, RawFd};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{
    outgoing::connected_udp_socket,
    process::{Child, exec_self},
};
use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    sys::wait::WaitStatus,
};

use crate::net::{disconnect, expect_not_connected};

#[derive(Parser)]
struct Args {
    /// The inherited socket that the skipped process disconnects. The program passes it when it
    /// executes itself.
    socket: Option<RawFd>,
}

pub fn main() -> anyhow::Result<()> {
    if let Args {
        socket: Some(socket),
    } = Args::parse()
    {
        // SAFETY: the program passes its socket, which stays open across the exec.
        let socket = unsafe { BorrowedFd::borrow_raw(socket) };
        disconnect(&socket);
        return Ok(());
    }

    let socket = connected_udp_socket()?;
    // The skipped process gets the socket through the exec.
    fcntl(&socket, FcntlArg::F_SETFD(FdFlag::empty())).context("fcntl(F_SETFD)")?;

    let socket_arg = socket.as_raw_fd().to_string();
    // SAFETY: the program doesn't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            let error = exec_self("skipped-disconnecter", &[&socket_arg]);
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

    expect_not_connected(&socket, "the socket that the skipped process disconnected");

    Ok(())
}
