use std::{
    fs,
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::Path,
};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use procfs::{FromRead, process::Stat};

#[cfg(test)]
mod tests;

/// A thread that executes another program, see [`Skipped::on_exec`].
struct Exec {
    tid: libc::pid_t,

    /// A pidfd of the thread, when it isn't the process's main thread: it exits when the exec
    /// succeeds, because the thread then takes the main thread's tid. [`None`] for the main
    /// thread, and when `pidfd_open` failed, see [`Self::outcome`].
    pidfd: Option<OwnedFd>,

    /// What the exec changes if it succeeds, as it was before the exec.
    marks: ExecMarks,
}

/// What an `execve` that succeeds changes in a process, which tells whether an exec succeeded, see
/// [`Exec::outcome`]. An exec that fails changes none of them.
///
/// An exec that succeeds builds the arguments and the environment anew on the new program's stack,
/// whose address the kernel randomizes. Without the randomization, as under a debugger, the layout
/// depends only on the sizes of the executed path, the arguments and the environment. The
/// executable and the main thread's name then tell the programs apart. All of them stay the same
/// only when a program executes itself again, under the same name, with arguments and an
/// environment of the same sizes, and without the randomization.
///
/// The layout and the executable belong to the whole process, and are read through the thread of
/// the trapped syscall, which waits in the syscall, so it's alive. The process's main thread may
/// have exited while the process's other threads keep running, and the kernel then shows no layout
/// and no executable for it. The name is the main thread's, because the new program runs as the
/// main thread. The names of the other threads, which differ from each other and from the main
/// thread's, would make an exec that failed look like one that succeeded.
#[derive(Debug, Default, PartialEq, Eq)]
struct ExecMarks {
    /// Where the memory of the process holds its arguments and its environment: `arg_start`,
    /// `arg_end`, `env_start` and `env_end` of `/proc/<tgid>/task/<tid>/stat`.
    layout: Option<[u64; 4]>,

    /// The device and the inode of the process's executable, from `/proc/<tgid>/task/<tid>/exe`.
    executable: Option<(u64, u64)>,

    /// The main thread's name, from `/proc/<tgid>/comm`, which an exec sets to the file name of
    /// the executed path.
    name: Option<Vec<u8>>,
}

impl ExecMarks {
    /// Reads the marks of the process `tgid` through its thread `tid`, those that the supervisor
    /// may read: the kernel shows zeros in the layout to a process that may not trace the process.
    ///
    /// The layout comes from the thread's own `stat`, because `/proc/<tgid>/stat` sums the times of
    /// all the process's threads, which costs more the more threads the process has.
    fn read(tgid: libc::pid_t, tid: libc::pid_t) -> Self {
        let layout = Stat::from_file(format!("/proc/{tgid}/task/{tid}/stat"))
            .ok()
            .and_then(|stat| {
                Some([
                    stat.arg_start?,
                    stat.arg_end?,
                    stat.env_start?,
                    stat.env_end?,
                ])
            })
            .filter(|&layout| layout != [0; 4]);
        let executable = fs::metadata(format!("/proc/{tgid}/task/{tid}/exe"))
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()));
        let name = fs::read(format!("/proc/{tgid}/comm")).ok();

        Self {
            layout,
            executable,
            name,
        }
    }
}

/// How an exec ended, see [`Exec::outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecEnd {
    Succeeded,
    Failed,
}

impl Exec {
    /// How the exec has ended, or [`None`] while it hasn't, at a trapped syscall of a thread `tid`
    /// of the process `tgid` that the supervisor doesn't know yet, see the module's docs.
    ///
    /// The exec has ended in one of three cases:
    /// - its thread traps again, which happens after a failed exec;
    /// - its thread has exited, which happens when a thread other than the main thread executes a
    ///   program successfully;
    /// - the process's marks show that the exec succeeded.
    ///
    /// A main thread that executes a program may make no trapped syscall for a long time, while the
    /// new program's other threads do.
    fn outcome(&self, tgid: libc::pid_t, tid: libc::pid_t) -> Option<ExecEnd> {
        let thread_done = self.tid == tid
            || match &self.pidfd {
                Some(pidfd) => has_exited(pidfd.as_fd()),
                // The main thread lives as long as the process.
                None if self.tid == tgid => false,
                // `pidfd_open` failed. The thread's directory is removed when the thread exits,
                // but a new thread of the process may get its tid, and the exec then ends only
                // when that thread exits.
                None => !Path::new(&format!("/proc/{tgid}/task/{}", self.tid)).exists(),
            };

        let now = ExecMarks::read(tgid, tid);
        if thread_done {
            Some(self.end(&now))
        } else {
            (self.marks_changed(&now) == Some(true)).then_some(ExecEnd::Succeeded)
        }
    }

    /// How the exec ended, once it has ended, from the process's marks `now`. When no mark is
    /// known before and after, the exec counts as succeeded, so that the supervisor decides again
    /// for the program that the process now runs.
    fn end(&self, now: &ExecMarks) -> ExecEnd {
        if self.marks_changed(now).unwrap_or(true) {
            ExecEnd::Succeeded
        } else {
            ExecEnd::Failed
        }
    }

    /// Whether any of the process's marks that are known before the exec and `now` differs, or
    /// [`None`] when no mark is known both times, see [`ExecMarks`].
    fn marks_changed(&self, now: &ExecMarks) -> Option<bool> {
        fn differs<T: PartialEq>(before: &Option<T>, after: &Option<T>) -> Option<bool> {
            Some(before.as_ref()? != after.as_ref()?)
        }

        let before = &self.marks;

        [
            differs(&before.layout, &now.layout),
            differs(&before.executable, &now.executable),
            differs(&before.name, &now.name),
        ]
        .into_iter()
        .flatten()
        .reduce(|changed, differs| changed || differs)
    }
}

/// Whether the thread of the pidfd exited.
fn has_exited(pidfd: BorrowedFd<'_>) -> bool {
    let mut pollfds = [PollFd::new(pidfd, PollFlags::POLLIN)];
    let polled = poll(&mut pollfds, PollTimeout::ZERO);
    let [pollfd] = pollfds;
    match polled {
        Ok(0) => false,
        Ok(_) => pollfd
            .revents()
            .is_some_and(|revents| revents.contains(PollFlags::POLLIN)),
        Err(_) => true,
    }
}
