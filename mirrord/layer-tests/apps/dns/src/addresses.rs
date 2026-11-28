//! Checks the addresses that `getaddrinfo(3)` gives for a name in a family, which must be the IPs
//! of the arguments, in any order: `addresses inet | inet6 <name> <ip>...`.

use std::net::IpAddr;

use clap::{Parser, ValueEnum};
use itertools::Itertools;
use layer_linux_apps_common::{arm_watchdog, dns::AddrInfo};
use nix::sys::socket::AddressFamily;

#[derive(Parser)]
struct Arguments {
    family: Family,

    name: String,

    /// The addresses that `getaddrinfo` should give.
    #[arg(required = true)]
    expected: Vec<IpAddr>,
}

/// The address family that the program resolves the name in.
#[derive(Clone, Copy, ValueEnum)]
enum Family {
    Inet,
    Inet6,
}

pub fn main() {
    arm_watchdog(crate::WATCHDOG_SECONDS);
    let Arguments {
        family,
        name,
        mut expected,
    } = Arguments::parse();
    let family = match family {
        Family::Inet => AddressFamily::Inet,
        Family::Inet6 => AddressFamily::Inet6,
    };
    expected.sort_unstable();

    let addresses = AddrInfo::lookup(&name, family)
        .unwrap_or_else(|error| panic!("getaddrinfo({name}, {family:?}): {error}"));
    let addresses = addresses.addresses().sorted_unstable().collect_vec();
    assert_eq!(addresses, expected, "getaddrinfo({name}, {family:?})");
}
