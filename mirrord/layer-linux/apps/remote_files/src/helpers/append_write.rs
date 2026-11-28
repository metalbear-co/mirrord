//! Writes `<len>` bytes to `<path>`, opened with `O_APPEND`, in one write, and prints
//! `WROTE <count>`, or `WRITE ERR <errno name>`.

use std::process::ExitCode;

use clap::Parser;
use nix::{
    fcntl::{OFlag, open},
    sys::stat::Mode,
    unistd::write,
};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program appends to.
    path: String,

    /// The number of bytes that the program appends.
    len: usize,
}

pub fn main() -> ExitCode {
    let Args { path, len } = Args::parse();
    let written = open(
        path.as_str(),
        OFlag::O_WRONLY | OFlag::O_APPEND | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .and_then(|file| write(&file, &vec![b'a'; len]));
    match written {
        Ok(count) => {
            println!("WROTE {count}");
            ExitCode::SUCCESS
        }
        Err(errno) => {
            println!("WRITE ERR {errno:?}");
            ExitCode::FAILURE
        }
    }
}
