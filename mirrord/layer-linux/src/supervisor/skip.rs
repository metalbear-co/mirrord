//! The program's processes whose syscalls the supervisor lets the kernel execute, because the
//! configuration skips them, like build tools and `skip_processes`, see
//! [`mirrord_layer_lib::skip`].
//!
//! A process is matched by the file name of its executable (`/proc/<tid>/exe`) and by the last part
//! of its `argv[0]` (`/proc/<tid>/cmdline`), as the `LD_PRELOAD` layer matches its own process.
//! The `LD_PRELOAD` layer decides once for each program that a process executes, when it loads into
//! the process, and the processes that the program forks keep the decision. So [`Skipped`] decides
//! once for each [`Image`]: when the first thread of the process makes a trapped syscall after the
//! process has executed the program. The threads that the process starts later share the decision,
//! even when the program has changed its `argv[0]` meanwhile, for example with
//! `prctl(PR_SET_MM_ARG_START)` or by writing over it.
//!
//! The supervisor doesn't see the forks, so a process whose first trapped syscall doesn't follow
//! an exec that the supervisor saw (see [`Skipped::on_exec`]) is a fork, and it shares the image
//! of its parent (`PPid` in `/proc/<pid>/status`), when the parent made a trapped syscall, and
//! still runs the same executable. The parent may have executed another program since the fork,
//! whose image the process must not share. That program's executable differs from the process's,
//! except in rare cases, like a program that executes itself again. A process whose parent exited
//! before its first trapped syscall belongs to the parent's reaper by then. The supervisor then
//! decides afresh for it, unless the reaper is a process of the program with the same executable,
//! like a child subreaper, whose image the process then shares.
//!
//! Reading `/proc` for every trapped syscall would cost more than the syscall itself, so
//! [`Skipped`] keeps the image of each thread, until it's no longer the thread's:
//!
//! - The thread exits, and the kernel may give its tid to another thread. The supervisor doesn't
//!   learn of every exit, because the threads of a process that lives on, and the processes that
//!   their own parents reap, exit without telling it. So each [`Thread`] holds a pidfd of its
//!   thread, in an epoll ([`Skipped::exits`]) that reports the threads that exited, which the
//!   supervisor then forgets at its next decision. The kernel reports the exit before it can give
//!   the tid to another thread, so the supervisor forgets the thread before it gets a trapped
//!   syscall of the other thread.
//! - The process executes another program, see [`Skipped::on_exec`]. The supervisor sees the
//!   `execve` before the kernel executes it, and not when it completes. Until then, the process's
//!   other threads still run the old program, and their trapped syscalls get its image, but the
//!   supervisor keeps no image for the process: after the exec, the new program runs as the main
//!   thread, with the process's pid, so an image kept for that tid would outlive the old program.
//!   A successful exec ends the old program's other threads before the new program runs, so a
//!   thread that the supervisor still knows runs the old program. The exec ends at the next trapped
//!   syscall of a thread of the process that the supervisor doesn't know, in one of three cases:
//!   - the exec's thread traps again, which happens after a failed exec;
//!   - the exec's thread has exited, which happens when a thread other than the main thread
//!     executes a program successfully;
//!   - the process's marks show that the exec succeeded, see [`ExecMarks`].
//!
//!   The process then gets a new image if the exec succeeded, and the image that it had before if
//!   the exec failed.
//!
//! The supervisor keeps a decision only if the notification is still valid after it has read
//! `/proc`, because the thread then still waited in its syscall: the tid was the thread's, and the
//! process didn't execute another program meanwhile, because the kernel ends the other threads'
//! syscalls before it replaces the program.
//!
//! [`Skipped`] also keeps the fs filter of each image, which depends on the process's executable,
//! working directory, `HOME` and `TMPDIR`, see [`Skipped::file_filter`].

use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::HashMap,
    ffi::OsStr,
    fs::{self, File},
    io::{self, BufRead, BufReader},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    rc::Rc,
};

use itertools::Itertools;
use mirrord_config::LayerConfig;
use mirrord_layer_lib::file::filter::FileFilter;
use nix::{
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout},
};
use procfs::{
    FromRead,
    process::{Stat, Status},
};
use rustix::process::{Pid, PidfdFlags, pidfd_open};

use super::Call;
use crate::sys;

#[cfg(test)]
mod tests;

/// What the fs filter of a process depends on, see [`Skipped::file_filter`].
#[derive(Clone, PartialEq, Eq, Hash)]
struct FilterKey {
    executable: Option<PathBuf>,
    cwd: Option<PathBuf>,
    home: Option<String>,
    temp_dir: PathBuf,
}

