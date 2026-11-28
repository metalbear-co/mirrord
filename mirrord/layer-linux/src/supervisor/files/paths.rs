//! Where the program's absolute paths lead: the decisions of the fs configuration (see
//! [`Resolved::classify`]), and the remote paths, with what the kernel checks while it walks them
//! (see [`RemotePath`]).

use std::{
    ffi::{CString, OsStr, OsString},
    io,
    os::{
        fd::RawFd,
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Path, PathBuf},
    rc::Rc,
};

use itertools::Itertools;
use mirrord_layer_lib::file::{
    filter::{FileFilter, PathUse, Route},
    mapper::FileRemapper,
    prefetched::PrefetchedFiles,
};
use nix::errno::Errno;

use crate::supervisor::{
    dns::{MockResolvConf, RESOLV_CONF},
    remote::Dummy,
};

#[cfg(test)]
mod tests;

/// How an operation uses its path, which decides where the path leads.
#[derive(Debug, Clone, Copy)]
pub(super) struct Access {
    /// Whether the operation modifies the file.
    pub(super) write: bool,

    /// Whether the operation follows a symlink in the last component.
    pub(super) follow: bool,

    pub(super) path_use: PathUse,

    /// Whether the operation acts on the file's content or attributes. A copy that
    /// `feature.fs.prefetch` made serves these operations (see [`Resolved::classify`]).
    pub(super) prefetchable: bool,
}

/// Where a path leads (see [`Call::resolve_path`](crate::supervisor::Call::resolve_path)).
pub(super) enum Resolved {
    /// The kernel executes the syscall.
    Kernel,

    /// The supervisor executes the operation on this local path. The fs configuration maps the
    /// program's path to it, or it's the copy that `feature.fs.prefetch` made of the remote path
    /// (see [`Self::classify`]).
    Local(CString),

    /// The supervisor executes the operation on the mocked `resolv.conf`, because the operation
    /// reads the real one (see [`Call::resolve_path`](crate::supervisor::Call::resolve_path)).
    Mock(Rc<MockResolvConf>),

    Remote(RemotePath),

    /// The remote file of a dummy, which an empty path with `AT_EMPTY_PATH` refers to.
    Dummy(Rc<Dummy>),
}

impl Resolved {
    /// Decides where the absolute path `raw` leads, as the `LD_PRELOAD` layer does.
    ///
    /// The function maps the path with `feature.fs.mapping` first, and the fs configuration then
    /// decides where the operation on the mapped path goes ([`FileFilter::route`]). Like the
    /// `LD_PRELOAD` layer, it decides on the path that the program gave, with its `.` and `..`, and
    /// it leaves the paths that aren't UTF-8 to the kernel.
    ///
    /// - A remote path is normalized lexically (see [`RemotePath`]).
    /// - The supervisor executes the operation on a local path that the mapping changed, because
    ///   the program's memory holds the original path. In such a path, `/proc/self` and
    ///   `/proc/thread-self` lead to the program (see [`proc_self`]). Other local paths go to the
    ///   kernel.
    /// - A path that the configuration doesn't find fails with `ENOENT`.
    /// - A [prefetchable](Access::prefetchable) operation on a remote path that
    ///   `feature.fs.prefetch` copied goes to the local copy, as the `LD_PRELOAD` layer does in its
    ///   `prefetchable_path_check`. So the writes reach the copy and never the remote. The
    ///   operations that change the remote namespace (`mkdir`, `unlink`, `rename`, ...) and the
    ///   operations that describe the path rather than the file (`readlink`, `statfs`) stay remote.
    ///   The copy is in the CLI's temporary directory, so the supervisor checks on the runtime's
    ///   thread that the copy exists.
    ///
    /// `task` returns the tgid and the tid of the trapped thread.
    pub(super) fn classify(
        filter: &FileFilter,
        remapper: &FileRemapper,
        raw: &[u8],
        access: Access,
        task: impl FnOnce() -> (libc::pid_t, libc::pid_t),
        prefetched: &PrefetchedFiles,
    ) -> io::Result<Self> {
        let Ok(path) = std::str::from_utf8(raw) else {
            return Ok(Self::Kernel);
        };
        let mapped = remapper.change_path_str(path);

        match filter.route(&mapped, access.write, access.path_use) {
            Route::NotFound => Err(io::Error::from(Errno::ENOENT)),
            Route::Remote => Ok(RemotePath::parse(mapped.as_bytes()).resolve(access, prefetched)),
            // The operation goes to the path that the program gave.
            Route::LocalReadOnly => Ok(Self::Kernel),
            Route::Local if mapped == path => Ok(Self::Kernel),
            Route::Local => {
                let mapped = mapped.as_bytes();
                let local =
                    proc_self(mapped, access.follow, task).unwrap_or_else(|| mapped.to_vec());
                Ok(CString::new(local).map_or(Self::Kernel, Self::Local))
            }
        }
    }

