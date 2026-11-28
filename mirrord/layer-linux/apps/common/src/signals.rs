//! The ways that the programs interrupt a blocked call, their `SIGUSR1` handlers, and the helper
//! threads, which leave the signals for the process to the main thread.

use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Context;
use clap::ValueEnum;
use nix::{
    errno::Errno,
    sys::signal::{
        SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, pthread_sigmask, sigaction,
    },
    unistd::{Pid, getpid},
};

/// How a program interrupts the blocked call.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InterruptMode {
    /// A `SIGUSR1` handler without `SA_RESTART`, so the call must fail with `EINTR`.
    Eintr,

    /// Like [`Self::Eintr`], and then the program makes the call again, which must return what
    /// arrived meanwhile, with nothing lost.
    EintrAgain,

    /// A `SIGUSR1` handler with `SA_RESTART`, so the call must restart.
    Restart,

    /// Like [`Self::Restart`], but the handler itself sends what the call waits for, so the
    /// restarted call must return it.
    RestartEarly,

    /// `SIGTERM`, with its default action, which must kill the program.
    Term,

    /// A `SIGUSR1` handler with `SA_RESTART`, and an `SO_RCVTIMEO` longer than the test, so the
    /// call must fail with `EINTR`, because the kernel doesn't restart the calls on a socket with
    /// a timeout.
    TimeoRestart,
}

/// How many times the `SIGUSR1` handler ran.
pub static HANDLED: AtomicUsize = AtomicUsize::new(0);

/// A `SIGUSR1` handler that only counts in [`HANDLED`] how many times it ran.
pub extern "C" fn count_signal(_: libc::c_int) {
    HANDLED.fetch_add(1, Ordering::SeqCst);
}

/// Installs `handler` for `SIGUSR1`, with `flags`.
pub fn handle_sigusr1(handler: extern "C" fn(libc::c_int), flags: SaFlags) -> anyhow::Result<()> {
    let action = SigAction::new(SigHandler::Handler(handler), flags, SigSet::empty());
    // SAFETY: the handlers only make async-signal-safe calls.
    unsafe { sigaction(Signal::SIGUSR1, &action) }
        .map(drop)
        .context("sigaction(SIGUSR1)")
}

/// Checks that the `SIGUSR1` handler ran exactly once.
pub fn expect_handled_once() {
    let handled = HANDLED.load(Ordering::SeqCst);
    assert_eq!(
        handled, 1,
        "the SIGUSR1 handler should run once, and ran {handled} times"
    );
}

/// Sends `signal` to the program's thread `tid`, with `tgkill`.
pub fn signal_thread(tid: Pid, signal: Signal) -> nix::Result<()> {
    // SAFETY: `tgkill` takes no pointers.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_tgkill,
            getpid().as_raw(),
            tid.as_raw(),
            signal as libc::c_int,
        )
    };

    Errno::result(sent).map(drop)
}

/// Calls `spawn`, which starts a thread, with every signal blocked, so that the thread inherits a
/// mask that blocks them, and the signals for the process go to the main thread.
pub fn with_signals_blocked<T>(spawn: impl FnOnce() -> T) -> T {
    let mut old = SigSet::empty();
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&SigSet::all()), Some(&mut old))
        .expect("blocking signals can't fail");
    let spawned = spawn();
    pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&old), None)
        .expect("restoring the signal mask can't fail");

    spawned
}
