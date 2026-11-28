//! The helpers that the test programs of the seccomp layer share, a module of helpers for each
//! topic.
//!
//! A program checks what it observes with `assert!` and its variants, and returns an
//! `anyhow::Error` when it can't go on. The programs are built with `panic = "abort"`, so a failed
//! check in any thread, including a helper thread while the main thread is blocked in the call
//! under test, ends the program with its message on stderr. The tests in
//! `mirrord/layer-linux/tests` read the exit status, and the lines that a program prints for them.
#![cfg(target_os = "linux")]

pub mod process;
