//! What `/proc` shows of the program's threads.

use std::{
    fs::File,
    os::unix::fs::FileExt,
    thread,
    time::{Duration, Instant},
};

use anyhow::Context;
use nix::unistd::Pid;

/// How long the program waits for a thread to block in a syscall.
pub const BLOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a call stays blocked before the program interrupts it, so that the signal comes while
/// the supervisor waits for the program, rather than before.
pub const BLOCKED_FOR: Duration = Duration::from_millis(500);

/// The `stat` and `syscall` files of a thread in `/proc`, opened once, so that reading them again
/// makes no `open` that the supervisor would handle while the thread waits for it.
pub struct Task {
    /// `/proc/self/task/<tid>/stat`.
    stat: File,

    /// `/proc/self/task/<tid>/syscall`.
    syscall: File,
}

impl Task {
    /// Opens the files of the program's thread `tid`.
    pub fn open(tid: Pid) -> anyhow::Result<Self> {
        let open_file = |file| {
            let path = format!("/proc/self/task/{tid}/{file}");
            File::open(&path).with_context(|| format!("open {path}"))
        };

        Ok(Self {
            stat: open_file("stat")?,
            syscall: open_file("syscall")?,
        })
    }

    /// Whether the thread sleeps (`S`) in one of `syscalls`.
    pub fn sleeps_in(&self, syscalls: &[libc::c_long]) -> bool {
        // Each read starts at the offset 0, so that the file shows the thread's state now.
        let read_file = |file: &File| {
            let mut buf = [0; 1024];
            let len = file.read_at(&mut buf, 0).ok()?;
            Some(String::from_utf8_lossy(buf.get(..len)?).into_owned())
        };

        let sleeping = read_file(&self.stat).is_some_and(|stat| {
            stat.rsplit_once(')')
                .is_some_and(|(_, fields)| fields.starts_with(" S"))
        });
        let current = read_file(&self.syscall)
            .and_then(|line| line.split_whitespace().next()?.parse::<libc::c_long>().ok());

        sleeping && current.is_some_and(|current| syscalls.contains(&current))
    }

    /// Waits until the thread sleeps in one of `syscalls`, for at most [`BLOCK_TIMEOUT`], and
    /// tells whether it does.
    pub fn wait_until_sleeping_in(&self, syscalls: &[libc::c_long]) -> bool {
        let deadline = Instant::now() + BLOCK_TIMEOUT;
        while !self.sleeps_in(syscalls) {
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }

        true
    }
}
