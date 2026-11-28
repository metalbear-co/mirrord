//! Waits for the signal whose number is its argument, and prints the fields of the signal's
//! `siginfo_t`, which show who sent the signal and how.
//!
//! It blocks the signal, prints `READY`, waits for the signal with `sigwaitinfo`, and prints
//! `SIGINFO signal=<n> code=<n> pid=<n> value=<n>`, with the value as an `int`. The signal may be a
//! real-time signal.

use std::{
    mem::{self, MaybeUninit},
    ptr,
};

use clap::Parser;
use libc::c_int;
use nix::errno::Errno;

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// The number of the signal that the program waits for, which nix's `Signal` can't hold when
    /// it's a real-time signal.
    signal: c_int,
}

pub fn main() {
    let Args { signal } = Args::parse();

    // SAFETY: an all-zero `sigset_t` is a valid value, which `sigemptyset` then empties.
    let mut set: libc::sigset_t = unsafe { mem::zeroed() };
    // SAFETY: the calls only change the set and the signal mask.
    unsafe {
        libc::sigemptyset(&mut set);
        Errno::result(libc::sigaddset(&mut set, signal))
            .and_then(|_| Errno::result(libc::sigprocmask(libc::SIG_BLOCK, &set, ptr::null_mut())))
    }
    .expect("the signal can be blocked");

    println!("READY");

    let info = loop {
        let mut info = MaybeUninit::<libc::siginfo_t>::uninit();
        // SAFETY: `sigwaitinfo` only reads the set, and fills `info` when it succeeds.
        match Errno::result(unsafe { libc::sigwaitinfo(&set, info.as_mut_ptr()) }) {
            // SAFETY: `sigwaitinfo` succeeded.
            Ok(_) => break unsafe { info.assume_init() },

            // `sigwaitinfo` fails with `EINTR` after the program has been stopped and continued,
            // see signal(7).
            Err(Errno::EINTR) => {}

            Err(error) => panic!("sigwaitinfo failed: {error}"),
        }
    };

    // SAFETY: the fields are integers in the union of the `siginfo_t`, which `sigwaitinfo` filled.
    // They hold the sender and the value of a signal from `sigqueue`. The value's `int` is the low
    // half of its pointer on the little-endian machines that the tests run on.
    let (pid, value) = unsafe { (info.si_pid(), info.si_value().sival_ptr.addr() as c_int) };
    println!(
        "SIGINFO signal={} code={} pid={pid} value={value}",
        info.si_signo, info.si_code
    );
}
