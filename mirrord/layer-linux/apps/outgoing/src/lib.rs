//! The test programs of the seccomp layer's outgoing traffic, which `tests/outgoing.rs` runs, one
//! module for each program in `src/bin`. The tests play the remote peers at `192.0.2.1`, see
//! [`layer_linux_apps_common::outgoing`].
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

mod net;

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
