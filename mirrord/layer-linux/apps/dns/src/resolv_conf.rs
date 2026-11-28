//! Prints each line of `/etc/resolv.conf` as `LINE <line>`, and what `lstat` and `readlink` of it
//! give as `LSTAT symlink | file` and `READLINK <target>`, for the test to check. It reads the file
//! with `fopen` (see [`Stream`]), and also checks that an `O_PATH` open of the file succeeds.

use std::{ffi::CStr, fs};

use anyhow::Context;
use layer_linux_apps_common::arm_watchdog;
use nix::{
    fcntl::{OFlag, open},
    sys::stat::{Mode, SFlag, lstat},
};

use crate::stdio::Stream;

pub fn main() -> anyhow::Result<()> {
    const PATH: &CStr = c"/etc/resolv.conf";

    arm_watchdog(crate::WATCHDOG_SECONDS);

    for line in Stream::open(PATH).with_context(|| format!("fopen({PATH:?})"))? {
        let line = line.with_context(|| format!("fgets({PATH:?})"))?;
        println!("LINE {line}");
    }

    // The program calls `lstat` itself, because std's `symlink_metadata` makes a `statx`, and the
    // test checks how the layer answers the `lstat` of the file.
    let stat = lstat(PATH).with_context(|| format!("lstat({PATH:?})"))?;
    let is_symlink = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFLNK;
    println!("LSTAT {}", if is_symlink { "symlink" } else { "file" });

    if is_symlink {
        let path = PATH.to_str().expect("the path is UTF-8");
        let target = fs::read_link(path).with_context(|| format!("readlink({path})"))?;
        println!("READLINK {}", target.display());
    }

    // The seccomp layer can't give the program an `O_PATH` descriptor of its mocked file, so the
    // open gets the real file, which such a descriptor can't read anyway.
    open(PATH, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .with_context(|| format!("open({PATH:?}, O_PATH)"))?;

    Ok(())
}
