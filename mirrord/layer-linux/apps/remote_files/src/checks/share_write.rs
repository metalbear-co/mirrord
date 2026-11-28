//! Checks that the writes of a forked child to a remote descriptor that it shares with its parent
//! continue at the shared offset: the parent writes `AA`, the child `BB`, and the parent `CC`.
//!
//! The program takes the path of a remote file. The test checks that the three writes reach the
//! remote at the file's offset, in this order.

use core::assert_matches;
use std::{fs::File, io::Write, path::PathBuf};

use clap::Parser;
use layer_linux_apps_common::process::Child;
use nix::{fcntl::OFlag, sys::wait::WaitStatus};

use super::open_remote;

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The remote file.
    file: PathBuf,
}

pub fn main() {
    let mut file = File::from(open_remote(&Args::parse().file, OFlag::O_WRONLY));
    file.write_all(b"AA").expect("a write before the fork");
    // SAFETY: the check doesn't spawn threads.
    let child = unsafe {
        Child::fork(|| {
            (&file).write_all(b"BB").expect("the child's write");
            0
        })
    };
    assert_matches!(
        child.expect("fork").wait(),
        Ok(WaitStatus::Exited(_, 0)),
        "the child that writes should exit with 0"
    );
    file.write_all(b"CC")
        .expect("a write after the child's write");
}
