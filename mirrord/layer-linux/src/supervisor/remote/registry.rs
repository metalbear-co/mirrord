//! The registration of dummies, their lookup, and the detection of their release (see the module
//! docs of [`super`]).

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap},
    convert::Infallible,
    ffi::CString,
    fs::File,
    io, mem,
    os::fd::{AsFd, AsRawFd, OwnedFd, RawFd},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use itertools::Itertools;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    sys::{
        inotify::{AddWatchFlags, Inotify, WatchDescriptor},
        stat::{Mode, fstat},
    },
};
use rustix::fs::MemfdFlags;
use tokio::{
    io::{Interest, unix::AsyncFd},
    time::Instant,
};

use super::{
    DUMMY_NAME_PREFIX, DirState, Dummy, DummyId, OwnedRemoteFile, ProcFdPath, Remote, RemoteDir,
    UNWATCHED_PROBE_INTERVAL,
};

#[cfg(test)]
mod tests;

/// The registry's entry of a dummy.
struct Entry {
    dummy: Rc<Dummy>,

    /// The inotify watch, [`None`] if the supervisor probes the dummy periodically instead.
    wd: Option<WatchDescriptor>,
}

/// The registered dummies, by id and by inotify watch.
#[derive(Default)]
pub(super) struct Registry {
    by_id: HashMap<DummyId, Entry>,
    by_wd: HashMap<WatchDescriptor, DummyId>,
}

impl Remote {
    /// Whether any dummy is registered. Without dummies, the supervisor doesn't need to look at
    /// the program's descriptors.
    pub(super) fn has_dummies(&self) -> bool {
        !self.registry.borrow().by_id.is_empty()
    }

    /// Creates the dummy for a remote file that was just opened for the program, and returns the
    /// descriptor to inject with `Response::InjectFd`, which applies `O_CLOEXEC`. Never blocks.
    ///
    /// `path` is the remote path that the file was opened with, and `dir` is the directory stream
    /// of a remote directory. `flags` are the program's `open` flags. The data syscalls enforce
    /// their access mode, because the remote file may be open for more, for example writable for
    /// `O_CREAT`.
    ///
    /// The dummy owns the remote file and the stream, and closes them when it's released. When the
    /// dummy can't be created, they are closed right away.
    pub fn register(
        &self,
        file: OwnedRemoteFile,
        path: PathBuf,
        dir: Option<RemoteDir>,
        flags: i32,
    ) -> io::Result<OwnedFd> {
        /// `F_SETSIG`, which the libc crate doesn't define for these targets.
        const F_SETSIG: libc::c_int = 10;

        let id = self.next_id.get();
        self.next_id.set(DummyId(id.0 + 1));

        let (anchor, fd, stat) = (|| {
            // A prefix and a number have no NUL.
            let name =
                CString::new(format!("{DUMMY_NAME_PREFIX}{}", id.0)).expect("the name has no NUL");
            // The memfd is closed at the end of the closure, before the watch exists, so its close
            // causes no event.
            let memfd = rustix::fs::memfd_create(&name, MemfdFlags::CLOEXEC)?;
            // Opening the memfd again through `/proc/self/fd` creates a new open file description.
            let reopen = |flags: i32| {
                let path = ProcFdPath::new("self", memfd.as_raw_fd());
                let flags = OFlag::from_bits_retain(flags) | OFlag::O_CLOEXEC;
                nix::fcntl::open(path.as_cstr(), flags, Mode::empty())
            };
            // The lease probe doesn't count the original description (see the module docs).
            let anchor = File::from(reopen(libc::O_RDWR)?);
            let dummy = reopen(flags & (libc::O_ACCMODE | libc::O_APPEND | libc::O_NONBLOCK))?;

            let stat = fstat(&anchor)?;
            // SAFETY: `F_SETSIG` takes an integer argument and touches no memory.
            unsafe { libc::fcntl(anchor.as_raw_fd(), F_SETSIG, libc::SIGURG) };

            Ok::<_, io::Error>((anchor, dummy, stat))
        })()
        .inspect_err(|error| {
            tracing::warn!(%error, remote_fd = file.fd, ?path, "failed to create a dummy");
        })?;

        let wd = self.add_watch(&anchor);
        let dir = dir.map(|stream| tokio::sync::Mutex::new(DirState::new(stream)));

        tracing::debug!(?id, remote_fd = file.fd, ?path, ?wd, "registered a dummy");
        let dummy = Rc::new(Dummy {
            file,
            path,
            id,
            dev: stat.st_dev,
            ino: stat.st_ino,
            flags,
            appending: Cell::new(flags & libc::O_APPEND != 0),
            anchor,
            cursor: tokio::sync::Mutex::new(()),
            dir,
        });

        let mut registry = self.registry.borrow_mut();
        registry.by_id.insert(id, Entry { dummy, wd });
        if let Some(wd) = wd {
            registry.by_wd.insert(wd, id);
        }

        Ok(fd)
    }

