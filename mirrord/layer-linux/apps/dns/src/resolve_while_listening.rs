//! Listens on a TCP port of every address, without accepting connections, and checks that a name
//! resolves to an address while it listens: `resolve-while-listening <port> <name> <ip>`.

use std::net::{Ipv4Addr, TcpListener};

use anyhow::Context;
use clap::Parser;
use layer_linux_apps_common::{arm_watchdog, dns::Expected};

/// The program's arguments.
#[derive(Parser)]
struct Arguments {
    /// The port that the program listens on.
    port: u16,

    /// The name that the program resolves.
    name: String,

    /// The only address that the name must resolve to.
    ip: Ipv4Addr,
}

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments { port, name, ip } = Arguments::parse();

    let _listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .with_context(|| format!("listen on port {port}"))?;
    Expected::Only(ip).check_both(&name);

    Ok(())
}
