//! The vendor scan: which security products are loaded into a session's processes.
//!
//! A layer sends its process's module list to the monitor as a [`ModuleReport`]: each module's
//! file name, and the NT path of its mapped file (`\Device\HarddiskVolume3\...`). The monitor
//! keeps one answer per path for the whole session, and hands every path it has not seen to one
//! helper process, the hidden `mirrord vendor-scan` subcommand. The helper reads the file's
//! version resource and answers with its `CompanyName`. Once every path of a process has its
//! answer, the monitor records one vendor line for that process.
//!
//! The version resource is read in the helper, never in the app: some EDR possibly crashed an app
//! when the layer called `GetFileVersionInfoSizeW`, `GetFileVersionInfoW` and `VerQueryValueW`
//! inside it, while the EDR's own DLLs were loading. A helper that crashes costs one log line.
//! See #5500.
//!
//! This module owns the helper's wire format and the monitor's side of the scan. The helper's
//! file reads live in the CLI, so the layer, which links this crate, never links them.

use std::{
    collections::HashMap,
    fmt,
    io::{self, BufReader, BufWriter, Read, Write},
    os::windows::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, PoisonError, mpsc},
};

use winapi::um::winbase::CREATE_NO_WINDOW;

use crate::modules::match_vendor;

/// The hidden CLI subcommand that runs the helper.
pub const HELPER_SUBCOMMAND: &str = "vendor-scan";

/// The longest frame either side of the helper accepts, to guard the reader.
const MAX_FRAME_LEN: usize = 64 * 1024;

/// The prefix of the NT paths the helper is asked to read: files on a local volume.
///
/// Other device paths are matched by file name only. A network path (`\Device\Mup\...`) would
/// have the helper sign in to whatever server it names, and the monitor takes module lists from
/// any local process.
const LOCAL_VOLUME_PREFIX: &str = r"\Device\HarddiskVolume";

/// A process's loaded modules, sent by its layer for the vendor scan.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub struct ModuleReport {
    /// The process the modules are loaded in. It must be registered with the monitor.
    pub pid: u32,
    /// Its modules, in load-address order.
    pub modules: Vec<ModulePath>,
}

/// One loaded module.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub struct ModulePath {
    /// The file name, such as `kernel32.dll`, matched against the vendor needles as it is.
    pub name: String,
    /// The NT path of the mapped file, from `GetMappedFileNameW`, when it could be read.
    pub mapped: Option<String>,
}

/// What the helper read from one file.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub enum CompanyRead {
    /// The version resource's `CompanyName`.
    Found(String),
    /// The file has no version resource, or no company in it.
    Missing,
    /// The file could not be read.
    Failed {
        /// The Win32 error the read stopped at.
        os_error: u32,
    },
}

/// The helper's answer for one path.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub struct CompanyAnswer {
    /// The NT path it was asked about.
    pub path: String,
    /// What it read.
    pub company: CompanyRead,
}

/// Runs the helper: answers every NT path read from `requests` with what `read_company` finds.
///
/// Ends when `requests` ends, which is when the monitor closes the pipe or exits.
///
/// # Arguments
///
/// * `requests` - length-prefixed NT paths, one per frame.
/// * `answers` - where each [`CompanyAnswer`] goes, flushed one by one.
/// * `read_company` - reads one file's company, given its NT path.
pub fn serve_helper(
    requests: impl Read,
    answers: impl Write,
    read_company: impl Fn(&str) -> CompanyRead,
) -> io::Result<()> {
    let mut requests = BufReader::new(requests);
    let mut answers = BufWriter::new(answers);
    while let Some(path) = read_frame::<String>(&mut requests)? {
        let company = read_company(&path);
        write_frame(&mut answers, &CompanyAnswer { path, company })?;
        answers.flush()?;
    }
    Ok(())
}

/// Writes one length-prefixed bincode frame.
fn write_frame<T: bincode::Encode>(out: &mut impl Write, value: &T) -> io::Result<()> {
    let bytes = bincode::encode_to_vec(value, bincode::config::standard())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if bytes.len() > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "vendor scan frame too large",
        ));
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)
}

