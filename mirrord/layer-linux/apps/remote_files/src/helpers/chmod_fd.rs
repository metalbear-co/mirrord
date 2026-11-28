//! Prints `CHMOD OK` when `fchmodat2(<fd>, "", <mode>, AT_EMPTY_PATH)` succeeds.

use std::{os::fd::RawFd, process::ExitCode};

use clap::Parser;
use nix::errno::Errno;

use super::print_outcome;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The descriptor whose mode the program changes.
    fd: RawFd,

    /// The mode, in octal.
    #[arg(value_parser = |mode: &str| u32::from_str_radix(mode, 8))]
    mode: u32,
}

pub fn main() -> ExitCode {
    // libc doesn't define it on every architecture, and it's the same on all of them.
    const SYS_FCHMODAT2: libc::c_long = 452;

    let Args { fd, mode } = Args::parse();
    // SAFETY: the path is a string, and the syscall reads nothing else from the program's memory.
    let changed = Errno::result(unsafe {
        libc::syscall(SYS_FCHMODAT2, fd, c"".as_ptr(), mode, libc::AT_EMPTY_PATH)
    });
    if print_outcome("CHMOD", changed) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
