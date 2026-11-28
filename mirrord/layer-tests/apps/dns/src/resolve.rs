//! Checks the addresses that `getaddrinfo(3)` gives for names. Each argument is a check
//! `<name>=<ip>`, `<name>=any` or `<name>=none`: `getaddrinfo` of `<name>`, with both `AF_UNSPEC`
//! and `AF_INET`, must give exactly the IPv4 address `<ip>` and no IPv6 address, any address with
//! `any`, or fail with `none`.

use std::{net::AddrParseError, str::FromStr};

use clap::Parser;
use layer_linux_apps_common::{arm_watchdog, dns::Expected};

#[derive(Parser)]
struct Arguments {
    /// The checks, in the order that the program makes them.
    #[arg(required = true)]
    checks: Vec<Check>,
}

/// A check of the addresses of a name, `<name>=<expected>` on the command line.
#[derive(Clone)]
struct Check {
    name: String,
    expected: Expected,
}

impl FromStr for Check {
    type Err = CheckError;

    fn from_str(arg: &str) -> Result<Self, CheckError> {
        let (name, expected) = arg.split_once('=').ok_or(CheckError::Format)?;

        Ok(Self {
            name: name.to_owned(),
            expected: expected.parse().map_err(CheckError::Expected)?,
        })
    }
}

/// The reason that an argument isn't a check `<name>=<expected>`.
#[derive(Debug, thiserror::Error)]
enum CheckError {
    #[error("a check is `<name>=<expected>`")]
    Format,

    #[error("the expected address isn't an IPv4 address, `any` or `none`")]
    Expected(#[source] AddrParseError),
}

pub fn main() {
    arm_watchdog(crate::WATCHDOG_SECONDS);
    for Check { name, expected } in Arguments::parse().checks {
        expected.check_both(&name);
    }
}
