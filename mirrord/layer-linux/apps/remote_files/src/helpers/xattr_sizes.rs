//! Prints `XATTR <value> <names>`, the sizes that `getxattr(<path>, "user.rf")` and
//! `listxattr(<path>)` return without a buffer, or the errno name of each, for the test of mapped
//! local paths.

use std::path::PathBuf;

use clap::Parser;
use nix::errno::Errno;
use rustix::fs::{getxattr_query, listxattr_query};

/// The arguments of the program.
#[derive(Parser)]
struct Args {
    /// The file whose extended attributes the program queries.
    path: PathBuf,
}

pub fn main() {
    let Args { path } = Args::parse();
    let show = |result: rustix::io::Result<usize>| match result {
        Ok(size) => size.to_string(),
        Err(errno) => format!("{:?}", Errno::from_raw(errno.raw_os_error())),
    };

    let value = getxattr_query(&path, "user.rf");
    let names = listxattr_query(&path);
    println!("XATTR {} {}", show(value), show(names));
}
