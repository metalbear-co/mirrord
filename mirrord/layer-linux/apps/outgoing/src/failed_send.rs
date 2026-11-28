//! Sends a datagram from a new UDP socket to the remote's echo server at 192.0.2.1:9191, or to
//! the port of 192.0.2.1 that `--port` names. The send fails before the intproxy's connection
//! carries anything. The program then closes the socket, prints `CLOSED`, and keeps running for
//! 20 s, so that the test can watch the intproxy's connections while the program runs. The ways
//! the send fails:
//!
//! - `too-big`: the datagram has 65,536 bytes, more than UDP takes, so the send must fail with
//!   `EMSGSIZE` after the kernel has bound the socket;
//! - `timed-out`: the socket has an `SO_SNDTIMEO` of 200 ms, and the test answers the route's
//!   request late, so the send must fail with `EAGAIN`, and the kernel never executes it.

use std::{os::fd::AsRawFd, thread, time::Duration};

use anyhow::Context;
use clap::{Parser, ValueEnum};
use layer_linux_apps_common::{
    net::set_send_timeout,
    outgoing::{REMOTE_UDP_PORT, remote, udp_socket},
};
use nix::{
    errno::Errno,
    sys::socket::{MsgFlags, sendto},
};

/// How the send fails.
#[derive(Clone, Copy, ValueEnum)]
enum Failure {
    TooBig,
    TimedOut,
}

#[derive(Parser)]
struct Args {
    /// The port of 192.0.2.1 that the program sends to.
    #[arg(long, default_value_t = REMOTE_UDP_PORT)]
    port: u16,

    failure: Failure,
}

pub fn main() -> anyhow::Result<()> {
    /// The length of the `too-big` datagram, more than the 65,507 bytes that UDP over IPv4 takes.
    const TOO_BIG: usize = 65_536;

    /// The `SO_SNDTIMEO` of the `timed-out` socket, shorter than the test's delay.
    const SEND_TIMEOUT: Duration = Duration::from_millis(200);

    /// How long the program keeps running after it has closed the socket.
    const HOLD: Duration = Duration::from_secs(20);

    let Args { port, failure } = Args::parse();
    {
        let socket = udp_socket()?;
        let (datagram, expected) = match failure {
            Failure::TooBig => (vec![0; TOO_BIG], Errno::EMSGSIZE),
            Failure::TimedOut => {
                set_send_timeout(&socket, SEND_TIMEOUT).context("setsockopt(SO_SNDTIMEO)")?;
                (b"late".to_vec(), Errno::EAGAIN)
            }
        };
        let sent = sendto(
            socket.as_raw_fd(),
            &datagram,
            &remote(port),
            MsgFlags::empty(),
        );
        assert_eq!(sent, Err(expected), "the send should fail with {expected}");
    }

    println!("CLOSED");
    thread::sleep(HOLD);

    Ok(())
}
