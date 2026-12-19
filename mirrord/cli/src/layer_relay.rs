//! Shows the user the Windows layer's lines.
//!
//! The Windows layer never writes to its process's stdout or stderr (see `mirrord_utils_win::layer_log`):
//! each hooked process writes its own log file. This module is the other half. A thread in the
//! launching CLI (`mirrord exec`, `mirrord pitm`) follows the session's log files and passes their
//! lines on to the CLI's stderr: notices always, and every other line only from a file whose layer
//! had `MIRRORD_LOG` set. Each line is shown as the layer wrote it, from its time on, behind the
//! process's name and pid.
//!
//! Under `mirrord up` each service is a `mirrord exec`, so its lines reach `up` once, through that
//! service's stderr, like the rest of its output, and before its final error line.
//!
//! At the end the relay drains: it reads every file to its end, within a deadline, and removes its
//! marker from the folder. The crash monitor removes a session's folder only once no marker is
//! left, so no line is deleted before it was shown.
//!
//! It is a `std` thread, not a task: on Windows `mirrord exec` blocks its runtime's only thread
//! while it waits for the program to exit. See #5503.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, Read, Write},
    os::windows::fs::MetadataExt,
    path::PathBuf,
    sync::mpsc::{self, RecvTimeoutError},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use mirrord_layer_lib::{
    logging::MIRRORD_LAYER_LOG_PATH, process::windows::environment::WindowsEnv,
};
use mirrord_utils_win::{
    layer_log::{
        HEADER_LEVEL, LogLine, LogName, MIRRORD_LAYER_SESSION_ID, NOTICE_LEVEL, Relay, SessionId,
        create_relay_marker, sweep_stale_relay_markers, unsessioned_directory,
    },
    process::{ProcessState, process_state_since},
};

/// How often the relay looks for new lines while the program runs.
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long the final drain may take, once the program has exited.
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// The most one pass reads from one file, so one chatty process does not hold up the others.
const MAX_BYTES_PER_PASS: u64 = 256 * 1024;

/// How often the relay asks whether the process of a log with nothing new has exited.
const EXIT_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// One log being followed: its own handle, so its own position, and the end of a line not
/// written yet.
struct Tail {
    file: File,
    /// Bytes read after the last newline: a line still being written, or a character cut in half.
    pending: Vec<u8>,
    /// Which lines the user may see, from the file's header. Notices only until it's read.
    relay: Relay,
    /// Whether the last line was shown, for a line that continues it.
    last: Shown,
    process: String,
    pid: u32,
    /// When the file was created, as `FILETIME` ticks: a time its process was running, which tells
    /// it from a later process under the same pid.
    created: Option<u64>,
    /// When the relay last asked whether the process has exited.
    checked: Option<Instant>,
}

/// Whether a line was passed on to the user.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shown {
    Yes,
    No,
}

/// The session's layer logs and how far each has been shown. Driven by [`LayerRelay`]'s thread,
/// and by the tests directly.
struct RelayedLogs {
    directory: PathBuf,
    session: SessionId,
    /// The logs of processes that may still write, each with an open handle.
    tails: HashMap<PathBuf, Tail>,
    /// The logs read to their end after their process exited, so they're never opened again.
    finished: HashSet<PathBuf>,
}

impl RelayedLogs {
    fn new(directory: PathBuf, session: SessionId) -> Self {
        Self {
            directory,
            session,
            tails: HashMap::new(),
            finished: HashSet::new(),
        }
    }

    /// Picks up the session's new log files, and writes the lines each grew by to `out`.
    ///
    /// A file of another session, in a folder sessions share, is never opened. A file whose process
    /// has exited is read to its end, its last unfinished line shown, and its handle closed, so a
    /// long session that starts thousands of short processes holds only its running ones open.
    ///
    /// # Returns
    ///
    /// How many bytes were read, so a drain knows when it has caught up.
    fn pass(&mut self, out: &mut impl Write) -> u64 {
        self.discover();

        let mut paths = self.tails.keys().cloned().collect::<Vec<_>>();
        // A stable order: by name, which starts with the time the file was created.
        paths.sort();
        let mut read = 0;
        let mut finished = Vec::new();
        for path in paths {
            let Some(tail) = self.tails.get_mut(&path) else {
                continue;
            };
            let grew = tail.read_lines(out);
            read += grew;
            if grew == 0 && tail.process_state() == ProcessState::Exited {
                // Nothing can write to it any more: what the process wrote since the read above is
                // all that's left.
                loop {
                    let rest = tail.read_lines(out);
                    read += rest;
                    if rest == 0 {
                        break;
                    }
                }
                tail.flush_pending(out);
                finished.push(path);
            }
        }
        for path in finished {
            self.tails.remove(&path);
            self.finished.insert(path);
        }
        read
    }

