//! Checks that a process keeps the decision for the program that its parent forked it with, even
//! when the parent executes a skipped program before the process makes its first trapped syscall.
//!
//! The program forks a child, and executes `sh`, which prints `PARENT <first line of path>`, and
//! then tells the child to print `CHILD <first line of path>` by closing its copy of a pipe whose
//! end the child waits for. So the child makes its first trapped syscall only once its parent has
//! executed `sh`, and `sh` has made a trapped syscall.

use std::{
    io,
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Command, ExitCode},
};

use clap::Parser;
use layer_linux_apps_common::process::Child;
use nix::unistd::{close, dup2_raw};

use super::print_first_line;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file that the program reads.
    path: String,
}

pub fn main() -> ExitCode {
    let Args { path } = Args::parse();
    let path = path.as_str();
    let (mut reader, writer) = match io::pipe() {
        Ok(pipe) => pipe,
        Err(error) => {
            println!("PIPE ERR {error}");
            return ExitCode::FAILURE;
        }
    };

    let writer_fd = writer.as_raw_fd();
    // SAFETY: the program doesn't spawn threads.
    let child = unsafe {
        Child::fork(move || {
            // The child sees the end of the pipe only once every write end is closed, its own copy
            // too.
            let _ = close(writer_fd);
            let _ = io::copy(&mut reader, &mut io::sink());
            print_first_line("CHILD", path);
            0
        })
    };
    if child.is_err() {
        println!("FORK ERR");
        return ExitCode::FAILURE;
    }

    // `sh` gets the write end as descriptor 3, which `dup2` makes without `O_CLOEXEC`, and closes
    // it once it has printed its line.
    // SAFETY: nothing else in the program uses descriptor 3.
    let _sh_writer = unsafe { dup2_raw(&writer, 3) };
    let error = Command::new("sh")
        .args([
            "-c",
            "read -r line < \"$1\" && echo \"PARENT $line\" && exec 3>&- && sleep 1",
            "sh",
            path,
        ])
        .exec();
    println!("EXEC ERR {error}");

    ExitCode::FAILURE
}
