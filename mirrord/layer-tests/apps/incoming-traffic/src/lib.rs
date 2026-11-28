//! The test programs of the incoming traffic in `tests/incoming_traffic.rs`, one module for each
//! program in `src/bin`. The tests play the agent, and send the programs' listeners remote
//! connections, see [`layer_linux_apps_common::incoming`].
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on other platforms the library is empty, and each program does nothing.
#![cfg(target_os = "linux")]

pub mod accept_own_connection;
pub mod accept_remote_connection;
pub mod bind_to_own_listener_address;
pub mod connect_to_own_listener;

/// How long a program may run before its watchdog fails it.
const WATCHDOG_SECONDS: u32 = 25;