    /// Decides where the path `relative`, relative to the dummy of the remote directory `dir`,
    /// leads.
    ///
    /// The path is remote, relative to the remote directory (see [`RemotePath::beneath`]), unless
    /// the configuration keeps the operation local as a write to the directory's path joined with
    /// `relative` (see [`Self::local_write`]). The `LD_PRELOAD` layer sends every operation
    /// relative to a remote directory to the remote, even in the `read` mode.
    ///
    /// A remote path that `feature.fs.prefetch` copied serves the prefetchable operations from the
    /// copy, as an absolute path does (see [`Self::classify`]), so that a write relative to the
    /// directory never reaches the remote either.
    pub(super) fn beneath(
        filter: &FileFilter,
        dir: Rc<Dummy>,
        relative: &[u8],
        access: Access,
        prefetched: &PrefetchedFiles,
    ) -> io::Result<Self> {
        let remote = RemotePath::beneath(dir.clone(), relative);
        let local = || {
            let mut local = dir.path().as_os_str().as_bytes().to_vec();
            local.push(b'/');
            local.extend_from_slice(relative);
            local
        };
        if let Some(local) = Self::local_write(filter, &remote.path, access, local)? {
            return Ok(local);
        }

        Ok(remote.resolve(access, prefetched))
    }

    /// Decides where an operation that follows the magic link of a file dummy, like
    /// `/proc/self/fd/<fd>`, leads. `path` is the remote path that the dummy's file was opened
    /// with.
    ///
    /// The operation reaches the remote file by that path, unless the configuration keeps the
    /// operation local as a write to the path (see [`Self::local_write`]), so that reopening a
    /// dummy for writing never changes the remote.
    pub(super) fn reopen(filter: &FileFilter, path: &Path, access: Access) -> io::Result<Self> {
        let raw = path.as_os_str().as_bytes();
        if let Some(local) = Self::local_write(filter, path, access, || raw.to_vec())? {
            return Ok(local);
        }

        Ok(Self::Remote(RemotePath::parse(raw)))
    }

    /// The local path that `local` returns, when the fs configuration keeps a write to the remote
    /// path `remote` local ([`FileFilter::route`]), as the `read` mode and the `read_only` patterns
    /// do. The supervisor then executes the operation on that path, as the kernel executes a write
    /// to the absolute path (see [`Self::classify`]).
    ///
    /// Returns [`None`] when the operation doesn't write, or when the write goes to the remote.
    fn local_write(
        filter: &FileFilter,
        remote: &Path,
        access: Access,
        local: impl FnOnce() -> Vec<u8>,
    ) -> io::Result<Option<Self>> {
        if !access.write {
            return Ok(None);
        }

        // The `LD_PRELOAD` layer decides on a path that isn't UTF-8 as on an empty one.
        match filter.route(remote.to_str().unwrap_or_default(), true, access.path_use) {
            Route::Remote => Ok(None),
            Route::NotFound => Err(io::Error::from(Errno::ENOENT)),
            Route::Local | Route::LocalReadOnly => Ok(Some(
                CString::new(local()).map_or(Self::Kernel, Self::Local),
            )),
        }
    }
}

/// Whether the path `raw` is `/etc/resolv.conf` after the lexical normalization of the remote
/// paths ([`RemotePath`]). The [module's docs](super) say why that matters.
pub(super) fn is_resolv_conf(raw: &[u8]) -> bool {
    // Every path syscall comes here, so the name rules out most paths without parsing them, which
    // allocates. A path that doesn't end with the name is a directory if it ends with a slash, `.`
    // or `..`, and another file otherwise.
    if !raw.starts_with(b"/") || !raw.ends_with(b"/resolv.conf") {
        return false;
    }

    let path = RemotePath::parse(raw);
    path.path.as_os_str().as_bytes() == RESOLV_CONF.as_bytes() && !path.must_be_dir()
}

/// A descriptor of the program that a magic link of `/proc` names.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProcFd<'a> {
    /// The process or thread whose descriptor table holds the descriptor, [`None`] for the
    /// trapped thread's own table (`self`, `thread-self` and `/dev/fd`).
    pub(super) task: Option<libc::pid_t>,

    pub(super) fd: RawFd,

    /// What follows the link in the path: nothing, or a slash and more.
    pub(super) rest: &'a [u8],
}

