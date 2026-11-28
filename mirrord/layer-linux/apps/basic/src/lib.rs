//! The basic test programs of the seccomp layer's tests, one module for each program in `src/bin`.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]

pub mod cat;
pub mod exit_code;
pub mod hostname;