    /// Shows every line still held back, complete or not: at the end of the drain, nothing will
    /// finish them.
    fn flush_pending(&mut self, out: &mut impl Write) {
        for tail in self.tails.values_mut() {
            tail.flush_pending(out);
        }
    }

    fn discover(&mut self) {
        let Ok(entries) = std::fs::read_dir(&self.directory) else {
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if self.tails.contains_key(&path) || self.finished.contains(&path) {
                continue;
            }
            let Some(name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(LogName::parse)
                .filter(|name| name.identity.session == Some(self.session))
            else {
                continue;
            };
            // The std default share mode lets the layer keep writing, and the monitor delete.
            let Ok(file) = File::open(&path) else {
                continue;
            };
            let created = file
                .metadata()
                .ok()
                .map(|metadata| metadata.creation_time());
            self.tails.insert(
                path,
                Tail {
                    file,
                    pending: Vec::new(),
                    relay: Relay::Notices,
                    last: Shown::No,
                    process: name.process,
                    pid: name.pid,
                    created,
                    checked: None,
                },
            );
        }
    }
}

impl Tail {
    /// Whether the log's process has exited, asked at most once per [`EXIT_CHECK_INTERVAL`], and
    /// counted as running in between.
    ///
    /// Without the file's creation time, a later process under the same pid counts as this one.
    fn process_state(&mut self) -> ProcessState {
        let now = Instant::now();
        if self
            .checked
            .is_some_and(|checked| now.duration_since(checked) < EXIT_CHECK_INTERVAL)
        {
            return ProcessState::Running;
        }
        self.checked = Some(now);
        process_state_since(self.pid, self.created.unwrap_or(u64::MAX))
    }

    /// Shows the line held back, complete or not, when nothing will finish it.
    fn flush_pending(&mut self, out: &mut impl Write) {
        if !self.pending.is_empty() {
            let line = std::mem::take(&mut self.pending);
            self.show_line(&line, out);
        }
    }

    /// Reads what the file grew by, at most [`MAX_BYTES_PER_PASS`], and shows its complete lines.
    fn read_lines(&mut self, out: &mut impl Write) -> u64 {
        let mut chunk = Vec::new();
        let read = (&mut self.file)
            .take(MAX_BYTES_PER_PASS)
            .read_to_end(&mut chunk)
            .unwrap_or_default() as u64;
        self.pending.extend_from_slice(&chunk);

        while let Some(end) = self.pending.iter().position(|&byte| byte == b'\n') {
            let line = self.pending.drain(..=end).collect::<Vec<_>>();
            self.show_line(&line, out);
        }
        read
    }

