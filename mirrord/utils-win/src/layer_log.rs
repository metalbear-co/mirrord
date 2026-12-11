//! The Windows layer's log file: whose it is, what it is called, and the one place the layer
//! writes its output.
//!
//! The Windows layer never writes to its process's standard handles. Its setup runs inside
//! `DllMain`, while the process that created it waits inside `CreateProcess` for the load to
//! finish. A parent that reads the child's piped stderr only once `CreateProcess` returns would
//! leave a write there blocked on a full pipe, until mirrord's injection timeout. So every line
//! the layer has for anyone (trace events, notices for the user, panic messages, crash stubs) goes
//! to this file, and the CLI shows the user what they asked to see. See #5494.
//!
//! - [`LaunchIdentity`]: the session and the launch a process belongs to. Whoever creates the
//!   process assigns them before the layer loads, and passes them in its environment.
//! - [`LogName`]: the file's name, built from the identity, and parsed back by readers.
//! - [`create`]: makes a new file, exclusively, so no two processes share or truncate one.
//! - [`install`] and [`write`]: the process-wide sink. It is allocation-free, so the crash handler
//!   can use it too, and it keeps lines in a bounded in-memory ring when no file could be made.

use std::{
    cell::UnsafeCell,
    fmt,
    fs::{File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use winapi::{
    shared::minwindef::FILETIME,
    um::{
        minwinbase::SYSTEMTIME, processthreadsapi::GetCurrentThreadId,
        sysinfoapi::GetSystemTimePreciseAsFileTime, timezoneapi::FileTimeToSystemTime,
    },
};

use crate::{
    diagnostics::monitor::{LOG_PREFIX, stem_name},
    fixed_buf::FixedBuf,
    process::{ProcessState, process_state_since},
};

/// The session a process belongs to, set by the CLI and inherited by every process of the
/// session.
pub const MIRRORD_LAYER_SESSION_ID: &str = "MIRRORD_LAYER_SESSION_ID";

/// The launch that created a process, set by the launcher in that one process's environment.
pub const MIRRORD_LAYER_LAUNCH_ID: &str = "MIRRORD_LAYER_LAUNCH_ID";

/// The marker in a layer log's name that stands for an identity part nobody assigned.
const UNASSIGNED: &str = "none";

/// Parses the 16 hexadecimal digits [`SessionId`] and [`LaunchId`] are written as.
fn parse_id(text: &str) -> Option<u64> {
    (text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| u64::from_str_radix(text, 16).ok())
        .flatten()
}

/// One mirrord session: the processes one `mirrord exec`, or one IDE run, starts, and all their
/// descendants. Concurrent sessions may share a log folder; their files differ by this id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

impl SessionId {
    /// A fresh, random session id.
    pub fn generate() -> Self {
        Self(rand::random())
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:016x}", self.0)
    }
}

impl FromStr for SessionId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_id(text).map(Self).ok_or(InvalidId)
    }
}

/// One process creation by a mirrord launcher (`mirrord exec`, `pitm`, or the layer's
/// `CreateProcess` hook). Unlike a pid, it is known before the process exists, and never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, bincode::Encode, bincode::Decode)]
pub struct LaunchId(u64);

impl LaunchId {
    /// A fresh, random launch id.
    ///
    /// Not for `DllMain`: the random source may load a module. A process that finds no launch id
    /// in its environment goes without one rather than making one up (see [`LaunchIdentity`]).
    pub fn generate() -> Self {
        Self(rand::random())
    }
}

impl fmt::Display for LaunchId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:016x}", self.0)
    }
}

impl FromStr for LaunchId {
    type Err = InvalidId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        parse_id(text).map(Self).ok_or(InvalidId)
    }
}

/// A session or launch id that is not 16 hexadecimal digits.
#[derive(Debug, thiserror::Error)]
#[error("a session or launch id is 16 hexadecimal digits")]
pub struct InvalidId;

