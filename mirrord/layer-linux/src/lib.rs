//! The seccomp layer: the mirrord layer that intercepts the syscalls of the user's program with
//! seccomp, so that it works even with static binaries, like Go programs built without cgo.
//!
//! mirrord has two layers on Linux:
//!
//! - The `LD_PRELOAD` layer hooks libc's functions and, in a dynamically linked Go program, Go's
//!   own syscall functions. A static binary never reads `LD_PRELOAD`, so it never loads this
//!   layer.
//! - The seccomp layer runs the program under a seccomp filter, whose [user notifications] send
//!   the syscalls that mirrord handles to another process. That process completes them on the
//!   program's behalf, or tells the kernel to execute them.
//!
//! [user notifications]: https://man7.org/linux/man-pages/man2/seccomp_unotify.2.html
#![cfg(target_os = "linux")]

mod supervisor;
mod sys;
