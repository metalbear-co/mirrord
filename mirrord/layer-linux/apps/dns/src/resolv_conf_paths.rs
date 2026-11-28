//! Opens `/etc/resolv.conf` through other paths than its own, and prints the first nameserver in
//! each as `NAMESERVER <route> <ip>`, for the test to check. The routes are `dirfd`, relative to
//! a descriptor of `/etc`, `target`, the path that the file's symlinks lead to, `proc`, through
//! `/proc/self/root`, and `cwd`, relative to the working directory `/etc`. It wraps each
//! descriptor with `fdopen` (see [`Stream`]).

use std::{
    env,
    fs::{self, File},
    io,
    os::fd::OwnedFd,
    path::PathBuf,
};

use anyhow::Context;
use layer_linux_apps_common::arm_watchdog;
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};

use crate::stdio::Stream;

pub fn main() -> anyhow::Result<()> {
    arm_watchdog(crate::WATCHDOG_SECONDS);

    let etc = File::open("/etc").context("open(/etc)")?;
    print_nameserver(
        "dirfd",
        openat(
            &etc,
            "resolv.conf",
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from),
    )?;

    // The program follows the symlinks with `readlink` rather than `canonicalize`, which musl may
    // implement with an open of the file itself.
    let mut target = PathBuf::from("/etc/resolv.conf");
    for _ in 0..16 {
        let Ok(link) = fs::read_link(&target) else {
            break;
        };
        // `join` keeps an absolute link as it is, and makes a relative one relative to the
        // directory of the symlink.
        target = target
            .parent()
            .expect("a symlink isn't the root directory")
            .join(link);
    }
    print_nameserver("target", File::open(&target).map(OwnedFd::from))?;

    print_nameserver(
        "proc",
        File::open("/proc/self/root/etc/resolv.conf").map(OwnedFd::from),
    )?;

    env::set_current_dir("/etc").context("chdir(/etc)")?;

    print_nameserver("cwd", File::open("resolv.conf").map(OwnedFd::from))
}

/// Prints the first nameserver in `file`, the `resolv.conf` that `route` opened, as
/// `NAMESERVER <route> <ip>`, with `none` for the address when it has none.
fn print_nameserver(route: &str, file: io::Result<OwnedFd>) -> anyhow::Result<()> {
    let stream = file
        .and_then(|file| Stream::from_fd(file).map_err(io::Error::from))
        .with_context(|| format!("open resolv.conf through {route}"))?;

    let nameserver = stream.map_while(Result::ok).find_map(|line| {
        let address = line.strip_prefix("nameserver")?.split_whitespace().next()?;
        Some(address.to_owned())
    });
    println!(
        "NAMESERVER {route} {}",
        nameserver.as_deref().unwrap_or("none")
    );

    Ok(())
}