/// The bit of the data of a [`Skipped::exits`] event that tells the exit of a process of
/// [`State::execs`], whose pid is in the low bits, from the exit of a thread of
/// [`State::threads`], whose tid is in the low bits.
const PROCESS_EXIT: u64 = 1 << 32;

/// The maximum number of threads that [`Skipped`] keeps, see [`State::make_room`].
const MAX_THREADS: usize = 4096;

/// Decides which threads the supervisor skips, see the module's docs.
pub struct Skipped {
    config: &'static LayerConfig,

    /// The threads that made a trapped syscall, and the execs that haven't ended yet.
    state: RefCell<State>,

    /// The compiled fs filters, see [`FilterKey`].
    compiled: RefCell<HashMap<FilterKey, Rc<FileFilter>>>,

    /// An epoll that reports the threads and the processes that exited. It holds the pidfds of
    /// [`State::threads`], keyed by tid, and of the processes of [`State::execs`], keyed by pid and
    /// [`PROCESS_EXIT`]. Such a process often exits without another trapped syscall, like a child
    /// whose `execve` failed, and which its parent reaps.
    exits: Epoll,
}

#[derive(Default)]
struct State {
    /// The threads that made a trapped syscall, by tid.
    threads: HashMap<libc::pid_t, Thread>,

    /// The processes with a thread that executes another program, by pid, see
    /// [`Skipped::on_exec`].
    execs: HashMap<libc::pid_t, Exec>,
}

impl State {
    /// The image of the parent `ppid` of the process `tgid`, which the process shares when it's a
    /// fork that still runs the parent's executable, see the module's docs.
    fn parent_image(&self, tgid: libc::pid_t, ppid: libc::pid_t) -> Option<Rc<Image>> {
        let parent = self.threads.get(&ppid)?;
        if self.execs.contains_key(&parent.tgid) {
            return None;
        }

        let executable = fs::read_link(format!("/proc/{tgid}/exe")).ok()?;

        (parent.image.executable.as_ref() == Some(&executable)).then(|| parent.image.clone())
    }

    /// Forgets threads until `adding` more fit under the limit of the threads that [`Skipped`]
    /// keeps: the threads other than the main threads first, because the later threads of a
    /// process find its image on its main thread. When a forgotten thread traps again, the
    /// supervisor decides afresh for it, which only changes the decision when the thread's program
    /// has changed its `argv[0]` meanwhile.
    fn make_room(&mut self, adding: usize) {
        let excess = (self.threads.len() + adding).saturating_sub(MAX_THREADS);
        if excess == 0 {
            return;
        }

        // `extract_if` removes only the threads that the iterator yields, so each pass stops at
        // the last thread that it forgets, rather than scanning all of them.
        let forgotten = self
            .threads
            .extract_if(|&tid, thread| tid != thread.tgid)
            .take(excess)
            .count();
        // Only main threads are left when the other threads weren't enough.
        self.threads
            .extract_if(|_, _| true)
            .take(excess - forgotten)
            .for_each(drop);
    }
}

/// A thread that made a trapped syscall.
struct Thread {
    /// A pidfd of the thread, with `PIDFD_THREAD`, which tells whether the thread exited.
    pidfd: Rc<OwnedFd>,

    /// The pid of the thread's process.
    tgid: libc::pid_t,

    image: Rc<Image>,
}

/// What the supervisor decided for a program that a process executes, which the process's threads
/// and the processes that it forks share.
pub struct Image {
    skipped: bool,

    /// The executable of the process when the supervisor decided.
    executable: Option<PathBuf>,

    /// The working directory of the process when the supervisor decided, which the `LD_PRELOAD`
    /// layer reads when it loads into the process.
    cwd: Option<PathBuf>,

    /// The fs filter of the processes that run the image, once it's compiled, see
    /// [`Skipped::file_filter`].
    filter: OnceCell<Rc<FileFilter>>,

    /// Whether the supervisor warned that it can't read the memory of a process that runs the
    /// image, see [`Skipped::first_unreadable`].
    warned_unreadable: Cell<bool>,
}

/// A thread that executes another program, see [`Skipped::on_exec`].
struct Exec {
    tid: libc::pid_t,

    /// A pidfd of the thread, when it isn't the process's main thread: it exits when the exec
    /// succeeds, because the thread then takes the main thread's tid. [`None`] for the main
    /// thread, and when `pidfd_open` failed, see [`Self::outcome`].
    pidfd: Option<OwnedFd>,