/// Which session a process belongs to, and which launch created it.
///
/// Its creator assigns both before the layer loads, so they are known to the creator, the layer and
/// the CLI alike, whatever the process does later. The CLI reads only its own session's layer logs
/// by the session id. A launcher can match what it hears about a process it created by the launch
/// id.
///
/// Either part is missing for a process no mirrord launcher created, such as one `mirrord attach`
/// loads the layer into, or one started outside a session. Its log name says `none` there; the
/// pid in the name still keeps it unique.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaunchIdentity {
    /// The session, from [`MIRRORD_LAYER_SESSION_ID`].
    pub session: Option<SessionId>,
    /// The launch, from [`MIRRORD_LAYER_LAUNCH_ID`].
    pub launch: Option<LaunchId>,
}

impl LaunchIdentity {
    /// This process's identity, as its creator set it in the environment.
    ///
    /// Safe in `DllMain`: it only reads two variables. A value that does not parse counts as
    /// missing.
    pub fn from_env() -> Self {
        Self::from_values(
            std::env::var(MIRRORD_LAYER_SESSION_ID).ok().as_deref(),
            std::env::var(MIRRORD_LAYER_LAUNCH_ID).ok().as_deref(),
        )
    }

    /// The identity two environment values give.
    pub fn from_values(session: Option<&str>, launch: Option<&str>) -> Self {
        Self {
            session: session.and_then(|session| session.parse().ok()),
            launch: launch.and_then(|launch| launch.parse().ok()),
        }
    }
}

/// A layer log file's name, and what it says about whose log it is.
///
/// `mirrord-layer_<timestamp>_<process>_pid<pid>_s<session>_l<launch>`, for example
/// `mirrord-layer_20261210_120000_python_pid4242_s00000000075bcd15_l0000000000003039`. The
/// prefix is what the crash monitor and the IDE extensions look for. The process name is
/// sanitized and bounded the way crash files are (see `monitor::stem_name`), so every name stays
/// well within the monitor's 255-character limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogName {
    /// `%Y%m%d_%H%M%S`, local time, when the file was created.
    pub timestamp: String,
    /// The sanitized, bounded process name.
    pub process: String,
    pub pid: u32,
    pub identity: LaunchIdentity,
}

impl LogName {
    /// The name for this process's log, created now.
    pub fn for_this_process(identity: LaunchIdentity) -> Self {
        Self {
            timestamp: crate::diagnostics::timestamp(),
            process: stem_name(&crate::process::get_current_process_name()),
            pid: std::process::id(),
            identity,
        }
    }

    /// Reads a file name back, when it is a layer log's name of this shape.
    ///
    /// The process name can hold underscores, so the name is read from both ends: the timestamp
    /// after the prefix, and the ids and the pid from the end.
    pub fn parse(name: &str) -> Option<Self> {
        let rest = name.strip_prefix(LOG_PREFIX)?;
        let timestamp = rest.get(..TIMESTAMP_LEN)?;
        let rest = rest.get(TIMESTAMP_LEN..)?.strip_prefix('_')?;

        let (rest, launch) = rest.rsplit_once("_l")?;
        let (rest, session) = rest.rsplit_once("_s")?;
        let (process, pid) = rest.rsplit_once("_pid")?;

        Some(Self {
            timestamp: timestamp.to_owned(),
            process: process.to_owned(),
            pid: pid.parse().ok()?,
            identity: LaunchIdentity {
                session: name_part(session)?.map(SessionId),
                launch: name_part(launch)?.map(LaunchId),
            },
        })
    }
}

/// Reads an id from a [`LogName`]: `Some(None)` for `none`, `None` for anything that is neither
/// an id nor `none`, so is not a name this module built.
fn name_part(text: &str) -> Option<Option<u64>> {
    if text == UNASSIGNED {
        Some(None)
    } else {
        parse_id(text).map(Some)
    }
}

/// The folder a layer logs to when its process has no `MIRRORD_LAYER_LOG_PATH`: started outside a
/// session, or by an IDE that set none.
pub fn unsessioned_directory() -> PathBuf {
    std::env::temp_dir().join("mirrord").join("unsessioned")
}