    /// Adds the inotify watch of a new dummy through the anchor. Returns [`None`] if the watch
    /// can't be added, and the supervisor then probes the dummy periodically.
    fn add_watch(&self, anchor: &File) -> Option<WatchDescriptor> {
        let inotify = self.inotify.as_ref()?;
        let path = ProcFdPath::new("self", anchor.as_raw_fd());
        let mask = AddWatchFlags::IN_CLOSE_WRITE | AddWatchFlags::IN_CLOSE_NOWRITE;
        match inotify.add_watch(path.as_cstr(), mask) {
            Ok(wd) => Some(wd),
            Err(error) => {
                if !self.warned_unwatched.replace(true) {
                    tracing::warn!(
                        %error,
                        "cannot watch a remote file, so its release is detected by polling; \
                         raising `fs.inotify.max_user_watches` may help"
                    );
                }
                None
            }
        }
    }

    /// Returns the dummy behind the program's descriptor. While there are no dummies, the lookup
    /// makes no syscalls.
    ///
    /// The dummy keeps its remote file open while the caller holds it, even when the program
    /// releases the dummy meanwhile. So the remote requests of an operation that resolves a path
    /// from a remote directory can use the directory's remote descriptor until the operation is
    /// done.
    pub fn lookup(&self, tid: libc::pid_t, fd: RawFd) -> Option<Rc<Dummy>> {
        if fd < 0 || !self.has_dummies() {
            return None;
        }

        let path = ProcFdPath::new(tid, fd);
        let path = path.as_cstr();
        // The link is read into a buffer on the stack, because every data syscall comes here while
        // dummies exist.
        let mut link = [0u8; 64];
        let len = rustix::fs::readlinkat_raw(rustix::fs::CWD, path, link.as_mut_slice()).ok()?;
        // A link that fills the buffer may be cut off, and no dummy's link is that long.
        if len >= link.len() {
            return None;
        }
        let id = parse_dummy_link(link.get(..len)?)?;
        let dummy = self.registry.borrow().by_id.get(&id)?.dummy.clone();

        // A memfd of the program's own may have the same name. `stat` of a memfd doesn't block.
        let stat = nix::sys::stat::stat(path).ok()?;
        if (stat.st_dev, stat.st_ino) != (dummy.dev, dummy.ino) {
            return None;
        }

        Some(dummy)
    }

    /// Releases the dummy: removes it from the registry, so that the remote file is closed once
    /// no emulated syscall uses the dummy anymore.
    fn release(&self, id: DummyId) {
        let entry = {
            let mut registry = self.registry.borrow_mut();
            let Some(entry) = registry.by_id.remove(&id) else {
                return;
            };
            if let Some(wd) = entry.wd {
                registry.by_wd.remove(&wd);
            }
            entry
        };

        if let (Some(wd), Some(inotify)) = (entry.wd, &self.inotify) {
            let _ = inotify.rm_watch(wd);
        }
        tracing::debug!(dummy = ?entry.dummy, "dummy released, closing the remote file");
    }

