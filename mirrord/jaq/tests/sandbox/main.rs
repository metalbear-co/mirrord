//! End-to-end tests of [`mirrord_jaq::sandbox`], which exists on Linux only.
//!
//! This is a plain `main` (`harness = false`): a sandbox has to be created before the process has
//! a second thread, and the standard test harness runs every test on a thread of its own. The
//! whole binary is one test as far as nextest is concerned.

use std::{ops::Not, process::ExitCode};

#[cfg(target_os = "linux")]
mod linux;

/// The one test this binary reports, in the libtest format that nextest lists tests with.
const TEST_NAME: &str = "sandbox";

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "--list") {
        // nextest lists ignored tests separately, and there are none.
        if args.iter().any(|arg| arg == "--ignored").not() {
            println!("{TEST_NAME}: test");
        }
        return ExitCode::SUCCESS;
    }

    #[cfg(target_os = "linux")]
    return linux::main(args.first().map(String::as_str));
    #[cfg(not(target_os = "linux"))]
    ExitCode::SUCCESS
}
