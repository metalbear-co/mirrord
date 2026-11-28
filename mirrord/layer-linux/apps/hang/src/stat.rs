//! Stats `<path>`, a remote file whose request hangs, and prints how long it takes to fail:
//! `STAT OK <ms>`, or `STAT ERR <errno name> <ms>`. Succeeds when the stat succeeds.

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use nix::sys::stat::stat;

use crate::alarm::Stopwatch;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program stats.
    path: PathBuf,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    let stopwatch = Stopwatch::start(0);
    // The program makes the `stat` syscall itself, whose request the test's remote never answers.
    let stat = stat(&path);
    let elapsed_ms = stopwatch.elapsed_ms();
    match stat {
        Ok(_) => {
            println!("STAT OK {elapsed_ms}");
            ExitCode::SUCCESS
        }
        Err(errno) => {
            println!("STAT ERR {errno:?} {elapsed_ms}");
            ExitCode::FAILURE
        }
    }
}