impl<'a> ProcFd<'a> {
    /// Parses a magic link that names a descriptor of the program, followed by anything:
    /// `/proc/<self|thread-self|pid>[/task/<tid>]/fd/<fd>` or `/dev/fd/<fd>`. Other spellings,
    /// like those with `//`, go to the kernel.
    pub(super) fn parse(raw: &'a [u8]) -> Option<Self> {
        let number = |digits: &[u8]| -> Option<i32> {
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(digits).ok()?.parse().ok()
        };

        // The first component, and the rest from the slash after it.
        fn component(path: &[u8]) -> (&[u8], &[u8]) {
            let end = path
                .iter()
                .position(|&byte| byte == b'/')
                .unwrap_or(path.len());

            path.split_at(end)
        }

        let (task, rest) = match raw.strip_prefix(b"/dev/fd/") {
            Some(rest) => (None, rest),
            None => {
                let (process, rest) = component(raw.strip_prefix(b"/proc/")?);
                let mut task = match process {
                    b"self" | b"thread-self" => None,
                    pid => Some(number(pid)?),
                };
                let mut rest = rest.strip_prefix(b"/")?;
                if let Some(after) = rest.strip_prefix(b"task/") {
                    let (tid, after) = component(after);
                    task = Some(number(tid)?);
                    rest = after.strip_prefix(b"/")?;
                }
                (task, rest.strip_prefix(b"fd/")?)
            }
        };

        let (fd, rest) = component(rest);

        Some(Self {
            task,
            fd: number(fd)?,
            rest,
        })
    }
}

/// The last component of a path, as the kernel distinguishes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Last {
    Normal,
    Dot,
    DotDot,
}

/// A remote path, with what the kernel would check while it walks the path.
///
/// The remote requests get the path as the program gave it, after `feature.fs.mapping`, with its
/// `.` and `..` (see [`Self::request`]), as the `LD_PRELOAD` layer sends it. So the remote
/// resolves a `..` after a symlink to a directory from the symlink's target, as the kernel does.
/// The exception is `rename`, which gets the lexically normalized path (see [`Self::path`]), as in
/// the `LD_PRELOAD` layer.
///
/// The supervisor checks the components itself too, because `rename`'s lexical path and the
/// requests, which don't get a trailing slash, would lose the kernel's checks. The component before
/// a `.` or `..` must be a directory (`/remote/file.txt/.` fails with `ENOTDIR`), and so must a
/// component with a trailing slash. A final `.` or `..` fails as in the kernel, for example
/// `rmdir("/remote/data/.")` with `EINVAL`.
#[derive(Debug, Clone)]
pub(super) struct RemotePath {
    /// The absolute, lexically normalized path, without `.`, `..` or a trailing slash, for example
    /// `/remote/data/file.txt`. The supervisor decides on this path whether `feature.fs.prefetch`
    /// copied the file, and `rename` sends it to the remote.
    pub(super) path: PathBuf,

    /// The absolute path that the remote requests get: the program's path, after
    /// `feature.fs.mapping`, with its `.` and `..` but without a trailing slash, which the
    /// supervisor checks itself. The requests that take a directory descriptor get the path
    /// relative to the remote directory instead (see [`Self::at`]).
    pub(super) request: PathBuf,

    /// The directories that the path walks through only to apply a `.` or `..` to them, as
    /// prefixes of [`Self::request`]. Each must be a directory, following symlinks (see
    /// [`Self::check_walk`]).
    pub(super) walked: Vec<PathBuf>,

    pub(super) last: Last,

    pub(super) trailing_slash: bool,

    /// The remote directory that the path is relative to (see [`Self::beneath`]).
    beneath: Option<Beneath>,
}

/// A path relative to the dummy of a remote directory (see [`RemotePath::beneath`]).
#[derive(Debug, Clone)]
struct Beneath {
    /// The dummy of the directory, which keeps the remote directory open while the requests use
    /// its descriptor.
    dir: Rc<Dummy>,

    /// [`RemotePath::request`], relative to the directory: the program's path, or `.` for the
    /// directory itself.
    path: PathBuf,

    /// [`RemotePath::walked`], relative to the directory.
    walked: Vec<PathBuf>,
}

/// A path as a remote request gets it: relative to the remote directory `dir`, when it has one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct At {
    /// The remote descriptor of the directory (see [`Dummy::remote_fd`]).
    pub(super) dir: Option<u64>,

    pub(super) path: PathBuf,
}

