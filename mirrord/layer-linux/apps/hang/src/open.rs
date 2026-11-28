//! Prints `OPENING <pid>`, and opens `<path>`, with a `SIGALRM` that arrives `<alarm ms>` after the
//! open has started, unless it's 0, see [`alarm`](crate::alarm). Prints
//! `OPEN OK <ms> alarms=<n>`, or `OPEN ERR <errno name> <ms> alarms=<n>`, and then reads the file
//! whole, and prints `READ OK <bytes>`, or `READ ERR <errno name>`. Succeeds when both succeed.

use std::{
    fs::File,
    io::Read,
    process::{self, ExitCode},
};

use clap::Parser;
use nix::{
    errno::Errno,
    fcntl::{OFlag, open},
    sys::stat::Mode,
};

use crate::alarm::{Stopwatch, alarms};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program opens.
    path: String,

    /// The time after which the `SIGALRM` arrives, or 0 for none.
    alarm_ms: i64,
}

pub fn main() -> ExitCode {
    let Args { path, alarm_ms } = Args::parse();
    println!("OPENING {}", process::id());

    let stopwatch = Stopwatch::start(alarm_ms);
    // The program opens the file with nix's `open`, because `File::open` would retry an `EINTR`
    // and hide it.
    let opened = open(
        path.as_str(),
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    let elapsed_ms = stopwatch.elapsed_ms();
    let file = match opened {
        Ok(file) => file,
        Err(errno) => {
            println!("OPEN ERR {errno:?} {elapsed_ms} alarms={}", alarms());
            return ExitCode::FAILURE;
        }
    };
    println!("OPEN OK {elapsed_ms} alarms={}", alarms());

    let mut content = Vec::new();
    match File::from(file).read_to_end(&mut content) {
        Ok(len) => {
            println!("READ OK {len}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let errno = Errno::try_from(error).unwrap_or(Errno::UnknownErrno);
            println!("READ ERR {errno:?}");
            ExitCode::FAILURE
        }
    }
}
