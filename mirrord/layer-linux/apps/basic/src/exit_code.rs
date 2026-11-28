//! Exits with the code in its argument, which the wrapper must exit with too.

use std::process::ExitCode;

use clap::Parser;

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// The code that the program exits with.
    code: u8,
}

pub fn main() -> ExitCode {
    ExitCode::from(Args::parse().code)
}
