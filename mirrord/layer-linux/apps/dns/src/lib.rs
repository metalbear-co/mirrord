//! The DNS test programs of the seccomp layer's tests (`tests/dns.rs`), one module for each
//! program in `src/bin`. The programs that resolve names in the same way under both layers are in
//! `mirrord/layer-tests/apps/dns`.
//!
//! The tests run the programs in several builds, because each one resolves names in its own way:
//! glibc with a UDP socket that it connects to the nameserver, musl with `sendto` on an
//! unconnected socket, and Go with a resolver of its own, without libc. The remote of the tests
//! resolves `remote.test` to 192.0.2.1, and the test's local nameserver resolves `local.test` to
//! 198.51.100.7.
//!
//! Each program checks what it observes with assertions, so it exits with 0 only if all of them
//! passed, see [`layer_linux_apps_common`]. A watchdog fails a program after 25 seconds.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]
// A panic of a test program fails its test, like a panic of a test does.
#![allow(clippy::indexing_slicing)]

pub mod query;
pub mod resolv_conf;
pub mod resolv_conf_paths;
pub mod resolve_while_listening;
pub mod stress;
pub mod varlink;

mod stdio;

/// How long a program may run before its watchdog fails it, see
/// [`layer_linux_apps_common::arm_watchdog`].
const WATCHDOG_SECONDS: libc::c_uint = 25;