    /// Shows one line of the log, if the user may see it, as `<process>[<pid>] <the line>`, the
    /// line from its time on.
    fn show_line(&mut self, line: &[u8], out: &mut impl Write) {
        // Decoded only once whole, so a character split across two reads is never mangled.
        let line = String::from_utf8_lossy(line);
        let line = line.trim_end_matches(['\r', '\n']);

        let Some(parsed) = LogLine::parse(line) else {
            // An event whose own text held a line break: the rest belongs to the line before.
            if self.last == Shown::Yes {
                let _ = writeln!(out, "{}[{}] {line}", self.process, self.pid);
            }
            return;
        };

        if parsed.level == HEADER_LEVEL {
            self.relay = Relay::from_header(parsed.message).unwrap_or(Relay::Notices);
            self.last = Shown::No;
            return;
        }

        self.last = if parsed.level == NOTICE_LEVEL || self.relay == Relay::Everything {
            let _ = writeln!(out, "{}[{}] {}", self.process, self.pid, parsed.text);
            Shown::Yes
        } else {
            Shown::No
        };
    }
}

/// The relay thread, from before the program's launch until it has drained.
pub(crate) struct LayerRelay {
    stop_tx: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl LayerRelay {
    /// Starts following the layer logs of the session `environment` launches into, before the
    /// program is launched.
    ///
    /// The folder is the environment's `MIRRORD_LAYER_LOG_PATH`, where its layers write, else the
    /// folder they fall back to. A folder that can't be written to leaves the layers' lines in
    /// their memory only, which the user is told here, the one place they'd see it.
    ///
    /// # Returns
    ///
    /// `None` without a session id, from a launch outside a session, or when the thread can't
    /// start; the program then runs without its layer lines shown.
    pub(crate) fn start_for(environment: &WindowsEnv) -> Option<Self> {
        let session = environment
            .get(MIRRORD_LAYER_SESSION_ID)
            .and_then(|session| session.parse::<SessionId>().ok())?;
        let directory = environment
            .get(MIRRORD_LAYER_LOG_PATH)
            .filter(|directory| !directory.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(unsessioned_directory);

        // A CLI killed with its process tree, as by an IDE's Stop, leaves its marker behind.
        sweep_stale_relay_markers(&directory);
        let marker = create_relay_marker(&directory, session);
        if let Err(error) = &marker {
            tracing::warn!(%error, ?directory, "the layer relay could not mark its folder");
            eprintln!(
                "mirrord: layer logs couldn't be written to {} ({error}), kept in memory only",
                directory.display()
            );
        }

        let (stop_tx, stop_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("layer-relay".to_owned())
            .spawn(move || {
                relay_until_drained(
                    RelayedLogs::new(directory, session),
                    stop_rx,
                    &mut io::stderr(),
                );
                if let Ok(marker) = marker {
                    let _ = std::fs::remove_file(marker);
                }
            })
            .inspect_err(|error| tracing::warn!(%error, "the layer relay could not start"))
            .ok()?;

        Some(Self { stop_tx, thread })
    }

    /// Reads every file to its end, within [`DRAIN_DEADLINE`], and returns once the lines are
    /// shown. Call it once the program has exited, before printing anything that has to come
    /// last, such as the final error.
    pub(crate) fn drain(self) {
        let _ = self.stop_tx.send(());
        let _ = self.thread.join();
    }
}

/// Runs the relay: a pass every [`POLL_INTERVAL`] until told to stop, then passes until one reads
/// nothing or the deadline is up, then whatever is still held back.
fn relay_until_drained(mut logs: RelayedLogs, stop_rx: mpsc::Receiver<()>, out: &mut impl Write) {
    loop {
        logs.pass(out);
        match stop_rx.recv_timeout(POLL_INTERVAL) {
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let deadline = Instant::now() + DRAIN_DEADLINE;
    while logs.pass(out) > 0 && Instant::now() < deadline {}
    logs.flush_pending(out);
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use mirrord_utils_win::layer_log::{LaunchIdentity, format_header, format_notice};
    use rstest::rstest;

    use super::*;

    const SESSION: &str = "00000000075bcd15";
    const OTHER_SESSION: &str = "0000000000003039";

    /// A layer log in `directory`, of process `app` with `pid`, in `session`.
    fn log(directory: &tempfile::TempDir, session: &str, pid: u32) -> File {
        let name = LogName {
            timestamp: "20261210_120000".to_owned(),
            process: "app".to_owned(),
            pid,
            identity: LaunchIdentity::from_values(Some(session), Some("0000000000000001")),
        };
        OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(directory.path().join(name.to_string()))
            .expect("create a layer log")
    }

    /// A layer log line at `level`, in the columns the layer writes.
    fn line(level: &str, message: &str) -> String {
        format!("tid(  100) 2026-12-10T12:00:00.000001Z {level} {message}\n")
    }

    fn notice(message: &str) -> String {
        let mut line = String::new();
        format_notice(&mut line, format_args!("{message}")).expect("format a notice");
        line
    }

    fn relayed(logs: &mut RelayedLogs) -> String {
        let mut out = Vec::new();
        logs.pass(&mut out);
        String::from_utf8(out).expect("the relay writes UTF-8")
    }

    fn logs_of(directory: &tempfile::TempDir) -> RelayedLogs {
        RelayedLogs::new(
            directory.path().to_owned(),
            SESSION.parse().expect("a session id"),
        )
    }

    /// Notices are always shown; trace events only from a layer that had `MIRRORD_LOG` set.
    #[rstest]
    // No `MIRRORD_LOG` where the layer ran: its info lines stay in the file.
    #[case::notices_only(Relay::Notices, &["NOTICE the port warning"])]
    // `MIRRORD_LOG` set: every line, in the order written.
    #[case::everything(Relay::Everything, &["INFO layer loading", "NOTICE the port warning"])]
    fn notices_are_always_shown_and_trace_only_when_asked(
        #[case] relay: Relay,
        #[case] expected: &[&str],
    ) {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut file = log(&directory, SESSION, 42);
        let mut header = String::new();
        format_header(&mut header, relay).expect("format the header");
        write!(
            file,
            "{header}{}{}",
            line(" INFO", "layer loading"),
            notice("the port warning"),
        )
        .expect("write");

        let shown = relayed(&mut logs_of(&directory));

        let levels_and_messages = shown
            .lines()
            .map(|line| {
                line.strip_prefix("app[42] ")
                    .and_then(|rest| rest.split_once(' '))
                    .map(|(_time, rest)| rest.trim_start().to_owned())
                    .unwrap_or_else(|| panic!("tagged with the process and pid: {line}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(levels_and_messages, expected);
    }

    /// Each line is shown as the layer wrote it, from its time on, behind the process's name and
    /// pid.
    #[test]
    fn a_shown_line_keeps_its_time_and_names_its_process() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut file = log(&directory, SESSION, 42);
        file.write_all(line("NOTICE", "hello").as_bytes())
            .expect("write");

        assert_eq!(
            relayed(&mut logs_of(&directory)),
            "app[42] 2026-12-10T12:00:00.000001Z NOTICE hello\n"
        );
    }

    /// A line the layer is still writing is held back until it is whole, and shown once, even
    /// when it ends in the middle of a character.
    #[test]
    fn a_line_split_across_reads_is_shown_once_and_whole() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut file = log(&directory, SESSION, 42);
        let whole = line("NOTICE", "caf\u{e9} au lait");
        let split = whole.find('\u{e9}').expect("the accent") + 1;
        let mut logs = logs_of(&directory);

        file.write_all(whole.as_bytes().get(..split).expect("the first part"))
            .expect("write");
        let before = relayed(&mut logs);
        file.write_all(whole.as_bytes().get(split..).expect("the rest"))
            .expect("write");
        let after = relayed(&mut logs);

        assert_eq!(before, "", "nothing of a line that isn't whole yet");
        assert_eq!(
            after,
            "app[42] 2026-12-10T12:00:00.000001Z NOTICE caf\u{e9} au lait\n"
        );
    }

    /// Each pass shows only what a file grew by since the last one.
    #[test]
    fn each_pass_shows_only_new_lines() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut file = log(&directory, SESSION, 42);
        let mut logs = logs_of(&directory);

        file.write_all(notice("first").as_bytes()).expect("write");
        let first = relayed(&mut logs);
        file.write_all(notice("second").as_bytes()).expect("write");
        let second = relayed(&mut logs);

        assert!(first.ends_with("NOTICE first\n"), "{first}");
        assert!(
            second.ends_with("NOTICE second\n") && !second.contains("first"),
            "only the new line: {second}"
        );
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

    /// A finished process's log is read to its end, then let go: no handle stays open for it,
    /// and it isn't picked up again. A long session that starts thousands of short processes
    /// otherwise holds every one of their logs open.
    #[test]
    fn a_finished_processs_log_is_let_go_once_read_to_its_end() {
        let directory = tempfile::tempdir().expect("temp dir");
        let pid = an_exited_pid();
        log(&directory, SESSION, pid)
            .write_all(notice("last words").as_bytes())
            .expect("write");
        let mut logs = logs_of(&directory);

        // The first pass reads the line; the next finds nothing new and asks about the process.
        let shown = relayed(&mut logs) + &relayed(&mut logs);
        let held = logs.tails.len();
        let again = relayed(&mut logs);

        assert!(
            shown.ends_with("NOTICE last words\n"),
            "its lines are all shown: {shown}"
        );
        assert_eq!(held, 0, "no handle is held for a finished process's log");
        assert_eq!(again, "", "a finished log isn't read again");
    }

    /// A running process's log stays followed, even with nothing new in it.
    #[test]
    fn a_running_processs_log_stays_followed() {
        let directory = tempfile::tempdir().expect("temp dir");
        log(&directory, SESSION, std::process::id())
            .write_all(notice("still here").as_bytes())
            .expect("write");
        let mut logs = logs_of(&directory);

        relayed(&mut logs);
        relayed(&mut logs);

        assert_eq!(logs.tails.len(), 1, "this test's own process still runs");
    }

    /// Two sessions sharing one log folder each show only their own processes' lines.
    #[test]
    fn a_shared_folder_shows_only_the_sessions_own_logs() {
        let directory = tempfile::tempdir().expect("temp dir");
        log(&directory, SESSION, 1)
            .write_all(notice("ours").as_bytes())
            .expect("write");
        log(&directory, OTHER_SESSION, 2)
            .write_all(notice("theirs").as_bytes())
            .expect("write");

        let shown = relayed(&mut logs_of(&directory));

        assert!(
            shown.contains("app[1] ") && shown.contains("NOTICE ours"),
            "{shown}"
        );
        assert!(
            !shown.contains("theirs") && !shown.contains("app[2]"),
            "nothing of the other session: {shown}"
        );
    }

    /// The end of a line the layer never finished, because its process died mid-write, is still
    /// shown when the relay drains.
    #[test]
    fn a_drain_shows_a_line_left_unfinished() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut file = log(&directory, SESSION, 42);
        file.write_all(line("NOTICE", "cut short").trim_end().as_bytes())
            .expect("write");
        let (stop_tx, stop_rx) = mpsc::channel();
        stop_tx.send(()).expect("stop at once");

        let mut out = Vec::new();
        relay_until_drained(logs_of(&directory), stop_rx, &mut out);

        assert_eq!(
            String::from_utf8(out).expect("UTF-8"),
            "app[42] 2026-12-10T12:00:00.000001Z NOTICE cut short\n"
        );
    }
}
