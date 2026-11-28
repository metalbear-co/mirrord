//! Makes a TCP connection to each address in its arguments, sends `ping` on it, and expects the
//! echo, whether the connection goes to the remote, whose peer the test plays, or to an echo
//! server of the test on the local machine.

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::net::set_timeouts;

#[derive(Parser)]
struct Args {
    /// The addresses to connect to, one after the other.
    #[arg(required = true)]
    addresses: Vec<SocketAddr>,

    /// Arguments that the program ignores, like the options of a debugger, whose ports a layer
    /// detects in the command line.
    #[arg(last = true)]
    ignored: Vec<String>,
}

pub fn main() -> anyhow::Result<()> {
    let Args { addresses, .. } = Args::parse();
    for address in addresses {
        let mut stream =
            TcpStream::connect(address).with_context(|| format!("connect({address})"))?;
        set_timeouts(&stream);
        let mut echo = [0; 4];
        stream
            .write_all(b"ping")
            .and_then(|()| stream.read_exact(&mut echo))
            .with_context(|| format!("the echo of {address}"))?;
        assert_eq!(&echo, b"ping", "{address} should echo the payload");
    }

    Ok(())
}