/// How long a layer log stays in [`unsessioned_directory`] after it was last written.
pub const UNSESSIONED_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Removes the layer logs in `directory` last written more than `retention` ago.
///
/// No session's cleanup covers [`unsessioned_directory`]: its processes run outside any session,
/// such as an IDE's, which sets no log folder. So every launching CLI prunes it as it starts, and
/// it holds about the last week of logs. Only files named like a layer log are touched.
///
/// # Returns
///
/// How many logs were removed.
pub fn prune_old_logs(directory: &Path, retention: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let now = SystemTime::now();
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| LogName::parse(name).is_some())
        })
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > retention)
        })
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

/// Prunes [`unsessioned_directory`] to [`UNSESSIONED_RETENTION`], see [`prune_old_logs`]. For each
/// CLI command that launches or loads a layer.
pub fn prune_unsessioned() -> usize {
    prune_old_logs(&unsessioned_directory(), UNSESSIONED_RETENTION)
}

/// The length of the `%Y%m%d_%H%M%S` timestamp in a [`LogName`].
const TIMESTAMP_LEN: usize = "20261210_120000".len();

impl fmt::Display for LogName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let LaunchIdentity { session, launch } = self.identity;
        write!(
            formatter,
            "{LOG_PREFIX}{}_{}_pid{}_s",
            self.timestamp, self.process, self.pid
        )?;
        match session {
            Some(session) => write!(formatter, "{session}")?,
            None => formatter.write_str(UNASSIGNED)?,
        }
        formatter.write_str("_l")?;
        match launch {
            Some(launch) => write!(formatter, "{launch}"),
            None => formatter.write_str(UNASSIGNED),
        }
    }
}

/// Creates the log file `name` in `directory`, which is created too when missing.
///
/// The file must not exist yet. A name that is taken is an error, never a reason to overwrite:
/// it would be another process's log.
///
/// # Returns
///
/// The file, open for writing, and its full path.
pub fn create(directory: &Path, name: &LogName) -> io::Result<(File, PathBuf)> {
    if directory.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log directory path is empty",
        ));
    }
    std::fs::create_dir_all(directory)?;

    let path = directory.join(name.to_string());
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((file, path))
}

/// Which of a layer log's lines the CLI may show the user.
///
/// Decided by the layer when it creates the file, from the environment the user gave it, and
/// written as the file's first line (see [`write_header`]), so the CLI never has to guess.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relay {
    /// Notices only: `MIRRORD_LOG` was not set, so the trace events are for the file alone.
    Notices,
    /// Every line: the user asked for them with `MIRRORD_LOG`.
    Everything,
}

impl Relay {
    fn as_str(self) -> &'static str {
        match self {
            Self::Notices => "notices",
            Self::Everything => "everything",
        }
    }
}

/// The level column of a notice, where a trace event has ` INFO`, `DEBUG` and so on.
pub const NOTICE_LEVEL: &str = "NOTICE";

/// The level column of a log's first line, see [`write_header`].
pub const HEADER_LEVEL: &str = "HEADER";

/// The log file this process writes to, once [`install`] has set it.
static FILE: OnceLock<File> = OnceLock::new();

/// Writes that did not reach the file, since the process started.
static FAILED_WRITES: AtomicU64 = AtomicU64::new(0);

/// Failed writes not yet reported in the file, see [`report_failed_writes`].
static UNREPORTED_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Makes `file` this process's layer log, for the rest of its life.
///
/// The file is never closed, so the crash handler can always write to it.
///
/// # Returns
///
/// `false` when a log was already installed; `file` is then dropped.
pub fn install(file: File) -> bool {
    FILE.set(file).is_ok()
}

/// Whether this process writes to a log file, rather than only to the in-memory ring.
pub fn has_file() -> bool {
    FILE.get().is_some()
}

/// Writes that did not reach the log file since the process started. Their bytes went to the
/// in-memory ring instead.
pub fn failed_writes() -> u64 {
    FAILED_WRITES.load(Ordering::Relaxed)
}

