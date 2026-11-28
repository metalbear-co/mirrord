//! The test programs of the seccomp layer's incoming traffic in `tests/incoming.rs`, one module
//! for each program in `src/bin`: the accepts that the supervisor emulates, the teardown of the
//! subscriptions, and the delivery of the connections. The tests play the agent, and send the
//! programs' listeners remote connections, see [`layer_linux_apps_common::incoming`]. The
//! supervisor executes the accepts on a subscribed listener itself.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

pub mod accept_threads;
pub mod accept_timeout;
pub mod accept_without_descriptors;
pub mod close_listener;
pub mod interrupted_accept;
pub mod invalid_address_length;
pub mod late_listen;
pub mod listeners_again_and_again;
pub mod non_blocking_accept;
pub mod non_dumpable_accept;
pub mod non_dumpable_accept_unsubscribed;
pub mod restarted_connect_to_own_listener;
pub mod reuseport_listeners;
pub mod reuseport_undelivered_connections;
pub mod stopped_accept;
pub mod udp_listen;
pub mod undelivered_to_skipped_process;
pub mod undelivered_wakes_one_accept;

mod supervisor;

use std::{net::Ipv4Addr, os::fd::OwnedFd};

use anyhow::Context;
use layer_linux_apps_common::{
    incoming::{BACKLOG, bind_and_listen},
    net::tcp_socket,
};
use nix::sys::socket::{AddressFamily, setsockopt, sockopt::ReusePort};

/// How long a program may run before its watchdog fails it.
const WATCHDOG_SECONDS: u32 = 25;

/// A TCP listener on 0.0.0.0:`port` with `SO_REUSEPORT`, for the programs whose listeners share
/// their address.
fn reuseport_listener(port: u16) -> anyhow::Result<OwnedFd> {
    let listener = tcp_socket(AddressFamily::Inet)?;
    setsockopt(&listener, ReusePort, &true).context("setsockopt(SO_REUSEPORT)")?;
    bind_and_listen(&listener, (Ipv4Addr::UNSPECIFIED, port).into(), BACKLOG)
        .with_context(|| format!("bind/listen 0.0.0.0:{port} with SO_REUSEPORT"))?;

    Ok(listener)
}
