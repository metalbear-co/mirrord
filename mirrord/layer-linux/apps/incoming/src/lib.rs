//! The test programs of the seccomp layer's incoming traffic in `tests/incoming.rs`, one module
//! for each program in `src/bin`: the accepts that the supervisor emulates. The tests play the
//! agent, and send the programs' listeners remote connections, see
//! [`layer_linux_apps_common::incoming`]. The supervisor executes the accepts on a subscribed
//! listener itself.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

pub mod accept_threads;
pub mod accept_timeout;
pub mod interrupted_accept;
pub mod non_blocking_accept;
pub mod stopped_accept;

mod supervisor;

/// How long a program may run before its watchdog fails it.
const WATCHDOG_SECONDS: u32 = 25;
