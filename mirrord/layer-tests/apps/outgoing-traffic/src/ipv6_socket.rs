//! Creates an IPv6 TCP socket, and checks that the call succeeds or fails with `EAFNOSUPPORT`, as
//! the test expects from `feature.network.ipv6`: `ipv6-socket allowed | refused`.

use clap::{Parser, ValueEnum};
use nix::{
    errno::Errno,
    sys::socket::{AddressFamily, SockFlag, SockType, socket},
};

#[derive(Parser)]
struct Args {
    /// What the call should return.
    outcome: Outcome,
}

/// What the call that creates the socket should return.
#[derive(Clone, Copy, ValueEnum)]
enum Outcome {
    /// A new socket.
    Allowed,

    /// The error `EAFNOSUPPORT`.
    Refused,
}

pub fn main() -> anyhow::Result<()> {
    let Args { outcome } = Args::parse();
    let expected = match outcome {
        Outcome::Allowed => Ok(()),
        Outcome::Refused => Err(Errno::EAFNOSUPPORT),
    };

    let created = socket(
        AddressFamily::Inet6,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    );
    assert_eq!(created.map(drop), expected, "socket(AF_INET6)");

    Ok(())
}
