#![cfg(target_os = "linux")]
#![allow(clippy::indexing_slicing)]
//! The parts of the program's DNS that only the seccomp layer has: the supervisor's DNS server, the
//! mocked `/etc/resolv.conf` and the varlink endpoint in place of systemd-resolved's socket. The
//! behavior that both layers share, like the remote resolution and the DNS filters, is in
//! layer-tests' `tests/dns.rs`.

// The module is in `tests/dns/`, because Cargo builds each file right under `tests/` as a test.
#[path = "dns/nameserver.rs"]
mod nameserver;

use std::net::Ipv4Addr;

/// The name that the remote resolves to [`REMOTE_IP`].
const REMOTE_HOSTNAME: &str = "remote.test";

/// The address of [`REMOTE_HOSTNAME`], from TEST-NET-1.
const REMOTE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