/// Reads one length-prefixed bincode frame.
///
/// # Returns
///
/// `None` when the stream ends before a frame starts.
fn read_frame<T: bincode::Decode<()>>(input: &mut impl Read) -> io::Result<Option<T>> {
    let mut length = [0u8; 4];
    match input.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "vendor scan frame too large",
        ));
    }
    let mut bytes = vec![0u8; length];
    input.read_exact(&mut bytes)?;
    let (value, _) = bincode::decode_from_slice(&bytes, bincode::config::standard())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

/// How a helper ended, for the line that says the scan failed.
#[derive(Debug, Clone)]
pub enum HelperExit {
    /// It could not be started.
    NotStarted(Arc<io::Error>),
    /// It exited, with this code, while paths were still waiting for it.
    Exited(Option<u32>),
}

impl fmt::Display for HelperExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStarted(error) => write!(formatter, "the helper could not start: {error}"),
            Self::Exited(Some(code)) => write!(formatter, "exit code {code:#x}"),
            Self::Exited(None) => write!(formatter, "the helper ended, its exit code unknown"),
        }
    }
}

/// A running helper: its two pipes and a way to wait for its end.
pub(crate) struct HelperProcess {
    /// Its stdin, where the NT paths go.
    pub(crate) requests: Box<dyn Write + Send>,
    /// Its stdout, where its answers come from.
    pub(crate) answers: Box<dyn Read + Send>,
    /// Waits for it to end, once its stdout has ended.
    pub(crate) wait: Box<dyn FnOnce() -> Option<u32> + Send>,
}

/// Starts a helper.
pub(crate) type LaunchHelper = Box<dyn Fn() -> io::Result<HelperProcess> + Send + Sync>;

/// Starts the real helper: this executable, which is the CLI's, with [`HELPER_SUBCOMMAND`].
///
/// The monitor runs without the layer, so the helper it starts gets none either: the layer reaches
/// a child only through the process hook of a parent that has it. A crash of the helper raises no
/// mirrord dialog for the same reason, and the helper turns off the Windows one itself.
pub(crate) fn launch_helper() -> LaunchHelper {
    Box::new(|| {
        #[allow(
            clippy::disallowed_methods,
            reason = "a full path to this executable, so there is no `PATH` lookup to get wrong"
        )]
        let mut child = Command::new(std::env::current_exe()?)
            .arg(HELPER_SUBCOMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // Off the user's console, so a Ctrl+C there does not end it mid-scan.
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let requests = child.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let answers = child.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        Ok(HelperProcess {
            requests: Box::new(requests),
            answers: Box::new(answers),
            wait: Box::new(move || exit_code(child)),
        })
    })
}

/// Waits for a child and reads its exit code. `None` when that fails.
fn exit_code(mut child: Child) -> Option<u32> {
    let status = child.wait().ok()?;
    // Windows exit codes are `u32`s; std hands them out as `i32`.
    status.code().map(|code| code as u32)
}