    /// Whether the program released the dummy (see the module docs), [`None`] if leases aren't
    /// available.
    fn probe(&self, dummy: &Dummy) -> Option<bool> {
        let anchor = dummy.anchor.as_raw_fd();
        // SAFETY: `F_SETLEASE` takes an integer argument and touches no memory, and the dummy keeps
        // the anchor open.
        let leased = unsafe { libc::fcntl(anchor, libc::F_SETLEASE, libc::F_WRLCK) };
        match Errno::result(leased) {
            Ok(..) => {
                // SAFETY: as above.
                unsafe { libc::fcntl(anchor, libc::F_SETLEASE, libc::F_UNLCK) };
                Some(true)
            }
            Err(Errno::EAGAIN) => Some(false),
            Err(error) => {
                if !self.warned_no_leases.replace(true) {
                    tracing::warn!(
                        %error,
                        "lease probes are not available, trusting inotify close events"
                    );
                }
                None
            }
        }
    }

    /// Probes the dummies, releases those that the program released, and returns those that are
    /// still open.
    ///
    /// With `trust`, which the supervisor passes after a close event, a dummy counts as released
    /// when leases aren't available.
    fn check(&self, ids: impl IntoIterator<Item = DummyId>, trust: bool) -> Vec<DummyId> {
        let mut open = Vec::new();
        for id in ids {
            let Some(dummy) = self
                .registry
                .borrow()
                .by_id
                .get(&id)
                .map(|entry| entry.dummy.clone())
            else {
                continue;
            };
            match self.probe(&dummy) {
                Some(true) => self.release(id),
                Some(false) => open.push(id),
                None if trust => self.release(id),
                None => {}
            }
        }

        open
    }

    /// Reads the pending inotify events. Returns the ids of the dummies with close events, and
    /// whether the queue overflowed.
    fn read_events(&self, inotify: &Inotify) -> nix::Result<(Vec<DummyId>, bool)> {
        let mut closed = Vec::new();
        let mut overflow = false;
        loop {
            let events = match inotify.read_events() {
                Ok(events) => events,
                Err(Errno::EAGAIN) if !closed.is_empty() || overflow => {
                    return Ok((closed, overflow));
                }
                Err(error) => return Err(error),
            };

            for event in events {
                if event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
                    overflow = true;
                    continue;
                }
                let Some(&id) = self.registry.borrow().by_wd.get(&event.wd) else {
                    continue;
                };
                if event.mask.contains(AddWatchFlags::IN_IGNORED) {
                    // The watch is gone, and the supervisor didn't remove it, so the supervisor
                    // probes the dummy periodically from now on.
                    let mut registry = self.registry.borrow_mut();
                    registry.by_wd.remove(&event.wd);
                    if let Some(entry) = registry.by_id.get_mut(&id) {
                        entry.wd = None;
                    }
                    continue;
                }
                closed.push(id);
            }
        }
    }

    /// Detects the released dummies and closes their remote files. Runs forever.
    pub async fn watch_releases(self: Rc<Self>) -> Infallible {
        let registered = self.inotify.as_ref().and_then(|inotify| {
            let fd = inotify.as_fd();
            // SAFETY: the borrow keeps the descriptor open as long as the registration lives.
            let registered = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                .inspect_err(|error| {
                    tracing::warn!(
                        %error,
                        "cannot watch the inotify instance, so released remote files are \
                         detected by polling"
                    )
                })
                .ok()?;
            Some((inotify, registered))
        });

        let mut probe = tokio::time::interval(UNWATCHED_PROBE_INTERVAL);
        probe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut reprobes = Reprobes::default();

        loop {
            let next_reprobe = reprobes.next();
            let readable = async {
                match &registered {
                    Some((inotify, registered)) => {
                        registered.readable().await.map(|guard| (*inotify, guard))
                    }
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                ready = readable => {
                    let Ok((inotify, mut guard)) = ready else { continue };
                    match self.read_events(inotify) {
                        Ok((closed, overflow)) => {
                            if overflow {
                                tracing::warn!("inotify queue overflow, probing every remote file");
                                // `check` borrows the registry again for each dummy.
                                let all = self.registry.borrow().by_id.keys().copied().collect_vec();
                                let open = self.check(all, false);
                                reprobes.schedule(open, 0);
                            }

                            let open = self.check(closed, true);
                            reprobes.schedule(open, 0);
                        }
                        Err(Errno::EAGAIN) => guard.clear_ready(),
                        Err(error) => tracing::warn!(%error, "failed to read inotify events"),
                    }
                }

                _ = tokio::time::sleep_until(next_reprobe.unwrap_or_else(Instant::now)),
                    if next_reprobe.is_some() =>
                {
                    for Reprobe { id, attempt, .. } in reprobes.due(Instant::now()) {
                        let registered = self.registry.borrow().by_id.contains_key(&id);
                        let open = self.check([id], false);
                        if registered && open.is_empty() {
                            tracing::debug!(?id, attempt, "released, found by a repeated probe");
                        }
                        reprobes.schedule(open, attempt + 1);
                    }
                }

                _ = probe.tick() => {
                    if !self.has_dummies() {
                        continue;
                    }

                    // A dummy may have a watch whose events nobody reads, when the inotify
                    // instance exists but the runtime can't watch it.
                    let unwatched = self
                        .registry
                        .borrow()
                        .by_id
                        .iter()
                        .filter(|(_, entry)| entry.wd.is_none() || registered.is_none())
                        .map(|(&id, _)| id)
                        .collect_vec();
                    self.check(unwatched, false);
                }
            }
        }
    }
}

