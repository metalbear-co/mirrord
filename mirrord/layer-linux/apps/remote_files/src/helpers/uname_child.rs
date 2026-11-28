//! Forks a child that calls `uname`, prints `CHILD <pid>`, and `WAITED` once the child has ended,
//! and then sleeps for 30 seconds, so that the run outlives the child.

use std::{process::ExitCode, thread, time::Duration};

use layer_linux_apps_common::process::Child;
use nix::sys::utsname::uname;

pub fn main() -> ExitCode {
    // SAFETY: the program doesn't spawn threads.
    let child = match unsafe { Child::fork(|| i32::from(uname().is_err())) } {
        Ok(child) => child,
        Err(errno) => {
            println!("FORK ERR {errno:?}");
            return ExitCode::FAILURE;
        }
    };
    println!("CHILD {}", child.pid());
    let _ = child.wait();
    println!("WAITED");
    thread::sleep(Duration::from_secs(30));

    ExitCode::SUCCESS
}