/// The vendor line of one process: what the scan found, or why it has nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VendorLine {
    /// Every module was read, and none matched a known vendor.
    Clean {
        name: String,
        pid: u32,
        modules: usize,
    },
    /// Some modules matched a known vendor.
    Flagged {
        name: String,
        pid: u32,
        modules: usize,
        /// Each matching module's file name and vendor.
        flagged: Vec<(String, &'static str)>,
    },
    /// The helper ended before it read every module, so the rest were matched by name only.
    Failed {
        name: String,
        pid: u32,
        exit: String,
        /// The modules that matched anyway, by file name or by a company read before the end.
        flagged: Vec<(String, &'static str)>,
    },
    /// The process ended before its layer sent its modules.
    NotRun { name: String, pid: u32 },
}

impl VendorLine {
    /// Whether this line names a security product, or says the scan failed: worth a warning.
    pub fn is_notable(&self) -> bool {
        matches!(self, Self::Flagged { .. } | Self::Failed { .. })
    }
}

impl fmt::Display for VendorLine {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |flagged: &[(String, &str)]| {
            if flagged.is_empty() {
                return "none".to_owned();
            }
            flagged
                .iter()
                .map(|(module, vendor)| format!("{module} ({vendor})"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Self::Clean { name, pid, modules } => write!(
                formatter,
                "vendor scan: {name} (pid {pid}): no known security product among {modules} modules"
            ),
            Self::Flagged {
                name,
                pid,
                modules,
                flagged,
            } => write!(
                formatter,
                "vendor scan: {name} (pid {pid}): security products among {modules} modules: {}",
                list(flagged)
            ),
            Self::Failed {
                name,
                pid,
                exit,
                flagged,
            } => write!(
                formatter,
                "vendor scan failed: {exit}; {name} (pid {pid}) matched by file name only: {}",
                list(flagged)
            ),
            Self::NotRun { name, pid } => write!(
                formatter,
                "vendor scan: not run for {name} (pid {pid}): it ended before its layer sent its \
                 modules"
            ),
        }
    }
}

/// What the session knows about one NT path.
#[derive(Debug, Clone)]
enum Answer {
    /// Sent to the helper; no answer yet.
    Pending,
    /// The helper's answer: the company, when there is one.
    Read(Option<String>),
    /// Never read: not on a local volume, or the helper ended first.
    Unread(Unread),
}

#[derive(Debug, Clone)]
enum Unread {
    /// Not on a local volume, so matched by file name only (see [`LOCAL_VOLUME_PREFIX`]).
    NotLocal,
    /// The helper ended, or never started, before it answered.
    HelperEnded(HelperExit),
}

/// The helper of the session, if any.
enum Helper {
    NotStarted,
    /// Paths sent here go to its stdin.
    Running(mpsc::Sender<String>),
    Ended(HelperExit),
}

/// One process whose modules arrived.
struct ProcessScan {
    name: String,
    pid: u32,
    modules: Vec<ModulePath>,
    /// Whether its line has been recorded.
    recorded: bool,
}

struct State {
    /// The per-session cache: one answer per NT path, shared by every process.
    answers: HashMap<String, Answer>,
    processes: Vec<ProcessScan>,
    helper: Helper,
}

/// The monitor's side of the scan: the cache, the helper and the lines.
pub(crate) struct VendorScanner {
    state: Arc<Mutex<State>>,
    launch: LaunchHelper,
    /// The scanner --vendor line of each process, once complete--> the monitor, which records it.
    line_tx: mpsc::Sender<VendorLine>,
}

impl VendorScanner {
    /// A scanner that starts its helper with `launch` on the first path it needs read.
    ///
    /// # Returns
    ///
    /// The scanner, and the receiver every vendor line arrives on.
    pub(crate) fn new(launch: LaunchHelper) -> (Self, mpsc::Receiver<VendorLine>) {
        let (line_tx, line_rx) = mpsc::channel();
        let scanner = Self {
            state: Arc::new(Mutex::new(State {
                answers: HashMap::new(),
                processes: Vec::new(),
                helper: Helper::NotStarted,
            })),
            launch,
            line_tx,
        };
        (scanner, line_rx)
    }

    /// Takes a process's modules, and asks the helper about every local path not seen before.
    ///
    /// Never blocks on the helper: paths go to it through a channel, and its answers come back on
    /// a thread of their own.
    ///
    /// # Arguments
    ///
    /// * `name` - the process's image name, as it registered.
    /// * `report` - its modules.
    pub(crate) fn submit(&self, name: &str, report: ModuleReport) {
        let mut state = self.lock();
        let mut unseen = Vec::new();
        for path in report
            .modules
            .iter()
            .filter_map(|module| module.mapped.as_ref())
        {
            if state.answers.contains_key(path) {
                continue;
            }
            let answer = if path.starts_with(LOCAL_VOLUME_PREFIX) {
                unseen.push(path.clone());
                Answer::Pending
            } else {
                Answer::Unread(Unread::NotLocal)
            };
            state.answers.insert(path.clone(), answer);
        }
        state.processes.push(ProcessScan {
            name: name.to_owned(),
            pid: report.pid,
            modules: report.modules,
            recorded: false,
        });

        if !unseen.is_empty() {
            self.ask_helper(&mut state, unseen);
        }
        self.send_finished(&mut state);
    }

    /// Records that a registered process ended. One that never sent its modules gets a line
    /// saying so, so a missing scan never reads as a clean one.
    pub(crate) fn process_ended(&self, pid: u32, name: &str) {
        let state = self.lock();
        if state.processes.iter().any(|process| process.pid == pid) {
            return;
        }
        let _ = self.line_tx.send(VendorLine::NotRun {
            name: name.to_owned(),
            pid,
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends paths to the helper, starting it first if this is the session's first.
    fn ask_helper(&self, state: &mut State, paths: Vec<String>) {
        if let Helper::NotStarted = state.helper {
            state.helper = match (self.launch)() {
                Ok(helper) => Helper::Running(self.run_helper(helper)),
                Err(error) => Helper::Ended(HelperExit::NotStarted(Arc::new(error))),
            };
        }
        match &state.helper {
            Helper::Running(path_tx) => {
                for path in paths {
                    // A helper that ended already leaves these pending; its reader marks them.
                    let _ = path_tx.send(path);
                }
            }
            Helper::Ended(exit) => {
                let exit = exit.clone();
                for path in paths {
                    state
                        .answers
                        .insert(path, Answer::Unread(Unread::HelperEnded(exit.clone())));
                }
            }
            Helper::NotStarted => {}
        }
    }

    /// Starts the threads that feed a helper and read its answers.
    ///
    /// # Returns
    ///
    /// Where to send the paths it should read.
    fn run_helper(&self, helper: HelperProcess) -> mpsc::Sender<String> {
        let HelperProcess {
            requests,
            answers,
            wait,
        } = helper;
        let (path_tx, path_rx) = mpsc::channel::<String>();

        std::thread::spawn(move || {
            let mut requests = BufWriter::new(requests);
            for path in path_rx {
                if write_frame(&mut requests, &path)
                    .and_then(|()| requests.flush())
                    .is_err()
                {
                    // The helper is gone; its reader sees that too and records it.
                    break;
                }
            }
        });

        let state = Arc::clone(&self.state);
        let line_tx = self.line_tx.clone();
        std::thread::spawn(move || {
            let mut answers = BufReader::new(answers);
            while let Ok(Some(answer)) = read_frame::<CompanyAnswer>(&mut answers) {
                let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
                let company = match answer.company {
                    CompanyRead::Found(company) => Some(company),
                    CompanyRead::Missing | CompanyRead::Failed { .. } => None,
                };
                state.answers.insert(answer.path, Answer::Read(company));
                send_finished(&mut state, &line_tx);
            }

            let exit = HelperExit::Exited(wait());
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            state.helper = Helper::Ended(exit.clone());
            for answer in state.answers.values_mut() {
                if let Answer::Pending = answer {
                    *answer = Answer::Unread(Unread::HelperEnded(exit.clone()));
                }
            }
            send_finished(&mut state, &line_tx);
        });

        path_tx
    }

    fn send_finished(&self, state: &mut State) {
        send_finished(state, &self.line_tx);
    }
}

/// Sends the line of every process whose paths all have their answers, once each.
fn send_finished(state: &mut State, line_tx: &mpsc::Sender<VendorLine>) {
    let State {
        answers, processes, ..
    } = state;
    for process in processes.iter_mut().filter(|process| !process.recorded) {
        let answers = process
            .modules
            .iter()
            .map(|module| module.mapped.as_ref().and_then(|path| answers.get(path)))
            .collect::<Vec<_>>();
        if answers
            .iter()
            .any(|answer| matches!(answer, Some(Answer::Pending)))
        {
            continue;
        }

        let flagged = process
            .modules
            .iter()
            .zip(&answers)
            .filter_map(|(module, answer)| {
                let company = match answer {
                    Some(Answer::Read(company)) => company.as_deref(),
                    _ => None,
                };
                match_vendor(&module.name, company).map(|vendor| (module.name.clone(), vendor))
            })
            .collect::<Vec<_>>();
        let helper_ended = answers.iter().find_map(|answer| match answer {
            Some(Answer::Unread(Unread::HelperEnded(exit))) => Some(exit.to_string()),
            _ => None,
        });

        let (name, pid, modules) = (process.name.clone(), process.pid, process.modules.len());
        let line = match helper_ended {
            Some(exit) => VendorLine::Failed {
                name,
                pid,
                exit,
                flagged,
            },
            None if flagged.is_empty() => VendorLine::Clean { name, pid, modules },
            None => VendorLine::Flagged {
                name,
                pid,
                modules,
                flagged,
            },
        };
        process.recorded = true;
        let _ = line_tx.send(line);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use super::*;

    /// How long a test waits for a line the scanner owes it.
    const LINE_TIMEOUT: Duration = Duration::from_secs(10);

    /// How a test helper behaves.
    #[derive(Clone, Copy)]
    enum FakeHelper {
        /// Answers every path, with a company for `hmpalert.dll`'s path only. No vendor needle
        /// matches that file name, so a match on it can only come from the company.
        Answers,
        /// Exits with [`FAKE_CRASH`] as soon as it reads a path.
        Crashes,
    }

    /// The exit code [`FakeHelper::Crashes`] reports, an access violation.
    const FAKE_CRASH: u32 = winapi::shared::ntstatus::STATUS_ACCESS_VIOLATION as u32;

    /// A helper served on threads of this process over real pipes, counting the paths it reads.
    fn fake_helper(behavior: FakeHelper, reads: Arc<AtomicUsize>) -> LaunchHelper {
        Box::new(move || {
            let (request_rx, request_tx) = io::pipe()?;
            let (answer_rx, answer_tx) = io::pipe()?;
            let reads = Arc::clone(&reads);
            let server = std::thread::spawn(move || match behavior {
                FakeHelper::Answers => {
                    let _ = serve_helper(request_rx, answer_tx, |path| {
                        reads.fetch_add(1, Ordering::SeqCst);
                        if path.ends_with("hmpalert.dll") {
                            CompanyRead::Found("Sophos Limited".to_owned())
                        } else {
                            CompanyRead::Missing
                        }
                    });
                    Some(0)
                }
                FakeHelper::Crashes => {
                    let mut request_rx = BufReader::new(request_rx);
                    let _ = read_frame::<String>(&mut request_rx);
                    reads.fetch_add(1, Ordering::SeqCst);
                    drop(answer_tx);
                    Some(FAKE_CRASH)
                }
            });
            Ok(HelperProcess {
                requests: Box::new(request_tx),
                answers: Box::new(answer_rx),
                wait: Box::new(move || server.join().ok().flatten()),
            })
        })
    }

    fn module(name: &str) -> ModulePath {
        ModulePath {
            name: name.to_owned(),
            mapped: Some(format!(r"\Device\HarddiskVolume3\Windows\System32\{name}")),
        }
    }

    fn report(pid: u32, names: &[&str]) -> ModuleReport {
        ModuleReport {
            pid,
            modules: names.iter().map(|name| module(name)).collect(),
        }
    }

    /// Two processes load the same DLLs. The helper reads each file once for the session, and
    /// each process still gets its own line.
    #[test]
    fn a_path_is_read_once_per_session() {
        let reads = Arc::new(AtomicUsize::new(0));
        let (scanner, lines) =
            VendorScanner::new(fake_helper(FakeHelper::Answers, Arc::clone(&reads)));

        scanner.submit("a.exe", report(1, &["ntdll.dll", "hmpalert.dll"]));
        let first = lines.recv_timeout(LINE_TIMEOUT).expect("the first line");
        scanner.submit("b.exe", report(2, &["ntdll.dll", "hmpalert.dll"]));
        let second = lines.recv_timeout(LINE_TIMEOUT).expect("the second line");

        assert_eq!(reads.load(Ordering::SeqCst), 2, "one read per path");
        for (line, (name, pid)) in [first, second]
            .into_iter()
            .zip([("a.exe", 1), ("b.exe", 2)])
        {
            assert_eq!(
                line,
                VendorLine::Flagged {
                    name: name.to_owned(),
                    pid,
                    modules: 2,
                    flagged: vec![("hmpalert.dll".to_owned(), "Sophos")],
                },
                "the vendor comes from the company the helper read"
            );
        }
    }

    /// A helper that dies costs the scan, not the session: the line says so, and still names
    /// what the file names alone match.
    #[test]
    fn a_helper_that_dies_gives_a_failed_line() {
        let reads = Arc::new(AtomicUsize::new(0));
        let (scanner, lines) = VendorScanner::new(fake_helper(FakeHelper::Crashes, reads));

        scanner.submit("a.exe", report(1, &["ntdll.dll", "csagent.dll"]));
        let line = lines.recv_timeout(LINE_TIMEOUT).expect("a line");

        assert_eq!(
            line.to_string(),
            "vendor scan failed: exit code 0xc0000005; a.exe (pid 1) matched by file name only: \
             csagent.dll (CrowdStrike)"
        );
    }

    /// Only files on a local volume are read: anything else, a network path included, is
    /// matched by file name alone, without the helper.
    #[test]
    fn a_path_off_the_local_volumes_is_never_read() {
        let reads = Arc::new(AtomicUsize::new(0));
        let (scanner, lines) =
            VendorScanner::new(fake_helper(FakeHelper::Answers, Arc::clone(&reads)));

        scanner.submit(
            "a.exe",
            ModuleReport {
                pid: 1,
                modules: vec![ModulePath {
                    name: "tool.dll".to_owned(),
                    mapped: Some(r"\Device\Mup\server\share\tool.dll".to_owned()),
                }],
            },
        );
        let line = lines.recv_timeout(LINE_TIMEOUT).expect("a line");

        assert_eq!(reads.load(Ordering::SeqCst), 0, "the helper read nothing");
        assert!(
            matches!(line, VendorLine::Clean { modules: 1, .. }),
            "{line}"
        );
    }

    /// A process that ends before its layer sends its modules gets a line saying so, so a
    /// missing scan never looks like a clean one. One that sent them gets none.
    #[test]
    fn a_process_that_ended_first_is_marked_not_run() {
        let reads = Arc::new(AtomicUsize::new(0));
        let (scanner, lines) = VendorScanner::new(fake_helper(FakeHelper::Answers, reads));

        scanner.submit("sent.exe", report(1, &[]));
        let sent = lines
            .recv_timeout(LINE_TIMEOUT)
            .expect("the line of the one that sent");
        scanner.process_ended(1, "sent.exe");
        scanner.process_ended(2, "quick.exe");
        let quick = lines
            .recv_timeout(LINE_TIMEOUT)
            .expect("the line of the one that did not");

        assert!(matches!(sent, VendorLine::Clean { pid: 1, .. }), "{sent}");
        assert_eq!(
            quick,
            VendorLine::NotRun {
                name: "quick.exe".to_owned(),
                pid: 2
            }
        );
        assert!(lines.try_recv().is_err(), "no other line");
    }

    /// Frames survive the trip through a pipe: the helper's answer comes back as it was sent.
    #[test]
    fn the_helper_answers_each_path_it_reads() {
        let (request_rx, mut request_tx) = io::pipe().expect("a pipe");
        let (mut answer_rx, answer_tx) = io::pipe().expect("a pipe");
        let path = r"\Device\HarddiskVolume3\Windows\System32\kernel32.dll".to_owned();

        write_frame(&mut request_tx, &path).expect("send a path");
        drop(request_tx);
        serve_helper(request_rx, answer_tx, |_| {
            CompanyRead::Found("Microsoft Corporation".to_owned())
        })
        .expect("serve until the requests end");

        let answer = read_frame::<CompanyAnswer>(&mut answer_rx).expect("read an answer");
        assert_eq!(
            answer,
            Some(CompanyAnswer {
                path,
                company: CompanyRead::Found("Microsoft Corporation".to_owned()),
            })
        );
    }
}
