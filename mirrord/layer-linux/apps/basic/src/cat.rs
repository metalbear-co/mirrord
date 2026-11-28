//! Prints the content of the file at the path in its argument. The supervisor traps the `open` of
//! the local file and tells the kernel to execute it, so the program shows that such a syscall
//! completes.

use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
};

use clap::Parser;

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// The file that the program prints.
    path: PathBuf,
}

pub fn main() {
    let Args { path } = Args::parse();
    let content = fs::read(path).expect("the file is readable");
    io::stdout()
        .write_all(&content)
        .expect("the content is written to stdout");
}