    /// A pidfd of the process, in [`Skipped::exits`], which reports when the process exits before
    /// the exec ends.
    process: Option<OwnedFd>,

    /// The image of the process before the exec, which it keeps when the exec fails.
    previous: Option<Rc<Image>>,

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

impl Skipped {
    pub fn new(config: &'static LayerConfig) -> io::Result<Self> {
        Ok(Self {
            config,
            state: RefCell::default(),
            compiled: RefCell::default(),
            exits: Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?,
        })
    }

    /// Whether the thread of the trapped syscall belongs to a skipped process.
    pub fn is_skipped(&self, call: &Call) -> bool {
        self.image(call).skipped
    }

    /// Whether the supervisor should warn that it can't read the memory of the trapped thread's
    /// process: only the first time for each image, so that it warns once for each program rather
    /// than for every syscall. The triage has already looked the image up for a path syscall, so
    /// this costs no syscall.
    pub fn first_unreadable(&self, call: &Call) -> bool {
        !self.image(call).warned_unreadable.replace(true)
    }

    /// The pidfd of the thread of the trapped syscall, which [`Skipped`] keeps once it has looked
    /// the thread up for the syscall. The supervisor has then forgotten the threads that exited
    /// before the syscall, so the pidfd is of the trapped thread rather than of one that had its
    /// tid before.
    pub fn thread_pidfd(&self, call: &Call) -> Option<Rc<OwnedFd>> {
        self.image(call);
        let state = self.state.borrow();
        let thread = state.threads.get(&call.notif.tid)?;

        Some(thread.pidfd.clone())
    }

    /// The image of the thread of the trapped syscall, see the module's docs. Looked up once for
    /// each trapped syscall.
    fn image(&self, call: &Call) -> Rc<Image> {
        call.image.get_or_init(|| self.look_up_image(call)).clone()
    }

    fn look_up_image(&self, call: &Call) -> Rc<Image> {
        let tid = call.notif.tid;
        let mut state = self.state.borrow_mut();
        self.forget_exited(&mut state);

        // A thread that the supervisor still knows runs the program of its image, even while
        // another thread of its process executes another program, see the module's docs.
        if let Some(thread) = state.threads.get(&tid) {
            return thread.image.clone();
        }

        // Without its process, the supervisor can't tell which image the thread shares, or which
        // threads share the decision, so it decides for the thread alone, and keeps nothing.
        let Status { tgid, ppid, .. } = match sys::task_status(tid) {
            Ok(status) => status,
            Err(error) => {
                tracing::debug!(tid, %error, "failed to read the process of a thread");
                return Rc::new(self.decide(tid));
            }
        };
        let exec_end = match state.execs.get(&tgid) {
            Some(exec) => match exec.outcome(tgid, tid) {
                Some(end) => Some(end),
                // The thread still runs the old program.
                None => {
                    return exec
                        .previous
                        .clone()
                        .unwrap_or_else(|| Rc::new(self.decide(tid)));
                }
            },
            None => None,
        };
        let image = match exec_end {
            None => None,
            Some(ExecEnd::Failed) => state
                .execs
                .get(&tgid)
                .and_then(|exec| exec.previous.clone()),
            Some(ExecEnd::Succeeded) => Some(Rc::new(self.decide(tid))),
        };
        let image = image
            .or_else(|| {
                let main_thread = state.threads.get(&tgid)?;
                (!has_exited(main_thread.pidfd.as_fd())).then(|| main_thread.image.clone())
            })
            .or_else(|| state.parent_image(tgid, ppid))
            .unwrap_or_else(|| Rc::new(self.decide(tid)));

        // The main thread gets the image too, where the process's later threads find it.
        let main_thread = (tgid != tid && !state.threads.contains_key(&tgid)).then_some(tgid);
        let thread_flags = PidfdFlags::from_bits_retain(libc::PIDFD_THREAD);
        let pidfds = std::iter::once(tid)
            .chain(main_thread)
            .filter_map(|tid| Some((tid, pidfd_open(Pid::from_raw(tid)?, thread_flags).ok()?)))
            .collect_vec();
        // The supervisor keeps the image only while the thread still waits in its syscall, see
        // the module's docs.
        if call.ensure_valid().is_err() {
            return image;
        }

        if exec_end.is_some() {
            state.execs.remove(&tgid);
        }
        state.make_room(pidfds.len());
        for (tid, pidfd) in pidfds {
            let event = EpollEvent::new(EpollFlags::EPOLLIN, tid as u64);
            if self.exits.add(&pidfd, event).is_ok() {
                let thread = Thread {
                    pidfd: Rc::new(pidfd),
                    tgid,
                    image: image.clone(),
                };
                state.threads.insert(tid, thread);
            }
        }

        image
    }