/// Writes `bytes`, one or more whole lines, to this process's layer log.
///
/// Allocation-free and lock-free, so the crash handler and every hook can call it. Without a log
/// file, or when the write fails, the bytes go to the in-memory ring instead, and a failure is
/// counted and reported in the file once a write succeeds again.
pub fn write(bytes: &[u8]) {
    let Some(mut file) = FILE.get() else {
        RING.push(bytes);
        return;
    };

    if file.write_all(bytes).is_ok() {
        report_failed_writes(file);
    } else {
        FAILED_WRITES.fetch_add(1, Ordering::Relaxed);
        UNREPORTED_FAILURES.fetch_add(1, Ordering::Relaxed);
        RING.push(bytes);
    }
}

/// Writes a notice about the writes that failed since the last report, if any did.
fn report_failed_writes(mut file: &File) {
    let failed = UNREPORTED_FAILURES.swap(0, Ordering::Relaxed);
    if failed == 0 {
        return;
    }

    let mut storage = [0u8; 256];
    let mut line = FixedBuf::new(&mut storage);
    let _ = format_notice(
        &mut line,
        format_args!(
            "{failed} earlier writes to this layer log failed; their lines are in this process's \
             memory only"
        ),
    );
    if file.write_all(line.filled()).is_err() {
        UNREPORTED_FAILURES.fetch_add(failed, Ordering::Relaxed);
    }
}

/// Formats a notice line: a line for the user, which the CLI always shows.
///
/// It has the same leading columns as the layer's trace events, the thread id and a UTC timestamp,
/// so the file reads in one shape and the CLI can show each line with its original time.
/// Allocation-free when `out` is.
pub fn format_notice(out: &mut impl fmt::Write, message: fmt::Arguments<'_>) -> fmt::Result {
    line_start(out, NOTICE_LEVEL)?;
    writeln!(out, "{message}")
}

/// Writes a notice (see [`format_notice`]) to this process's layer log. Allocation-free; a notice
/// longer than 4 KiB is cut short.
pub fn write_notice(message: fmt::Arguments<'_>) {
    let mut storage = [0u8; 4096];
    let mut line = FixedBuf::new(&mut storage);
    if format_notice(&mut line, message).is_err() {
        // Cut short: end the line anyway, so the next one starts on its own.
        let filled = line.filled().len();
        let _ = storage
            .get_mut(filled.saturating_sub(1))
            .map(|last| *last = b'\n');
        write(storage.get(..filled).unwrap_or_default());
        return;
    }
    write(line.filled());
}

/// Writes the log's first line, which says which of its lines the CLI may show (see [`Relay`]).
pub fn write_header(relay: Relay) {
    let mut storage = [0u8; 128];
    let mut line = FixedBuf::new(&mut storage);
    if format_header(&mut line, relay).is_ok() {
        write(line.filled());
    }
}

/// Formats the header line [`write_header`] writes, which [`Relay::from_header`] reads back.
pub fn format_header(out: &mut impl fmt::Write, relay: Relay) -> fmt::Result {
    line_start(out, HEADER_LEVEL)?;
    writeln!(out, "{HEADER_TEXT}{}", relay.as_str())
}

/// The columns every line of a layer log starts with: the OS thread id, the UTC time with
/// microseconds, and the level, as `tid( 1234) 2026-12-10T12:00:00.123456Z NOTICE `.
fn line_start(out: &mut impl fmt::Write, level: &str) -> fmt::Result {
    write!(out, "tid({:>5}) ", unsafe { GetCurrentThreadId() })?;
    write_utc_now(out)?;
    write!(out, " {level} ")
}

