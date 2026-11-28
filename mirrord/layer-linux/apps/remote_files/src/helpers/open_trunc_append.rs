//! Prints `OPEN OK` when `open(<path>, O_WRONLY | O_TRUNC | O_APPEND)` succeeds.

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use nix::{
    fcntl::{OFlag, open},
    sys::stat::Mode,
};

use super::print_outcome;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program opens.
    path: PathBuf,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    let opened = open(
        &path,
        OFlag::O_WRONLY | OFlag::O_TRUNC | OFlag::O_APPEND | OFlag::O_CLOEXEC,
        Mode::empty(),
    );
    if print_outcome("OPEN", opened) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
