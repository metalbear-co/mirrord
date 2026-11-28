//! The test programs of the outgoing traffic through the remote, which `tests/outgoing_traffic.rs`
//! runs under both layers, one module for each program in `src/bin`. The tests play the remote
//! peers at `192.0.2.1`, see [`layer_linux_apps_common::outgoing`].
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on other platforms the library is empty, and each program does nothing.
#![cfg(target_os = "linux")]

use layer_linux_apps_common::arm_watchdog;

pub mod connect;
pub mod http;
pub mod ipv6_socket;
pub mod udp_connected;
pub mod udp_unconnected;
pub mod unix_stream;

/// Runs the `main` of a program, and panics with its error. A watchdog fails the program after
/// 25 s, so that a program that waits for a remote that never answers fails before its test times
/// out.
pub fn run(main: impl FnOnce() -> anyhow::Result<()>) {
    const WATCHDOG_SECONDS: libc::c_uint = 25;

    arm_watchdog(WATCHDOG_SECONDS);
    if let Err(error) = main() {
        panic!("{error:?}");
    }
}