impl RemotePath {
    /// Normalizes `raw` lexically. A relative path keeps the `..` at its start, and is `.` when
    /// nothing else is left. Returns the path, the directories that it walks through only to apply
    /// a `.` or `..` to them, as prefixes of `raw` (see [`Self::request_path`]), and its last
    /// component.
    fn normalize(raw: &[u8], relative: bool) -> (PathBuf, Vec<PathBuf>, Last) {
        // The components of the normalized path, starting with the `..`s that a relative path
        // can't drop.
        let mut stack: Vec<&[u8]> = Vec::new();
        let mut walked: Vec<PathBuf> = Vec::new();
        let mut last = Last::Normal;
        let join = |stack: &[&[u8]]| {
            let mut path = Vec::new();
            for segment in stack {
                if !relative || !path.is_empty() {
                    path.push(b'/');
                }
                path.extend_from_slice(segment);
            }
            if path.is_empty() {
                path.push(if relative { b'.' } else { b'/' });
            }
            PathBuf::from(OsString::from_vec(path))
        };

        // The offset of each segment in `raw`, which the walked directories end before.
        let mut start = 0;
        for segment in raw.split(|&byte| byte == b'/') {
            let offset = start;
            start += segment.len() + 1;

            match segment {
                b"" => {}
                b"." | b".." => {
                    // A `.` or `..` requires the name before it to be a directory. What a `.` or
                    // `..` leads to is always a directory, and so are the root and the directory
                    // that a relative path starts from.
                    if last == Last::Normal && !stack.is_empty() {
                        walked.push(Self::request_path(
                            raw.get(..offset).unwrap_or_default(),
                            relative,
                        ));
                    }
                    if segment == b".." {
                        match stack.last() {
                            Some(&top) if top != b".." => {
                                stack.pop();
                            }
                            _ if relative => stack.push(b".."),
                            _ => {}
                        }
                        last = Last::DotDot;
                    } else {
                        last = Last::Dot;
                    }
                }
                name => {
                    stack.push(name);
                    last = Last::Normal;
                }
            }
        }

        (join(&stack), walked, last)
    }

    /// `raw` as the remote requests get it: without a trailing slash, which the supervisor checks
    /// itself, and `/` or `.` when nothing else is left.
    fn request_path(raw: &[u8], relative: bool) -> PathBuf {
        let end = raw
            .iter()
            .rposition(|&byte| byte != b'/')
            .map_or(0, |index| index + 1);
        let path = match raw.get(..end).unwrap_or_default() {
            b"" if relative => b".".as_slice(),
            b"" => b"/",
            path => path,
        };

        PathBuf::from(OsStr::from_bytes(path))
    }

    /// Parses an absolute path.
    pub(super) fn parse(raw: &[u8]) -> Self {
        let (path, walked, last) = Self::normalize(raw, false);

        Self {
            path,
            request: Self::request_path(raw, false),
            walked,
            last,
            trailing_slash: raw.len() > 1 && raw.ends_with(b"/"),
            beneath: None,
        }
    }

    /// Parses `relative`, a path relative to the remote directory `dir`.
    ///
    /// The requests that take a directory descriptor resolve the path from the remote directory,
    /// wherever it is now (see [`Self::at`]). The other requests get the path joined to the path
    /// that the directory had when it was opened, in [`Self::request`].
    pub(super) fn beneath(dir: Rc<Dummy>, relative: &[u8]) -> Self {
        let mut joined = dir.path().as_os_str().as_bytes().to_vec();
        if !relative.is_empty() {
            joined.push(b'/');
            joined.extend_from_slice(relative);
        }

        // The rest of a magic link, like `/proc/self/fd/<fd>/file`, starts with a slash, which the
        // requests that take the directory's descriptor must not get.
        let start = relative
            .iter()
            .position(|&byte| byte != b'/')
            .unwrap_or(relative.len());
        let relative = relative.get(start..).unwrap_or_default();
        let (_, walked, _) = Self::normalize(relative, true);
        let path = Self::request_path(relative, true);

        Self {
            beneath: Some(Beneath { dir, path, walked }),
            ..Self::parse(&joined)
        }
    }

    /// The path as the remote requests that take a directory descriptor get it.
    pub(super) fn at(&self) -> At {
        match &self.beneath {
            Some(beneath) => At {
                dir: Some(beneath.dir.remote_fd()),
                path: beneath.path.clone(),
            },
            None => At {
                dir: None,
                path: self.request.clone(),
            },
        }
    }

    /// [`Self::walked`], as the remote requests that take a directory descriptor get them.
    pub(super) fn walked_at(&self) -> impl Iterator<Item = At> + '_ {
        let (dir, walked) = match &self.beneath {
            Some(beneath) => (Some(beneath.dir.remote_fd()), &beneath.walked),
            None => (None, &self.walked),
        };

