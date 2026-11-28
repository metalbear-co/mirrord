//! Opens `<name>` relative to a descriptor of `<dir>` in a child that shares the descriptor table
//! (`CLONE_FILES`), which prints `OPENAT OK`, while the parent closes the descriptor 300 ms later.
//! Exits with the child's exit code.

use std::{os::fd::AsFd, process::ExitCode, thread, time::Duration};

use clap::Parser;
use nix::{
    fcntl::{OFlag, open, openat},
    sched::{CloneFlags, clone},
    sys::{
        stat::Mode,
        wait::{WaitStatus, waitpid},
    },
};

use super::print_outcome;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The directory that the parent opens and closes.
    dir: String,

    /// The path that the child opens relative to the directory.
    name: String,
}

pub fn main() -> ExitCode {
    let Args { dir, name } = Args::parse();
    let mut stack = vec![0; 64 * 1024];
    let child = {
        let directory = match open(
            dir.as_str(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(directory) => directory,
            Err(errno) => {
                println!("OPEN ERR {errno:?}");
                return ExitCode::FAILURE;
            }
        };
        let open_in_dir = Box::new(|| {
            let opened = openat(
                directory.as_fd(),
                name.as_str(),
                OFlag::O_RDONLY | OFlag::O_CLOEXEC,
                Mode::empty(),
            );
            isize::from(!print_outcome("OPENAT", opened))
        });
        // SAFETY: the child runs on a stack of its own, in a copy of the parent's memory, like a
        // forked child, and only opens and prints.
        let child = unsafe {
            clone(
                open_in_dir,
                &mut stack,
                CloneFlags::CLONE_FILES,
                Some(libc::SIGCHLD),
            )
        };
        let child = match child {
            Ok(child) => child,
            Err(errno) => {
                println!("CLONE ERR {errno:?}");
                return ExitCode::FAILURE;
            }
        };
        // The parent closes the directory once the child's `openat` waits for the remote.
        thread::sleep(Duration::from_millis(300));
        child
    };

    match waitpid(child, None) {
        Ok(WaitStatus::Exited(_, code)) => ExitCode::from(code as u8),
        _ => ExitCode::FAILURE,
    }
}
