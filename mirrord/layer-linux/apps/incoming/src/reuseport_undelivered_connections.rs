//! Delivers the connections that the supervisor couldn't deliver on one of two listeners that share
//! an address with `SO_REUSEPORT` to the accept on either listener.
//!
//! The supervisor keeps a listener readable with a connection of its own, and the kernel may queue
//! that connection on the other listener. The accept on the other listener must then return the
//! undelivered connection rather than the supervisor's connection.
//!
//! `reuseport-undelivered-connections <port> <rounds>` listens on 0.0.0.0:`<port>` with two
//! non-blocking listeners with `SO_REUSEPORT`. Then `<rounds>` times, it makes a connection to them
//! with a token of the round, whose accept fails with `EFAULT` on an address that isn't mapped.
//! Then `poll` must report one of the listeners readable, and an accept on it must return the
//! connection with the round's token. Each round gives the kernel another chance to pick the other
//! listener.

use std::{mem, net::Ipv4Addr, os::fd::AsFd};

use anyhow::{Context, anyhow, bail};
use clap::Parser;
use layer_linux_apps_common::{
    arm_watchdog,
    incoming::{READY_TIMEOUT, UNMAPPED, accept_into, accept_token, connect_with_token},
    net::set_nonblocking,
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};

use crate::{WATCHDOG_SECONDS, reuseport_listener};

#[derive(Parser)]
struct Args {
    port: u16,

    rounds: usize,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(WATCHDOG_SECONDS);
    let Args { port, rounds } = Args::parse();

    let listeners = [reuseport_listener(port)?, reuseport_listener(port)?];
    for listener in &listeners {
        set_nonblocking(listener, true).context("fcntl(O_NONBLOCK)")?;
    }

    for round in 0..rounds {
        let sent = format!("requeue-{round}");
        let _client = connect_with_token((Ipv4Addr::LOCALHOST, port), &sent)
            .with_context(|| format!("connect to 127.0.0.1:{port}"))?;

        // The listener that got the connection is the one whose accept doesn't fail with
        // `EAGAIN`.
        let mut failed_on = None;
        for (index, listener) in listeners.iter().enumerate() {
            let mut len = mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
            // SAFETY: the kernel can't write to the address.
            match unsafe { accept_into(listener, UNMAPPED, &mut len) } {
                Ok(_) => {
                    bail!(
                        "round {round}: the accept with an invalid address returned a connection"
                    );
                }
                Err(Errno::EFAULT) => {
                    failed_on = Some(index);
                    break;
                }
                Err(Errno::EAGAIN) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("round {round}: the accept with an invalid address")
                    });
                }
            }
        }
        let failed_on = failed_on
            .ok_or_else(|| anyhow!("round {round}: neither listener had the connection"))?;

        let mut fds = listeners
            .each_ref()
            .map(|listener| PollFd::new(listener.as_fd(), PollFlags::POLLIN));
        let timeout = PollTimeout::try_from(READY_TIMEOUT).expect("the timeout is 5 s");
        if !poll(&mut fds, timeout).is_ok_and(|ready| ready > 0) {
            bail!("round {round}: no listener was readable again within {READY_TIMEOUT:?}");
        }
        let readable = |fd: &PollFd| {
            fd.revents()
                .is_some_and(|events| events.contains(PollFlags::POLLIN))
        };
        let [first, second] = &listeners;
        let (ready, listener) = if fds.first().is_some_and(readable) {
            (0, first)
        } else {
            (1, second)
        };
        let accepted = accept_token(listener)
            .with_context(|| format!("round {round}: the accept on listener {ready}"))?;
        assert_eq!(
            accepted.token, sent,
            "round {round}: the accept on listener {ready}, after the failed one on listener \
             {failed_on}, should return the round's connection"
        );
    }

    Ok(())
}