/// A probe to repeat for a dummy that was still open after a close event (see
/// [`Reprobes::schedule`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Reprobe {
    /// When the probe is due.
    at: Instant,

    id: DummyId,

    /// The number of the attempt, from 0.
    attempt: usize,
}

/// The probes to repeat, in the order in which they are due.
#[derive(Default)]
struct Reprobes(BTreeSet<Reprobe>);

impl Reprobes {
    /// The time at which the next probe is due.
    fn next(&self) -> Option<Instant> {
        self.0.first().map(|reprobe| reprobe.at)
    }

    /// Schedules the given attempt for the dummies, unless there were enough attempts already.
    fn schedule(&mut self, ids: impl IntoIterator<Item = DummyId>, attempt: usize) {
        /// The delays of the repeated probes of a dummy that was still open after its close
        /// event, by attempt. The closing task may be in the middle of `__fput` (see the module
        /// docs).
        const REPROBE_DELAYS: [Duration; 4] = [
            Duration::from_millis(1),
            Duration::from_millis(10),
            Duration::from_millis(100),
            Duration::from_secs(1),
        ];

        if let Some(delay) = REPROBE_DELAYS.get(attempt) {
            let at = Instant::now() + *delay;
            self.0
                .extend(ids.into_iter().map(|id| Reprobe { at, id, attempt }));
        }
    }

    /// Takes the probes that are due at `now`.
    fn due(&mut self, now: Instant) -> impl Iterator<Item = Reprobe> + use<> {
        // The probes due at `now` sort before this one, and the later probes after it.
        let first_later = Reprobe {
            at: now,
            id: DummyId(u64::MAX),
            attempt: usize::MAX,
        };
        let later = self.0.split_off(&first_later);

        mem::replace(&mut self.0, later).into_iter()
    }
}

/// Parses the id out of a dummy's `/proc/<pid>/fd/<n>` link.
fn parse_dummy_link(link: &[u8]) -> Option<DummyId> {
    let rest = link
        .strip_prefix(b"/memfd:")?
        .strip_prefix(DUMMY_NAME_PREFIX.as_bytes())?;
    let digits = rest.strip_suffix(b" (deleted)")?;
    if digits.is_empty() || digits.len() > 20 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }

    std::str::from_utf8(digits).ok()?.parse().ok().map(DummyId)
}
