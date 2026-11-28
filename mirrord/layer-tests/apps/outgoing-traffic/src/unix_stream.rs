//! Connects a Unix stream socket to the path in its argument, which only the remote has, sends
//! `ping`, and expects the remote to echo it. A second connect of the connected stream must fail
//! with `ENOENT`, because the kernel looks the path up first.

use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
};

use anyhow::Context;
use clap::Parser;
use nix::{
    errno::Errno,
    sys::socket::{UnixAddr, connect},
};

#[derive(Parser)]
struct Args {
    /// The path of the remote's Unix socket, which echoes what it receives.
    path: PathBuf,
}

pub fn main() -> anyhow::Result<()> {
    const PAYLOAD: &[u8] = b"ping";

    let Args { path } = Args::parse();
    let mut stream =
        UnixStream::connect(&path).with_context(|| format!("connect({})", path.display()))?;
    stream.write_all(PAYLOAD).context("write")?;
    let mut echo = [0; PAYLOAD.len()];
    stream.read_exact(&mut echo).context("read the echo")?;
    assert_eq!(
        &echo, PAYLOAD,
        "the remote Unix socket should echo the payload"
    );

    let again = connect(stream.as_raw_fd(), &UnixAddr::new(&path)?);
    assert_eq!(
        again,
        Err(Errno::ENOENT),
        "a second connect of the connected stream should fail with ENOENT"
    );

    Ok(())
}