        walked.iter().map(move |path| At {
            dir,
            path: path.clone(),
        })
    }

    /// The components that the kernel walks through before the last one, as the remote requests
    /// that take a directory descriptor get them: [`Self::walked`], and the directories that lead
    /// to the path. The root, the directory that a relative path starts from, and its parents
    /// aren't components that the path names.
    pub(super) fn ancestors_at(&self) -> impl Iterator<Item = At> + '_ {
        let At { dir, path } = self.at();
        // `Path::ancestors` goes up from the path, so the directories are collected first, to list
        // them in the order of the walk.
        let leading = path
            .ancestors()
            .skip(1)
            .filter(|ancestor| ancestor.file_name().is_some())
            .map(|ancestor| At {
                dir,
                path: ancestor.to_owned(),
            })
            .collect_vec();

        self.walked_at().chain(leading.into_iter().rev()).unique()
    }

    /// The same path without the remote directory that it's relative to, for the requests that
    /// take no directory descriptor (see [`Self::beneath`]).
    pub(super) fn absolute(&self) -> Self {
        Self {
            beneath: None,
            ..self.clone()
        }
    }

    /// The same path as `rename` gets it: without the remote directory that it's relative to, and
    /// lexically normalized, as in the `LD_PRELOAD` layer (see [`Self::path`]).
    pub(super) fn lexical(&self) -> Self {
        Self {
            request: self.path.clone(),
            beneath: None,
            ..self.clone()
        }
    }

    /// Where an operation with `access` on the remote path goes: to the copy that
    /// `feature.fs.prefetch` made of the path for a [prefetchable](Access::prefetchable)
    /// operation, as the `LD_PRELOAD` layer does in its `prefetchable_path_check`, and to the
    /// remote otherwise (see [`Resolved::classify`]).
    fn resolve(self, access: Access, prefetched: &PrefetchedFiles) -> Resolved {
        let copy = access
            .prefetchable
            .then(|| prefetched.local_copy(&self.path))
            .flatten();
        let Some(copy) = copy else {
            return Resolved::Remote(self);
        };

        // The normalization dropped the trailing slash, or the final `.` or `..`, which make the
        // kernel require a directory.
        let mut copy = copy.into_os_string().into_vec();
        if self.must_be_dir() {
            copy.push(b'/');
        }

        CString::new(copy).map_or(Resolved::Kernel, Resolved::Local)
    }

    /// Whether the path is the root, which can't be removed or renamed.
    pub(super) fn is_root(&self) -> bool {
        self.path.as_os_str().as_bytes() == b"/"
    }

    /// Whether the final component must be a directory: it has a trailing slash, or it's `.` or
    /// `..`.
    pub(super) fn must_be_dir(&self) -> bool {
        self.trailing_slash || self.last != Last::Normal
    }

    /// Whether the final component names an entry that can be created, removed or renamed.
    pub(super) fn is_entry(&self) -> bool {
        self.last == Last::Normal && !self.is_root()
    }
}

/// Points `/proc/self` and `/proc/thread-self` at the trapped thread in a local path that the
/// supervisor executes (see [`Resolved::classify`]). Returns [`None`] when the path starts with
/// neither.
///
/// `task` returns the tgid and the tid of the trapped thread. A bare `/proc/self` is a symlink, so
/// it stays as it is for an operation that doesn't follow symlinks, and `readlink` of it returns
/// the supervisor's pid.
///
/// The other ways to reach `/proc/self` (`/dev/fd`, `/dev/stdin`, `/proc/mounts`, ...) are
/// symlinks that the kernel resolves, so they still lead to the supervisor.
pub(super) fn proc_self(
    path: &[u8],
    follow: bool,
    task: impl FnOnce() -> (libc::pid_t, libc::pid_t),
) -> Option<Vec<u8>> {
    let strip = |prefix: &[u8]| {
        path.strip_prefix(prefix)
            .filter(|rest| rest.first().is_none_or(|&byte| byte == b'/'))
            .filter(|rest| follow || !rest.is_empty())
    };
    let (replacement, rest) = if let Some(rest) = strip(b"/proc/self") {
        let (tgid, _) = task();
        (format!("/proc/{tgid}"), rest)
    } else {
        let rest = strip(b"/proc/thread-self")?;
        let (tgid, tid) = task();
        (format!("/proc/{tgid}/task/{tid}"), rest)
    };

    let mut rewritten = replacement.into_bytes();
    rewritten.extend_from_slice(rest);

    Some(rewritten)
}
