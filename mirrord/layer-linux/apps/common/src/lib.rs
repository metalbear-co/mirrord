//! The helpers that the test programs of the layers share: the watchdog that fails a program that
//! hangs, and a module of helpers for each topic.
//!
//! A program checks what it observes with `assert!` and its variants, and returns an
//! `anyhow::Error` when it can't go on. The programs are built with `panic = "abort"`, so a failed
//! check in any thread, including a helper thread while the main thread is blocked in the call
//! under test, ends the program with its message on stderr. The tests in
//! `mirrord/layer-linux/tests` and `mirrord/layer-tests/tests` read the exit status, and the lines
//! that a program prints for them.
#![cfg(target_os = "linux")]

pub mod dns;
pub mod incoming;
pub mod net;
pub mod outgoing;
pub mod process;
pub mod signals;
pub mod task;

use nix::{
    sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction},
    unistd::alarm,
};

/// Fails the program once `seconds` have passed, so that a program that hangs fails its test right
/// away, rather than when the test times out.
pub fn arm_watchdog(seconds: libc::c_uint) {
    // A panic isn't async-signal-safe, because it allocates and takes locks, so the handler writes
    // its message and ends the program with raw calls.
    extern "C" fn on_alarm(_: libc::c_int) {
        const MESSAGE: &[u8] = b"watchdog timeout, the test program hung\n";

        // SAFETY: `write` reads `MESSAGE`, which is static, and `_exit` takes no pointers.
        unsafe {
            libc::write(libc::STDERR_FILENO, MESSAGE.as_ptr().cast(), MESSAGE.len());
            libc::_exit(1)
        }
    }

    let action = SigAction::new(
        SigHandler::Handler(on_alarm),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: the handler only makes async-signal-safe calls.
    unsafe { sigaction(Signal::SIGALRM, &action) }.expect("SIGALRM can have a handler");
    alarm::set(seconds);
}
