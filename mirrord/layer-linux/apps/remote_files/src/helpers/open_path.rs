//! Prints `OPEN OK` when `openat2(<path>, O_PATH)` succeeds, for the tests of the local paths that
//! the supervisor opens.

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, openat2};

use super::print_outcome;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program opens.
    path: PathBuf,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    let how = OpenHow::new().flags(OFlag::O_PATH | OFlag::O_CLOEXEC);
    if print_outcome("OPEN", openat2(AT_FDCWD, &path, how)) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
