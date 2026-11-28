//! Checks the addresses of a remote name and of a local name in many threads at the same time:
//! `stress <threads> <iterations>` checks the addresses of `remote.test` and `local.test`
//! `<iterations>` times in each of `<threads>` threads.

use std::{net::Ipv4Addr, thread};

use clap::Parser;
use layer_linux_apps_common::{arm_watchdog, dns::Expected};
use nix::sys::socket::AddressFamily;

/// The program's arguments.
#[derive(Parser)]
struct Arguments {
    /// The number of threads that resolve.
    threads: usize,

    /// The number of times that each thread resolves the names.
    iterations: usize,
}

pub fn main() {
    /// The names, with their addresses: the remote resolves the first, and the test's local
    /// nameserver resolves the second.
    const NAMES: [(&str, Ipv4Addr); 2] = [
        ("remote.test", Ipv4Addr::new(192, 0, 2, 1)),
        ("local.test", Ipv4Addr::new(198, 51, 100, 7)),
    ];

    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments {
        threads,
        iterations,
    } = Arguments::parse();

    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                for _ in 0..iterations {
                    for (name, ip) in NAMES {
                        Expected::Only(ip).check(name, AddressFamily::Inet);
                    }
                }
            });
        }
    });
}
