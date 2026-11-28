//! Opens `<path>`, prints `READING <pid>`, and reads it, with a `SIGALRM` that arrives `<alarm ms>`
//! after the read has started, unless it's 0, see [`alarm`](crate::alarm). Prints
//! `READ OK <bytes> <ms>`, or `READ ERR <errno name> <ms> alarms=<n>`. Then, if `<then path>` is
//! given, reads it whole and prints `THEN OK <bytes>`, or `THEN ERR <errno name>`, because the
//! remote must still work after a request that hung. Succeeds when the first read succeeds.
//!
//! The tests stop the program with `SIGTSTP`, whose default action stops it.

use std::{
    fs::{self, File},
    io::Read,
    process::{self, ExitCode},
};

use clap::Parser;
use nix::{
    errno::Errno,
    sys::signal::{SigHandler, Signal, signal},
};

use crate::alarm::{Stopwatch, alarms};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program reads.
    path: String,

    /// The time after which the `SIGALRM` arrives, or 0 for none.
    alarm_ms: i64,

    /// A file that the program reads whole after the read of `path`, because the remote must
    /// still work after a request that hung.
    then: Option<String>,
}

pub fn main() -> ExitCode {
    let Args {
        path,
        alarm_ms,
        then,
    } = Args::parse();

    // The program may inherit `SIGTSTP` ignored, for example from the `$(...)` of a shell.
    // SAFETY: the default action runs no code of the program.
    let _ = unsafe { signal(Signal::SIGTSTP, SigHandler::SigDfl) };

    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) => {
            let errno = Errno::try_from(error).unwrap_or(Errno::UnknownErrno);
            println!("OPEN ERR {errno:?}");
            return ExitCode::FAILURE;
        }
    };
    println!("READING {}", process::id());

    let mut buffer = vec![0; 65536];
    let stopwatch = Stopwatch::start(alarm_ms);
    // The program makes one `read(2)`, which reports `EINTR` rather than retrying it.
    let read = file.read(&mut buffer);
    let elapsed_ms = stopwatch.elapsed_ms();
    let status = match read {
        Ok(len) => {
            println!("READ OK {len} {elapsed_ms}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let errno = Errno::try_from(error).unwrap_or(Errno::UnknownErrno);
            println!("READ ERR {errno:?} {elapsed_ms} alarms={}", alarms());
            ExitCode::FAILURE
        }
    };

    if let Some(then) = then {
        match fs::read(then) {
            Ok(content) => println!("THEN OK {}", content.len()),
            Err(error) => {
                let errno = Errno::try_from(error).unwrap_or(Errno::UnknownErrno);
                println!("THEN ERR {errno:?}");
            }
        }
    }

    status
}
