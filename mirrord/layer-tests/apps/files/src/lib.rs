//! The test programs of the tests of remote files in `tests/files.rs`, one module for each program
//! in `src/bin`.
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on other platforms the library is empty, and each program does nothing.
#![cfg(target_os = "linux")]
// The programs compare ranges of their buffers. A range out of bounds is a bug of the program, and
// the panic shows it.
#![allow(clippy::indexing_slicing)]

pub mod list_dir;
pub mod read_file;
