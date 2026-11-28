//! The DNS test programs of the layers' tests (`tests/dns.rs`), one module for each program in
//! `src/bin`. The tests run each program in each of its builds, because each build resolves names
//! in its own way: glibc with a UDP socket that it connects to the nameserver, musl with `sendto`
//! on an unconnected socket, and Go with a resolver of its own, without libc. The `LD_PRELOAD`
//! layer answers glibc's `getaddrinfo` itself, and the seccomp layer answers the queries that each
//! resolver sends.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on other platforms the library is empty, and each program does nothing.
#![cfg(target_os = "linux")]

pub mod addresses;
pub mod connect;
pub mod resolve;

/// How long a program may run before its watchdog fails it, see
/// [`layer_linux_apps_common::arm_watchdog`].
const WATCHDOG_SECONDS: u32 = 25;