/// Writes the current UTC time the way `tracing-subscriber`'s default timer does, without
/// allocating.
fn write_utc_now(out: &mut impl fmt::Write) -> fmt::Result {
    let mut now = FILETIME::default();
    let mut time = SYSTEMTIME::default();
    unsafe { GetSystemTimePreciseAsFileTime(&mut now) };
    if unsafe { FileTimeToSystemTime(&now, &mut time) } == 0 {
        return out.write_str("????-??-??T??:??:??.??????Z");
    }

    // A `FILETIME` counts 100-nanosecond intervals.
    let ticks = (u64::from(now.dwHighDateTime) << 32) | u64::from(now.dwLowDateTime);
    let micros = (ticks / 10) % 1_000_000;
    write!(
        out,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{micros:06}Z",
        time.wYear, time.wMonth, time.wDay, time.wHour, time.wMinute, time.wSecond
    )
}

/// How much of a log the in-memory ring keeps.
const RING_CAPACITY: usize = 64 * 1024;

/// Where lines go when they cannot go to a file: no folder was writable, or a write failed.
///
/// The one loss this design accepts: it dies with the process. A full-memory crash dump holds it,
/// as the static `RING`.
static RING: Ring = Ring::new();

/// A fixed buffer that keeps the latest [`RING_CAPACITY`] bytes written to it.
struct Ring {
    /// Taken while a writer copies in. A writer that finds it taken drops its line rather than
    /// wait: it may be the crash handler, on the thread that holds it.
    busy: AtomicBool,
    /// Lines dropped because the ring was busy.
    dropped: AtomicU64,
    state: UnsafeCell<RingState>,
}

struct RingState {
    bytes: [u8; RING_CAPACITY],
    /// Every byte ever pushed. The next one goes at this modulo [`RING_CAPACITY`], and once it
    /// reaches the capacity the ring has gone round, so its oldest byte is there.
    written: u64,
}

impl RingState {
    /// Where the next byte goes, which is also the oldest once the ring has gone round.
    fn next(&self) -> usize {
        (self.written % RING_CAPACITY as u64) as usize
    }
}

// SAFETY: `state` is touched only by the writer that set `busy`.
unsafe impl Sync for Ring {}

impl Ring {
    const fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            state: UnsafeCell::new(RingState {
                bytes: [0; RING_CAPACITY],
                written: 0,
            }),
        }
    }

    /// Runs `action` on the state, unless another writer holds it.
    fn with_state<R>(&self, action: impl FnOnce(&mut RingState) -> R) -> Option<R> {
        if self.busy.swap(true, Ordering::Acquire) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // SAFETY: `busy` was clear and is now ours, so no one else touches the state.
        let result = action(unsafe { &mut *self.state.get() });
        self.busy.store(false, Ordering::Release);
        Some(result)
    }

    fn push(&self, bytes: &[u8]) {
        self.with_state(|state| {
            for &byte in bytes {
                let next = state.next();
                if let Some(slot) = state.bytes.get_mut(next) {
                    *slot = byte;
                }
                state.written += 1;
            }
        });
    }

    /// The bytes held, oldest first.
    fn contents(&self) -> Vec<u8> {
        self.with_state(|state| {
            let (older, newer) = state.bytes.split_at(state.next());
            if state.written >= RING_CAPACITY as u64 {
                [newer, older].concat()
            } else {
                older.to_vec()
            }
        })
        .unwrap_or_default()
    }
}

/// What the in-memory ring holds, oldest first: every line that did not reach a log file.
pub fn ring_contents() -> Vec<u8> {
    RING.contents()
}

/// What a layer log's header line says after its level column, before the [`Relay`] value.
const HEADER_TEXT: &str = "mirrord layer log, relay=";

impl Relay {
    /// Reads the value [`write_header`] wrote, from the header line's message.
    pub fn from_header(message: &str) -> Option<Self> {
        match message.strip_prefix(HEADER_TEXT)? {
            "notices" => Some(Self::Notices),
            "everything" => Some(Self::Everything),
            _ => None,
        }
    }
}

