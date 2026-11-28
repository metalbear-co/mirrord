//! Starts a daemon with a double fork and `setsid`, and exits, so that the supervisor must adopt
//! the daemon and keep serving it after the program and the wrapper exit.
//!
//! The daemon waits until the program has exited, and 2 more seconds, and then reads `<in>`. It
//! writes to `<out>` the command line that its parent has at that time, with spaces between the
//! arguments, then a newline, then the content of `<in>`. It writes them to a temporary file first
//! and renames the file to `<out>`, so that the test never reads a partial file.

use core::assert_matches;
use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use clap::Parser;
use layer_linux_apps_common::process::Child;
use nix::{
    sys::wait::WaitStatus,
    unistd::{Pid, alarm, dup2_stderr, dup2_stdin, dup2_stdout, getpid, getppid, setsid},
};
use procfs::process::Process;

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// `<in>`, the file that the daemon copies.
    input: PathBuf,

    /// `<out>`, the file that the daemon writes.
    output: PathBuf,
}

/// Starts the daemon that copies `<in>` to `<out>` once the program has exited.
pub fn main() {
    let Args { input, output } = Args::parse();
    let program = getpid();

    // The daemon's stderr is `/dev/null`, so its exit code is all that it reports.
    let daemon_body = || i32::from(serve(program, &input, &output).is_err());
    // The intermediate process starts a session, so that the daemon has no controlling terminal,
    // and exits right after it has forked the daemon, so that the supervisor, a child subreaper,
    // adopts the daemon.
    let intermediate_body = || match setsid() {
        Err(_) => 2,
        // SAFETY: the intermediate process is a forked child, which has a single thread.
        Ok(_) => match unsafe { Child::fork(daemon_body) } {
            Ok(_) => 0,
            Err(_) => 3,
        },
    };
    // SAFETY: the program has a single thread.
    let intermediate = unsafe { Child::fork(intermediate_body) }.expect("the program can fork");
    assert_matches!(
        intermediate.wait(),
        Ok(WaitStatus::Exited(_, 0)),
        "the intermediate process should exit with 0"
    );
}

/// The work of the daemon: waits until the process `program` has exited, and copies `input` to
/// `output` after the command line of the daemon's parent.
fn serve(program: Pid, input: &Path, output: &Path) -> io::Result<()> {
    // The daemon holds none of the program's stdio, so that nothing that reads the program's output
    // waits for the daemon.
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    dup2_stdin(&null)?;
    dup2_stdout(&null)?;
    dup2_stderr(&null)?;

    // The default action of `SIGALRM` kills the daemon if the test is broken.
    alarm::set(20);

    // The program has exited when it's gone or a zombie, and `is_alive` counts neither as alive.
    while Process::new(program.as_raw()).is_ok_and(|process| process.is_alive()) {
        thread::sleep(Duration::from_millis(10));
    }
    // The daemon waits 2 more seconds, so that the test can see that nothing waits for it.
    thread::sleep(Duration::from_secs(2));

    let parent = Process::new(getppid().as_raw())
        .and_then(|parent| parent.cmdline())
        .map(|args| args.join(" "))
        .unwrap_or_default();
    let mut content = format!("{parent}\n").into_bytes();
    content.extend(fs::read(input)?);

    let mut temporary = output.as_os_str().to_owned();
    temporary.push(".tmp");
    fs::write(&temporary, content)?;

    fs::rename(&temporary, output)
}
