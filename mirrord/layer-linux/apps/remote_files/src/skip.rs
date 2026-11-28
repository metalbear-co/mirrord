//! The helper programs of `tests/skip.rs`, which check how the supervisor decides which processes
//! to skip. The configuration of the test skips the programs whose `argv[0]` is [`SKIPPED_NAME`],
//! so these see the local file where the other processes see the remote one. Each program prints
//! the first line of the file at the same path from several processes, which shows which file each
//! process saw.

pub mod exec_from_thread;
pub mod failed_exec;
pub mod fork_then_exec;
pub mod retitle;

use std::{
    env,
    ffi::{OsStr, c_char},
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

/// The `argv[0]` of the processes that the configuration of `tests/skip.rs` skips.
const SKIPPED_NAME: &str = "skipme";

/// Whether this process was executed with the `argv[0]` [`SKIPPED_NAME`].
fn invoked_as_skipped() -> bool {
    env::args_os()
        .next()
        .is_some_and(|argv0| Path::new(&argv0).file_name() == Some(OsStr::new(SKIPPED_NAME)))
}

/// Prints `<prefix> <first line of path>`, or `<prefix> ERR <error>`.
fn print_first_line(prefix: &str, path: &str) {
    let first_line = File::open(path).and_then(|file| {
        BufReader::new(file)
            .lines()
            .next()
            .unwrap_or(Ok(String::new()))
    });
    match first_line {
        Ok(line) => println!("{prefix} {line}"),
        Err(error) => println!("{prefix} ERR {error}"),
    }
}

/// Changes the first character of this process's `argv[0]` in place, which renames the process in
/// `/proc/<pid>/cmdline`, like a program that sets its title.
fn rename_argv0() {
    unsafe extern "C" {
        /// The pointer to the string of `argv[0]` that glibc and musl keep.
        static program_invocation_name: *mut c_char;
    }

    // SAFETY: `argv[0]` is the program's path, a string of at least one character, which the
    // program doesn't read again.
    unsafe { *program_invocation_name = b'X' as c_char };
}