/// One layer log line, read back into its columns: `tid( 1234) <time> <level> <message>`.
///
/// Trace events, notices and the header all share these columns (see [`format_notice`]). A line
/// that doesn't start with them continues the line before it: an event whose own text held a
/// line break.
#[derive(Debug, PartialEq, Eq)]
pub struct LogLine<'a> {
    /// The line from its time on, as written: what the CLI shows the user.
    pub text: &'a str,
    /// The UTC time it was written, as `2026-12-10T12:00:00.123456Z`.
    pub time: &'a str,
    /// ` INFO`, `DEBUG` and the rest, or [`NOTICE_LEVEL`], or [`HEADER_LEVEL`], trimmed.
    pub level: &'a str,
    pub message: &'a str,
}

impl<'a> LogLine<'a> {
    pub fn parse(line: &'a str) -> Option<Self> {
        let rest = line.strip_prefix("tid(")?;
        let (_, text) = rest.split_once(") ")?;
        let (time, rest) = text.split_once(' ')?;
        let rest = rest.trim_start();
        let (level, message) = rest.split_once(' ').unwrap_or((rest, ""));
        Some(Self {
            text,
            time,
            level,
            message,
        })
    }
}

/// The marker a relay keeps in a log folder while it may still read its session's logs, and
/// removes once it has drained them. The crash monitor removes a session's folder only once no
/// marker is left (see `diagnostics::monitor`).
pub fn relay_marker_name(session: SessionId) -> String {
    format!("{RELAY_MARKER_PREFIX}{session}{RELAY_MARKER_SUFFIX}")
}

const RELAY_MARKER_PREFIX: &str = "mirrord-relay_";
const RELAY_MARKER_SUFFIX: &str = ".running";

/// Whether a relay is still reading layer logs in `directory`, by its marker.
pub fn relay_running(directory: &Path) -> bool {
    std::fs::read_dir(directory).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| is_relay_marker(&entry.file_name()))
    })
}

fn is_relay_marker(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.starts_with(RELAY_MARKER_PREFIX) && name.ends_with(RELAY_MARKER_SUFFIX)
    })
}

/// Creates the marker of a relay of `session` in `directory`, with this process as its owner.
///
/// The marker holds its owner's pid and process creation time, so [`sweep_stale_relay_markers`]
/// can tell a marker whose relay died with its CLI, as when an IDE stops a run by killing the
/// process tree, from a live one.
///
/// # Returns
///
/// The marker's path, for the relay to remove once it has drained.
pub fn create_relay_marker(directory: &Path, session: SessionId) -> io::Result<PathBuf> {
    std::fs::create_dir_all(directory)?;
    let path = directory.join(relay_marker_name(session));
    // Without its own creation time, the owner counts as running for as long as its pid does.
    let started = crate::process::current_process_started_at().unwrap_or(u64::MAX);
    std::fs::write(&path, format!("{} {started}\n", std::process::id()))?;
    Ok(path)
}

/// How old a marker that names no owner, as builds before owners were recorded wrote, must be to
/// count as stale.
const OWNERLESS_MARKER_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Removes the relay markers in `directory` whose relay can no longer remove them itself: their
/// owner has exited, or a marker that names no owner is over a day old. A live relay's marker is
/// never touched.
///
/// A relay calls it before it creates its own marker, so a folder that a killed CLI left a marker
/// in heals on the next run.
///
/// # Returns
///
/// How many markers were removed.
pub fn sweep_stale_relay_markers(directory: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| is_relay_marker(&entry.file_name()))
        .filter(|entry| relay_marker_is_stale(&entry.path()))
        .filter(|entry| std::fs::remove_file(entry.path()).is_ok())
        .count()
}

