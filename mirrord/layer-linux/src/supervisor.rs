//! The supervisor role: forks the program under the seccomp filter, and handles its notifications.

mod filter;
mod launch;
mod notify;
