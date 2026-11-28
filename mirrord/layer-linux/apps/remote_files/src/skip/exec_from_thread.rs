//! Checks that a process that executes another program from a thread other than its main thread
//! gets the decision for the new program.
//!
//! As [`SKIPPED_NAME`], a worker thread executes the program again under its own name, while the
//! main thread makes trapped syscalls until the execution ends it. Under its own name, the program
//! prints `READ <first line of path>`, and executes itself as [`SKIPPED_NAME`] again, until
//! `<rounds>` runs out.

use std::{process::ExitCode, thread};

use clap::Parser;
use layer_linux_apps_common::process::exec_self;
use nix::unistd::{AccessFlags, access};

use super::{SKIPPED_NAME, invoked_as_skipped, print_first_line};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program reads.
    path: String,

    /// The number of times that the program executes itself as [`SKIPPED_NAME`].
    rounds: u32,
}

pub fn main() -> ExitCode {
    let Args { path, rounds } = Args::parse();
    let path = path.as_str();
    if invoked_as_skipped() {
        let rounds = rounds.to_string();
        thread::scope(|scope| {
            let worker = thread::Builder::new().spawn_scoped(scope, || {
                let error = exec_self("exec-from-thread", &[path, &rounds]);
                println!("EXEC ERR {error}");
            });
            let Ok(worker) = worker else {
                println!("THREAD ERR");
                return ExitCode::FAILURE;
            };
            // The worker finishes only when its execution fails.
            while !worker.is_finished() {
                let _ = access(path, AccessFlags::F_OK);
            }
            ExitCode::FAILURE
        })
    } else {
        print_first_line("READ", path);
        if rounds == 0 {
            return ExitCode::SUCCESS;
        }
        let error = exec_self(SKIPPED_NAME, &[path, &(rounds - 1).to_string()]);
        println!("EXEC ERR {error}");
        ExitCode::FAILURE
    }
}
