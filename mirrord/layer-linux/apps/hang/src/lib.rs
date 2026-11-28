//! The hang programs of the seccomp layer's tests, which `tests/remote_files.rs` runs, one module
//! for each program in `src/bin`. Each program makes a blocking operation on a remote file whose
//! requests the test, which plays the agent through `TestIntProxy`, never answers or answers late.
//! The tests check when each operation ends, how it fails, and when the signals that arrive
//! meanwhile reach the program.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

mod alarm;

pub mod open;
pub mod read;
pub mod splice;
pub mod stat;