/// Whether the relay that created the marker at `path` is gone, see
/// [`sweep_stale_relay_markers`].
fn relay_marker_is_stale(path: &Path) -> bool {
    let owner = std::fs::read_to_string(path).ok().and_then(|text| {
        let (pid, started) = text.trim().split_once(' ')?;
        Some((pid.parse::<u32>().ok()?, started.parse::<u64>().ok()?))
    });

    match owner {
        Some((pid, started)) => process_state_since(pid, started) == ProcessState::Exited,
        None => std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > OWNERLESS_MARKER_AGE),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::diagnostics::monitor::{MAX_FILE_NAME_LEN, is_log_name};

    fn identity(session: Option<u64>, launch: Option<u64>) -> LaunchIdentity {
        LaunchIdentity {
            session: session.map(SessionId),
            launch: launch.map(LaunchId),
        }
    }

    /// Readers find a log's process, pid and identity in its name, whichever parts were assigned,
    /// and whatever underscores the process name holds.
    #[rstest]
    #[case::assigned_by_a_launcher(identity(Some(0x075b_cd15), Some(0x3039)))]
    #[case::outside_any_session(identity(None, None))]
    #[case::attached_to(identity(Some(1), None))]
    fn a_log_name_reads_back_as_built(#[case] identity: LaunchIdentity) {
        let name = LogName {
            timestamp: "20261210_120000".to_owned(),
            process: "my_app_s1_l2_pid3".to_owned(),
            pid: 4242,
            identity,
        };

        let text = name.to_string();

        assert_eq!(LogName::parse(&text), Some(name), "{text}");
        assert!(is_log_name(&text), "the crash monitor opens {text}");
    }

    /// The longest name this module builds still fits the monitor's limit, so a process with a
    /// very long name still has its log bundled.
    #[test]
    fn the_longest_log_name_fits_the_monitors_limit() {
        let name = LogName {
            timestamp: crate::diagnostics::timestamp(),
            process: stem_name(&"p".repeat(1000)),
            pid: u32::MAX,
            identity: identity(Some(u64::MAX), Some(u64::MAX)),
        }
        .to_string();

        assert!(
            name.len() <= MAX_FILE_NAME_LEN,
            "{} characters: {name}",
            name.len()
        );
    }

    /// A name that is not a layer log's, or that a reader would misread, is refused rather than
    /// read as somebody's log.
    #[rstest]
    #[case::another_prefix("mirrord-crash_20261210_120000_app_pid1_snone_lnone")]
    #[case::the_name_before_ids_existed("mirrord-layer_20261210_120000_app_pid1")]
    #[case::a_short_id("mirrord-layer_20261210_120000_app_pid1_s1234_lnone")]
    fn a_foreign_name_is_not_read_as_a_log(#[case] name: &str) {
        assert_eq!(LogName::parse(name), None);
    }

    /// A taken name fails to create rather than truncate the file that has it: two processes
    /// with the same name must not wipe each other's log.
    #[test]
    fn creating_a_taken_log_name_keeps_the_first_file() {
        let directory = tempfile::tempdir().expect("temp dir");
        let name = LogName::for_this_process(identity(Some(1), Some(2)));
        let (mut first, path) = create(directory.path(), &name).expect("the first file");
        first.write_all(b"first\n").expect("write");

        let second = create(directory.path(), &name);

        assert_eq!(
            second.map(|_| ()).map_err(|error| error.kind()),
            Err(io::ErrorKind::AlreadyExists)
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            "first\n",
            "the first process's log is untouched"
        );
    }

    /// What the layer writes reads back into its columns, the way the CLI's relay reads it.
    #[rstest]
    // A notice: shown to the user whatever `MIRRORD_LOG` says.
    #[case::notice(Line::Notice, NOTICE_LEVEL, "the port warning")]
    // The header: which lines the relay may show.
    #[case::header(Line::Header, HEADER_LEVEL, "mirrord layer log, relay=everything")]
    fn a_written_line_reads_back_into_its_columns(
        #[case] kind: Line,
        #[case] level: &str,
        #[case] message: &str,
    ) {
        let mut text = String::new();
        match kind {
            Line::Notice => format_notice(&mut text, format_args!("{message}")),
            Line::Header => format_header(&mut text, Relay::Everything),
        }
        .expect("format a line");

        let line = LogLine::parse(text.trim_end()).expect("a layer log line");

        assert_eq!((line.level, line.message), (level, message), "{text}");
        assert!(line.time.ends_with('Z'), "a UTC time: {}", line.time);
    }

    /// The header reads back into the relay value it was written with.
    #[rstest]
    #[case::notices(Relay::Notices)]
    #[case::everything(Relay::Everything)]
    fn a_header_reads_back_as_written(#[case] relay: Relay) {
        let mut text = String::new();
        format_header(&mut text, relay).expect("format the header");
        let line = LogLine::parse(text.trim_end()).expect("a layer log line");

        assert_eq!(Relay::from_header(line.message), Some(relay));
    }

    /// A line the layer writes: a notice, or the header.
    #[derive(Clone, Copy, Debug)]
    enum Line {
        Notice,
        Header,
    }

    /// The unsessioned folder keeps a week of logs: an older layer log goes, a recent one and any
    /// file that isn't a layer log stay.
    #[test]
    fn logs_past_retention_are_pruned_and_the_rest_stay() {
        let directory = tempfile::tempdir().expect("temp dir");
        let make = |name: &str, age: Duration| {
            let file = File::create(directory.path().join(name)).expect("create");
            file.set_modified(SystemTime::now() - age)
                .expect("set its age");
            name.to_owned()
        };
        let week = Duration::from_secs(7 * 24 * 60 * 60);
        let day = Duration::from_secs(24 * 60 * 60);
        let old_log = make(
            "mirrord-layer_20261201_120000_app_pid1_snone_lnone",
            week + day,
        );
        let new_log = make("mirrord-layer_20261210_120000_app_pid2_snone_lnone", day);
        let other = make("notes.txt", week + day);

        let removed = prune_old_logs(directory.path(), week);

        let left = |name: &str| directory.path().join(name).exists();
        assert_eq!(removed, 1);
        assert!(!left(&old_log), "a log past retention is removed");
        assert!(left(&new_log), "a recent log stays");
        assert!(left(&other), "a file that isn't a layer log stays");
    }

    /// The pid of a process that ran and has exited: a copy of this test binary that only lists
    /// its tests.
    #[allow(
        clippy::disallowed_methods,
        reason = "a full path to an .exe, which needs no shim lookup"
    )]
    fn an_exited_pid() -> u32 {
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("start a short process");
        child.wait().expect("it exits");
        child.id()
    }

    /// A relay marker whose CLI was killed, as an IDE's Stop kills a run's process tree, is swept
    /// by the next relay in the folder, and so is an ownerless one from an older build once it's a
    /// day old. A live relay's marker, and a recent ownerless one, stay.
    #[test]
    fn stale_relay_markers_are_swept_and_live_ones_stay() {
        let directory = tempfile::tempdir().expect("temp dir");
        let live =
            create_relay_marker(directory.path(), SessionId(1)).expect("this relay's marker");
        let dead_owner = directory.path().join(relay_marker_name(SessionId(2)));
        std::fs::write(&dead_owner, format!("{} 0\n", an_exited_pid())).expect("write");
        let old_ownerless = directory.path().join(relay_marker_name(SessionId(3)));
        File::create(&old_ownerless)
            .and_then(|file| {
                file.set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60))
            })
            .expect("an old, empty marker");
        let new_ownerless = directory.path().join(relay_marker_name(SessionId(4)));
        File::create(&new_ownerless).expect("a recent, empty marker");

        let swept = sweep_stale_relay_markers(directory.path());

        assert_eq!(swept, 2);
        assert!(!dead_owner.exists(), "a marker whose owner exited is swept");
        assert!(
            !old_ownerless.exists(),
            "an ownerless marker over a day old is swept"
        );
        assert!(live.exists(), "a live relay's marker stays");
        assert!(new_ownerless.exists(), "a recent ownerless marker stays");
    }

    /// The ring keeps the newest bytes once it has gone round, oldest first.
    #[test]
    fn the_ring_keeps_the_newest_bytes() {
        let ring = Box::new(Ring::new());
        ring.push(&[b'a'; RING_CAPACITY]);
        ring.push(b"tail");

        let contents = ring.contents();

        assert_eq!(contents.len(), RING_CAPACITY);
        assert!(contents.ends_with(b"aatail"), "the newest bytes come last");
    }
}
