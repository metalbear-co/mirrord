//! The test programs of the seccomp layer's outgoing traffic, which `tests/outgoing.rs` runs, one
//! module for each program in `src/bin`. The tests play the remote peers at `192.0.2.1`, see
//! [`layer_linux_apps_common::outgoing`].
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

pub mod connect_deadline;
pub mod connect_to_a_full_backlog;
pub mod disconnect_in_a_skipped_process;
pub mod epoll_receive;
pub mod failed_send;
pub mod faked_address_lengths;
pub mod interrupted_outgoing_call;
pub mod interrupted_receive;
pub mod local_connect_during_a_remote_one;
pub mod many_connections;
pub mod mmsg_read_only_entry;
mod net;
pub mod non_blocking_receive;
pub mod receive_during_a_new_route;
pub mod receive_timeout;
pub mod recvmmsg_wait;
pub mod sendmmsg_local_and_remote;
pub mod tcp_connect_again;
pub mod tcp_disconnect;
pub mod udp_connect_takes_the_route_over;
pub mod udp_reconnect;
pub mod unix_connect_invalid_lengths;

use layer_linux_apps_common::arm_watchdog;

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
