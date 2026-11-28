//! The remote files programs of the seccomp layer's tests, which `tests/remote_files.rs` and
//! `tests/skip.rs` run, one module for each program in `src/bin`.
//!
//! The seccomp layer gives the program a dummy descriptor, a memfd, for each remote file that it
//! opens, and the supervisor emulates the syscalls on the dummy with requests to the remote. The
//! check programs use remote files in all the ways that a program can, and check what they
//! observe. Most of them use remote files that the test serves itself, and the rest use the remote
//! filesystem of the fake intproxy, because their results depend on their own earlier changes, see
//! [`checks`]. The other programs are helpers that make a few calls for a test and
//! print what the calls return, see [`helpers`] and [`skip`].
//!
//! Bazel builds the programs only for Linux, but Cargo builds every member of the workspace on
//! every platform, so on the others the library is empty, and each program is an empty program.
#![cfg(target_os = "linux")]
// The checks compare ranges of their buffers, where a range out of bounds is a bug of the program,
// which the panic shows.
#![allow(clippy::indexing_slicing)]
#![allow(
    clippy::disallowed_methods,
    reason = "Linux-only, the Windows lookup in `mirrord_command::resolve_command` never applies"
)]

pub mod checks;
pub mod helpers;
pub mod skip;
