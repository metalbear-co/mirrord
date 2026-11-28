//! Checks that the threads of a process, and the processes that it forks, share the decision for
//! its program, even after the program has changed its `argv[0]`.
//!
//! The program executes itself again as [`SKIPPED_NAME`], which prints
//! `MAIN <first line of path>`, changes its `argv[0]` to another name, and then prints
//! `WORKER <first line of path>` from another thread, and `CHILD <first line of path>` from a
//! process that it forks.

use std::{process::ExitCode, thread};

use clap::Parser;
use layer_linux_apps_common::process::{Child, exec_self};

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

    let worker = thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || print_first_line("WORKER", path))
            .map(drop)
    });
    if worker.is_err() {
        println!("THREAD ERR");
        return ExitCode::FAILURE;
    }

    // SAFETY: the scope has joined the worker, so the program has a single thread again.
    let child = unsafe {
        Child::fork(|| {
            print_first_line("CHILD", path);
            0
        })
    };
    match child {
        Ok(child) => {
            let _ = child.wait();
            ExitCode::SUCCESS
        }
        Err(_) => {
            println!("FORK ERR");
            ExitCode::FAILURE
        }
    }
}