    /// Forgets the threads and the processes that exited, which [`Self::exits`] reports.
    fn forget_exited(&self, state: &mut State) {
        let mut events = [EpollEvent::empty(); 64];
        loop {
            let Ok(ready) = self.exits.wait(&mut events, EpollTimeout::ZERO) else {
                return;
            };
            for event in events.get(..ready).unwrap_or_default() {
                let id = (event.data() & !PROCESS_EXIT) as libc::pid_t;
                if event.data() & PROCESS_EXIT == 0 {
                    state.threads.remove(&id);
                } else {
                    state.execs.remove(&id);
                }
            }
            if ready < events.len() {
                return;
            }
        }
    }

    /// Forgets the image of the process whose thread `tid` is about to execute another program in
    /// the trapped `execve`, and keeps no decision for the process until the exec ends, see the
    /// module's docs.
    pub fn on_exec(&self, tid: libc::pid_t) {
        /// The maximum number of processes that [`Skipped`] keeps in [`State::execs`]. Each holds
        /// a pidfd until its process exits or traps again. When a forgotten process traps again,
        /// the supervisor decides afresh for it, rather than giving it its image from before a
        /// failed exec.
        const MAX_EXECS: usize = 4096;

        let mut state = self.state.borrow_mut();
        // A thread that exited may have left its tid to the process that executes now, which must
        // not get the thread's image.
        self.forget_exited(&mut state);

        let thread = state.threads.remove(&tid);
        // A thread that executes again after its last exec failed, like each `execve` of a search
        // in `PATH`, is no longer in `threads`. Its process is in `execs` then, and when `tid` is
        // the key, the thread is the process's main thread: the key's process hasn't exited, which
        // `exits` would have reported, so no other task has its pid.
        let pending_main_thread = state
            .execs
            .get(&tid)
            .is_some_and(|exec| exec.process.is_some());
        let tgid = match &thread {
            Some(thread) => thread.tgid,
            None if pending_main_thread => tid,
            None => match sys::task_status(tid) {
                Ok(status) => status.tgid,
                // The thread is gone, so it executes nothing, unless the supervisor is out of
                // descriptors for a moment.
                Err(error) => {
                    tracing::debug!(tid, %error, "failed to read the process of a thread");
                    return;
                }
            },
        };
        let main_thread = state.threads.remove(&tgid);
        let marks = ExecMarks::read(tgid, tid);
        // A process that executes again before its last exec ended, without a trapped syscall in
        // between, runs the program that it ran before the last exec when that exec failed. The
        // last exec's pidfd of the process, which is in `exits` already, serves the new exec, so
        // that a search in `PATH`, which executes once for each directory, opens it once.
        let (earlier, earlier_process) = match state.execs.remove(&tgid) {
            Some(exec) => {
                let failed = exec.end(&marks) == ExecEnd::Failed;
                (exec.previous.filter(|_| failed), exec.process)
            }
            None => (None, None),
        };
        let previous = thread
            .or(main_thread)
            .map(|thread| thread.image)
            .or(earlier);

        let pidfd = if tid == tgid {
            None
        } else {
            let flags = PidfdFlags::from_bits_retain(libc::PIDFD_THREAD);
            Pid::from_raw(tid).and_then(|tid| pidfd_open(tid, flags).ok())
        };
        let process = earlier_process.or_else(|| {
            Pid::from_raw(tgid)
                .and_then(|tgid| pidfd_open(tgid, PidfdFlags::empty()).ok())
                .filter(|process| {
                    let event = EpollEvent::new(EpollFlags::EPOLLIN, PROCESS_EXIT | tgid as u64);
                    self.exits.add(process, event).is_ok()
                })
        });

        if state.execs.len() >= MAX_EXECS
            && let Some(&forgotten) = state.execs.keys().next()
        {
            state.execs.remove(&forgotten);
        }
        state.execs.insert(
            tgid,
            Exec {
                tid,
                pidfd,
                process,
                previous,
                marks,
            },
        );
    }

    /// Forgets the process `pid`, which exited, and whose pid the kernel may give to another
    /// process.
    pub fn on_exit(&self, pid: libc::pid_t) {
        let mut state = self.state.borrow_mut();
        state.threads.remove(&pid);
        state.execs.remove(&pid);
    }

