//! The `SIGALRM` that arrives during a blocking operation, and the clock that times the operation.
//!
//! The handler of the alarm has no `SA_RESTART`, so a syscall that it interrupts would fail with
//! `EINTR`. It prints `ALARM <ms>`, the time since the operation started, so that the tests see
//! when the signal reached the program.

use std::{
    io::Write,
    sync::atomic::{AtomicI64, AtomicU32, Ordering},
};

use nix::{
    errno::Errno,
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction},
        time::TimeValLike,
    },
    time::{ClockId, clock_gettime},
};

/// The number of times that the handler has run.
static ALARMS: AtomicU32 = AtomicU32::new(0);

/// When the operation started, in milliseconds of [`now_ms`], for the handler.
static STARTED_MS: AtomicI64 = AtomicI64::new(0);

/// The time of the monotonic clock, in milliseconds, which the handler can read too.
fn now_ms() -> i64 {
    clock_gettime(ClockId::CLOCK_MONOTONIC).map_or(0, |now| now.num_milliseconds())
}

extern "C" fn on_alarm(_: libc::c_int) {
    ALARMS.fetch_add(1, Ordering::Relaxed);

    // A signal handler may only make async-signal-safe calls, which `println!` isn't, so the
    // handler formats the line on its stack, and writes it with a raw `write`.
    let mut line = [0; 32];
    let mut unwritten = line.as_mut_slice();
    let _ = writeln!(
        unwritten,
        "ALARM {}",
        now_ms() - STARTED_MS.load(Ordering::Relaxed)
    );
    let len = 32 - unwritten.len();
    // SAFETY: `line` holds `len` bytes.
    unsafe { libc::write(libc::STDOUT_FILENO, line.as_ptr().cast(), len) };
}

/// The number of times that the handler of the alarm has run.
pub fn alarms() -> u32 {
    ALARMS.load(Ordering::Relaxed)
}

/// The time that an operation takes.
pub struct Stopwatch {
    started_ms: i64,
}

impl Stopwatch {
    /// Starts timing an operation, and arms a `SIGALRM` that arrives `alarm_ms` milliseconds
    /// later, unless `alarm_ms` is 0.
    pub fn start(alarm_ms: i64) -> Self {
        let started_ms = now_ms();
        STARTED_MS.store(started_ms, Ordering::Relaxed);
        if alarm_ms > 0 {
            let action = SigAction::new(
                SigHandler::Handler(on_alarm),
                SaFlags::empty(),
                SigSet::empty(),
            );
            // SAFETY: the handler only makes async-signal-safe calls.
            let _ = unsafe { sigaction(Signal::SIGALRM, &action) };
            let timer = libc::itimerval {
                it_interval: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                it_value: libc::timeval {
                    tv_sec: alarm_ms / 1000,
                    tv_usec: (alarm_ms % 1000) * 1000,
                },
            };
            // SAFETY: the kernel only reads `timer`.
            let _ = Errno::result(unsafe {
                libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut())
            });
        }

        Self { started_ms }
    }

    pub fn elapsed_ms(&self) -> i64 {
        now_ms() - self.started_ms
    }
}
