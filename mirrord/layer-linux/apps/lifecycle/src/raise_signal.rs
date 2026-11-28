//! Raises the signal whose number is its argument, with the signal's default action, so that the
//! signal kills the program, and the wrapper must die by the same signal.

use clap::Parser;
use nix::sys::signal::{self, SigHandler, SigSet, SigmaskHow, Signal, raise, sigprocmask};

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// The number of the signal that the program raises.
    signal: libc::c_int,
}

pub fn main() {
    let signal = Signal::try_from(Args::parse().signal)
        .expect("the argument should be the number of a signal");

    let _ = sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&SigSet::from(signal)), None);
    // This fails for SIGKILL, whose action is always the default one.
    // SAFETY: the default action isn't a handler.
    let _ = unsafe { signal::signal(signal, SigHandler::SigDfl) };
    let _ = raise(signal);

    panic!("still alive after raising {signal}");
}
