//! An interactive job for the tests of job control in a terminal, which reports the signals that
//! reach it and runs the commands that it reads from the terminal.
//!
//! It forks a child in its process group, prints `READY pid=<pid> child=<pid>`, and runs the
//! commands that it reads from stdin, one per line:
//!
//! - `count` prints `COUNT int=<n> term=<n>`, the numbers of SIGINTs and SIGTERMs that the program
//!   received;
//! - `stat` prints `STAT ok` after it stats `/`, which the layer traps;
//! - `quit` exits with 0.
//!
//! The program reports each SIGINT and SIGTERM with `SIGNAL int=<n> term=<n>`. SIGQUIT and SIGTSTP
//! keep their default actions.

use std::{
    fs, io,
    os::fd::AsFd,
    sync::atomic::{AtomicU32, Ordering},
};

use clap::Parser;
use layer_linux_apps_common::process::Child;
use libc::c_int;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, ppoll},
    sys::{
        prctl,
        signal::{
            self, SaFlags, SigAction, SigHandler, SigSet, SigmaskHow, Signal, kill, sigaction,
            sigprocmask,
        },
    },
    unistd::{getpid, getppid, pause, read},
};

/// The program's arguments.
#[derive(Parser)]
struct Args {
    /// Disables the program's core dumps with `PR_SET_DUMPABLE`, so that a shell reports its death
    /// by SIGQUIT the same way with and without the layer.
    #[arg(long)]
    no_core: bool,
}

/// The number of SIGINTs that the program received.
static SIGINTS: AtomicU32 = AtomicU32::new(0);

/// The number of SIGTERMs that the program received.
static SIGTERMS: AtomicU32 = AtomicU32::new(0);

/// Forks the child, and runs the commands from stdin until `quit` or the end of the input.
pub fn main() {
    /// Counts a SIGINT or a SIGTERM.
    extern "C" fn count_signal(signal: c_int) {
        if signal == libc::SIGINT {
            SIGINTS.fetch_add(1, Ordering::Relaxed);
        } else {
            SIGTERMS.fetch_add(1, Ordering::Relaxed);
        }
    }

    if Args::parse().no_core {
        prctl::set_dumpable(false).expect("the core dumps can be disabled");
    }

    let parent = getpid();
    // The child stays in the program's process group, so that `^Z` stops it too, and it dies with
    // the program.
    let child_body = || {
        let _ = prctl::set_pdeathsig(Signal::SIGKILL);
        if getppid() != parent {
            // The program died before the child set `PR_SET_PDEATHSIG`.
            return 0;
        }
        for ignored in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGQUIT] {
            // SAFETY: ignoring a signal installs no handler.
            let _ = unsafe { signal::signal(ignored, SigHandler::SigIgn) };
        }
        loop {
            pause();
        }
    };
    // SAFETY: the program has a single thread.
    let child = unsafe { Child::fork(child_body) }.expect("the program can fork");

    // SIGINT and SIGTERM are blocked, except while the program waits for input in `ppoll`, so that
    // it reports each of them before it reads the next command.
    let counted: SigSet = [Signal::SIGINT, Signal::SIGTERM].into_iter().collect();
    let action = SigAction::new(
        SigHandler::Handler(count_signal),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in counted.iter() {
        // SAFETY: the handler only updates atomics, which is async-signal-safe.
        unsafe { sigaction(signal, &action) }.expect("SIGINT and SIGTERM can have handlers");
    }
    let mut waiting_mask = SigSet::empty();
    sigprocmask(
        SigmaskHow::SIG_BLOCK,
        Some(&counted),
        Some(&mut waiting_mask),
    )
    .expect("SIGINT and SIGTERM can be blocked");
    for signal in counted.iter() {
        waiting_mask.remove(signal);
    }

    println!("READY pid={parent} child={}", child.pid());

    let stdin = io::stdin();
    let mut reported = (0, 0);
    let mut input = [0; 512];
    loop {
        let received = (
            SIGINTS.load(Ordering::Relaxed),
            SIGTERMS.load(Ordering::Relaxed),
        );
        if received != reported {
            println!("SIGNAL int={} term={}", received.0, received.1);
            reported = received;
        }

        let mut stdin_poll = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        match ppoll(&mut stdin_poll, None, Some(waiting_mask)) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(error) => {
                eprintln!("ppoll: {error}");
                break;
            }
        }

        // The program reads stdin with a raw `read`, because `Stdin` buffers what it reads, and
        // `ppoll` wouldn't see a command that waits in that buffer.
        let read_bytes = match read(stdin.as_fd(), &mut input) {
            Ok(0) => break,
            Ok(read_bytes) => read_bytes,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        };
        let command = input[..read_bytes]
            .split(|&byte| byte == b'\r' || byte == b'\n')
            .next()
            .unwrap_or_default();
        match command {
            b"count" => println!(
                "COUNT int={} term={}",
                SIGINTS.load(Ordering::Relaxed),
                SIGTERMS.load(Ordering::Relaxed)
            ),
            b"stat" => match fs::metadata("/") {
                Ok(_) => println!("STAT ok"),
                Err(error) => println!("STAT failed: {error}"),
            },
            b"quit" => break,
            _ => println!("UNKNOWN: {}", String::from_utf8_lossy(command)),
        }
    }

    let _ = kill(child.pid(), Signal::SIGKILL);
}
