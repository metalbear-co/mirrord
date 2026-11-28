//! Checks that a `splice` from a pipe into a remote file whose write fails leaves the data in the
//! pipe, as in the kernel, which takes the data out of a pipe only once the destination has taken
//! it.
//!
//! The program writes data into a pipe, and splices it into `<path>`, opened for writing. It prints
//! `SPLICE OK <bytes>`, or `SPLICE ERR <errno name>`, and then `PIPE <content>` with what the pipe
//! still holds.

use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

use clap::Parser;
use nix::fcntl::{SpliceFFlags, splice};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file that the program splices into.
    path: PathBuf,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    // The block closes the pipe's write end, so that the read below returns what the pipe holds,
    // and then the end of the pipe.
    let mut reader = {
        let setup = OpenOptions::new().write(true).open(path).and_then(|file| {
            let (reader, mut writer) = io::pipe()?;
            writer.write_all(b"data")?;
            Ok((file, reader, writer))
        });
        let (file, reader, _writer) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                println!("SETUP ERR {error}");
                return ExitCode::FAILURE;
            }
        };
        match splice(&reader, None, &file, None, 4, SpliceFFlags::empty()) {
            Ok(len) => println!("SPLICE OK {len}"),
            Err(errno) => println!("SPLICE ERR {errno:?}"),
        }
        reader
    };

    let mut left = Vec::new();
    let _ = reader.read_to_end(&mut left);
    println!("PIPE {}", String::from_utf8_lossy(&left));

    ExitCode::SUCCESS
}
