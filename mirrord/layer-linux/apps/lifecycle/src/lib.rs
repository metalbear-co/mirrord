//! The test programs of the seccomp layer's lifecycle tests, which check signals, daemons and job
//! control, one module for each program in `src/bin`.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]
// A panic of a test program fails its test, like a panic of a test does.
#![allow(clippy::indexing_slicing)]

pub mod daemon;
pub mod raise_signal;
pub mod signal_info;
pub mod terminal_job;