    /// The fs filter of the process of the trapped syscall's thread: `base`, with the default
    /// local and not found patterns of the process's executable, working directory, `HOME` and
    /// temporary directory, see [`FileFilter::for_process`].
    ///
    /// The `LD_PRELOAD` layer builds the filter when it loads into a process, so the working
    /// directory is the one at the decision for the image (see the module's docs), and stays the
    /// same after a `chdir`, even in the processes that the program forks. `HOME` and `TMPDIR` are
    /// the ones that the program was executed with, from `/proc/<tid>/environ`.
    pub fn file_filter(&self, call: &Call, base: &FileFilter) -> Rc<FileFilter> {
        /// The maximum number of fs filters that are kept compiled, one for each executable,
        /// working directory, `HOME` and temporary directory.
        const MAX_FILTERS: usize = 64;

        let image = self.image(call);
        if let Some(filter) = image.filter.get() {
            return filter.clone();
        }

        let (home, temp_dir) = read_home_and_temp_dir(call.notif.tid);
        let filter = {
            let mut compiled = self.compiled.borrow_mut();
            if compiled.len() >= MAX_FILTERS
                && let Some(key) = compiled.keys().next().cloned()
            {
                compiled.remove(&key);
            }
            let key = FilterKey {
                executable: image.executable.clone(),
                cwd: image.cwd.clone(),
                home,
                temp_dir,
            };
            compiled
                .entry(key)
                .or_insert_with_key(|key| {
                    Rc::new(base.for_process(
                        key.cwd.as_deref(),
                        key.executable.as_deref(),
                        key.home.as_deref(),
                        &key.temp_dir,
                    ))
                })
                .clone()
        };
        // The environment was the image's only if the notification is still valid, see the
        // module's docs.
        if call.ensure_valid().is_ok() {
            let _ = image.filter.set(filter.clone());
        }

        filter
    }

    /// Decides for the program that the thread `tid` runs, see the module's docs.
    fn decide(&self, tid: libc::pid_t) -> Image {
        let executable = fs::read_link(format!("/proc/{tid}/exe")).ok();
        let exec_name = executable
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| String::from_utf8_lossy(name.as_bytes()).into_owned())
            .unwrap_or_default();

        let argv0 = read_argv0(tid).unwrap_or_default();
        let invoked_as = argv0
            .rsplit(|&byte| byte == b'/')
            .next()
            .unwrap_or_default();
        let invoked_as = String::from_utf8_lossy(invoked_as);

        let skipped =
            !mirrord_layer_lib::skip::should_load_with(&exec_name, &invoked_as, self.config);
        tracing::debug!(tid, exec_name, %invoked_as, skipped, "decided whether to skip a process");

        Image {
            skipped,
            executable,
            cwd: fs::read_link(format!("/proc/{tid}/cwd")).ok(),
            filter: OnceCell::new(),
            warned_unreadable: Cell::new(false),
        }
    }
}

/// Reads `argv[0]` of the thread `tid` from `/proc/<tid>/cmdline`, up to its NUL. The command line
/// can be long, so the reads are small: an `argv[0]` usually fits in the first one.
fn read_argv0(tid: libc::pid_t) -> io::Result<Vec<u8>> {
    /// The size of each read, which holds the usual `argv[0]`, a path.
    const READ_SIZE: usize = 256;

    let mut argv0 = Vec::new();
    BufReader::with_capacity(READ_SIZE, File::open(format!("/proc/{tid}/cmdline"))?)
        .read_until(0, &mut argv0)?;
    if argv0.last() == Some(&0) {
        argv0.pop();
    }

    Ok(argv0)
}

/// Reads `HOME` and the temporary directory from the environment that the program of the thread
/// `tid` was executed with, as the `LD_PRELOAD` layer reads them in the process: it ignores a
/// `HOME` that isn't UTF-8, and takes the temporary directory from `TMPDIR`, or `/tmp` without
/// it, as `std::env::temp_dir` does on Linux.
fn read_home_and_temp_dir(tid: libc::pid_t) -> (Option<String>, PathBuf) {
    let environ = fs::read(format!("/proc/{tid}/environ")).unwrap_or_default();
    let variable = |name: &[u8]| {
        environ
            .split(|&byte| byte == 0)
            .find_map(|variable| variable.strip_prefix(name)?.strip_prefix(b"="))
    };

    let home = variable(b"HOME").and_then(|home| String::from_utf8(home.to_vec()).ok());
    let temp_dir = variable(b"TMPDIR").map_or_else(
        || PathBuf::from("/tmp"),
        |temp_dir| PathBuf::from(OsStr::from_bytes(temp_dir)),
    );

    (home, temp_dir)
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
