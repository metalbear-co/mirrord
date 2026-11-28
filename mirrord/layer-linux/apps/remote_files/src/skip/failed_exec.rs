//! Checks that a process whose execution fails keeps the decision for its program, even when the
//! program changed its `argv[0]` since the decision.
//!
//! The program executes itself again as [`SKIPPED_NAME`], which prints
//! `MAIN <first line of path>`, changes its `argv[0]` to another name, fails to execute a missing
//! program, and prints `AFTER <first line of path>`.

use std::{
    io,
    os::unix::process::CommandExt,
    process::{Command, ExitCode},
};

use clap::Parser;
use layer_linux_apps_common::process::exec_self;

use super::{SKIPPED_NAME, invoked_as_skipped, print_first_line, rename_argv0};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program reads.
    path: String,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    let path = path.as_str();
    if !invoked_as_skipped() {
        let error = exec_self(SKIPPED_NAME, &[path]);
        println!("EXEC ERR {error}");
        return ExitCode::FAILURE;
    }

    print_first_line("MAIN", path);
    rename_argv0();
    let error = Command::new("/nonexistent/mirrord-skip-execfail")
        .arg0("missing")
        .exec();
    if error.kind() != io::ErrorKind::NotFound {
        println!("EXEC ERR {error}");
        return ExitCode::FAILURE;
    }
    print_first_line("AFTER", path);

    ExitCode::SUCCESS
}
