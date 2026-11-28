//! Makes `renameat` of `a.txt` to `b.txt`, `mkdirat` of `newdir`, `unlinkat` of `c.txt`, and
//! `openat(O_CREAT)` of `new.txt`, relative to a descriptor of `<dir>`, and prints a line for each,
//! `RENAME`, `MKDIR`, `UNLINK` and `CREATE`.

use std::{path::PathBuf, process::ExitCode};

use clap::Parser;
use nix::{
    fcntl::{OFlag, open, openat, renameat},
    sys::stat::{Mode, mkdirat},
    unistd::{UnlinkatFlags, unlinkat},
};

use super::print_outcome;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The directory in which the program changes the entries.
    dir: PathBuf,
}

pub fn main() -> ExitCode {
    let Args { dir } = Args::parse();
    let dir = match open(
        &dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(dir) => dir,
        Err(errno) => {
            println!("OPEN ERR {errno:?}");
            return ExitCode::FAILURE;
        }
    };

    print_outcome("RENAME", renameat(&dir, "a.txt", &dir, "b.txt"));
    print_outcome(
        "MKDIR",
        mkdirat(&dir, "newdir", Mode::from_bits_truncate(0o755)),
    );
    print_outcome(
        "UNLINK",
        unlinkat(&dir, "c.txt", UnlinkatFlags::NoRemoveDir),
    );
    print_outcome(
        "CREATE",
        openat(
            &dir,
            "new.txt",
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o644),
        ),
    );

    ExitCode::SUCCESS
}
