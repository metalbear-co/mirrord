//! Out-of-process crash-dump monitor.
//!
//! The monitor is a normal mirrord process, one per session, spawned by the CLI. It is the safe
//! place to dump a crashed process from the outside and to notice a process that died with no
//! handler firing at all.
//!
//! ## Two channels, on purpose
//!
//! Registration uses TCP. A layer connects once at startup, in a healthy state, and sends its pid,
//! parent pid, name, and role. The monitor opens a handle to that pid and creates the per-pid crash
//! objects, then acks. The layer opens those objects and keeps the handles.
//!
//! A registration can also carry a startup problem that someone else observed (see
//! [`report_init_failure_for`]). The monitor records that one before it acks, writes its report
//! straight away and watches nothing, because the facts are all in the message.
//!
//! Crash signalling does NOT use TCP. A crashing process cannot safely open a socket. So the crash
//! path is a per-pid named auto-reset event plus a tiny shared section. The handler writes the
//! faulting thread id and `ExceptionPointers` into the section, sets the crash event, and waits
//! briefly on a done event. The monitor wakes, dumps from the outside with `ClientPointers = TRUE`,
//! then sets the done event.
//!
//! ## Death detection
//!
//! The monitor also waits on the process handle. When the process exits it logs the exit code. This
//! is what catches an external `TerminateProcess` (the EDR-kill hypothesis), where no handler ever
//! runs and no dump is possible.
//!
//! A process the session itself ends is not reported, such as a pool worker its parent terminates.
//! The caller confirms only a successful `TerminateProcess`. The monitor checks that the
//! confirmation belongs to its own session and matches the exit code Windows reported.
//!
//! ## The vendor scan
//!
//! Once it has reported ready, a registered layer sends its process's module list over the same
//! TCP endpoint, as a second [`Message`]. The monitor works out which security products are
//! loaded from outside the app, with a helper process (see [`vendor_scan`]).
//!
//! ## Layout
//!
//! This file is the shared protocol both sides agree on: the per-pid object names, the
//! `CrashInfo` shared-section layout, the [`Message`] wire format, and its codec. The two
//! sides live in submodules: `channel` is what a registered layer holds and signals through,
//! `server` is the monitor's accept-and-watch loop.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, Instant},
};

mod channel;
mod server;
mod termination;
pub mod vendor_scan;

pub use channel::{MonitorChannel, register};
pub use server::{MonitorConfig, serve};
pub use termination::TerminationConfirmation;

use self::vendor_scan::ModuleReport;
use crate::layer_log::LaunchId;

/// Filter directive for the monitor's verdicts on each registered process: how it exited, and
/// whether it shut down cleanly. The server logs them at `debug`.
///
/// The CLI log keeps them by default, so a session's files say what the monitor made of each
/// process even when nothing was reported.
pub const SERVER_LOG_DIRECTIVE: &str = concat!(module_path!(), "::server=debug");

/// Reports a layer-startup problem of another process, on that process's behalf.
///
/// A layer that fails inside `DllMain` cannot register here itself. Registration opens a socket,
/// which must not run under the loader lock, and a layer that failed there starts no thread of its
/// own to do it later. All it can do is set a named event. Whoever waited on that event calls this,
/// from a place with neither constraint. The same goes for a layer that never reported at all, and
/// for an injection that failed after the process was created.
///
/// The reason travels in the registration itself, so the report depends neither on the failed
/// process still being alive nor on anything it signals. The monitor takes a registration as data
/// and never checks who sent it, so the incident it composes names the process that failed, not
/// the caller.
///
/// The report carries no layer log. Only the failed process knows the file name its logger chose,
/// so the reason text has to point the reader at the log directory instead.
///
/// The caller is usually a `CreateProcess` detour on one of the target's threads, so the whole
/// exchange (connect, send, acknowledgement) is bounded by `INIT_FAILURE_REPORT_BUDGET`. The
/// monitor has recorded the incident by the time it acknowledges, so a launcher that exits right
/// after this call does not take the session's files with it.
///
/// # Arguments
///
/// * `monitor` - the monitor of the failed process's session. A launcher reads it from the
///   environment it gave the process, not from its own: `mirrord exec` keeps it only there.
/// * `pid` - the process whose layer failed.
/// * `parent_pid` - the caller, recorded as that process's parent in the report tree.
/// * `launch` - the launch that created that process, when known. See [`Registration::launch`].
/// * `report` - what happened, and the text the report shows.
pub fn report_init_failure_for(
    monitor: SocketAddr,
    pid: u32,
    parent_pid: u32,
    launch: Option<LaunchId>,
    report: InitReport,
) {
    // This is mirrord's own traffic, and it runs wherever the caller waited for the child - which
    // for the process hook is a detour on one of the target's threads, with every hook live. The
    // socket below would then be intercepted and routed to the cluster, where nothing is listening
    // on the monitor's port. The marker sends it straight to `ws2_32` instead, the same way the
    // crash handler's own registration reaches the monitor from the layer's worker thread.
    let _internal = crate::internal_thread::InternalGuard::enter();

    let name = crate::process::process_status(pid).name;
    let name = if name.is_empty() {
        format!("pid {pid}")
    } else {
        name
    };

    let role = match report {
        InitReport::Failed(_) => "child (layer failed to start)",
        InitReport::SlowStart(_) | InitReport::Late(_) => "child (layer slow to start)",
    };
    let registration = Registration {
        pid,
        parent_pid,
        name: name.clone(),
        role: role.to_owned(),
        stem: incident_stem(&name, pid),
        log_name: None,
        init_report: Some(report),
        launch,
    };

    match exchange(
        monitor,
        &Message::Registration(registration),
        INIT_FAILURE_REPORT_CONNECT_TIMEOUT,
        INIT_FAILURE_REPORT_BUDGET,
    ) {
        Ok(ACK_READY) => {}
        Ok(_) => tracing::warn!(
            pid,
            %monitor,
            "the crash monitor refused the report for a layer that failed to start"
        ),
        Err(error) => tracing::warn!(
            pid,
            %monitor,
            %error,
            "the crash monitor took no report for a layer that failed to start"
        ),
    }
}

/// Sends this process's modules to the monitor, for the vendor scan.
///
/// The layer only lists its modules and the NT paths of their mapped files. Reading each file's
/// version resource runs in the monitor's helper, never in the app (see [`vendor_scan`]). The
/// exchange is bounded like a registration, and a failure costs only the scan.
///
/// # Arguments
///
/// * `monitor` - the session's monitor.
/// * `report` - this process's modules.
pub fn send_modules(monitor: SocketAddr, report: ModuleReport) {
    // mirrord's own traffic, from the layer's startup worker: straight to `ws2_32`, never routed
    // to the cluster by the layer's own socket hooks.
    let _internal = crate::internal_thread::InternalGuard::enter();

    match exchange(
        monitor,
        &Message::Modules(report),
        MODULES_CONNECT_TIMEOUT,
        MODULES_BUDGET,
    ) {
        Ok(ACK_READY) => {}
        Ok(_) => tracing::warn!(%monitor, "the crash monitor refused the module list"),
        Err(error) => tracing::warn!(%monitor, %error, "the crash monitor took no module list"),
    }
}

/// How long [`send_modules`] may spend connecting.
const MODULES_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the whole [`send_modules`] exchange may take, connect included.
const MODULES_BUDGET: Duration = Duration::from_secs(3);

/// The stem every artifact of one incident is named from: a fixed prefix, a timestamp, the
/// sanitized process name, bounded (see [`stem_name`]), and the pid.
///
/// Both the layer and a launcher reporting on a process's behalf build stems here, and the monitor
/// accepts only stems of this shape and at most [`MAX_STEM_LEN`] long (see
/// `server::is_plain_file_name`), because it joins the stem into file paths.
pub(crate) fn incident_stem(process_name: &str, pid: u32) -> String {
    format!(
        "{STEM_PREFIX}{}_{}_pid{pid}",
        super::timestamp(),
        stem_name(process_name)
    )
}

/// The process name as [`incident_stem`] and the layer log's name use it: sanitized, and at most
/// [`STEM_NAME_LEN`] long.
///
/// A longer name keeps its beginning, which is what a reader recognizes, and ends in a hash of the
/// whole name instead of the rest, so two long names that only differ towards the end still give
/// different stems.
pub(crate) fn stem_name(process_name: &str) -> String {
    let sanitized = super::sanitize_name(process_name);
    if sanitized.len() <= STEM_NAME_LEN {
        return sanitized;
    }

    let mut hasher = DefaultHasher::new();
    process_name.hash(&mut hasher);
    let hash = format!("-{:08x}", hasher.finish() as u32);
    // Sanitized names are ASCII, so any byte offset is a character boundary.
    let kept = sanitized
        .get(..STEM_NAME_LEN - hash.len())
        .unwrap_or_default();
    format!("{kept}{hash}")
}

/// The prefix of every incident stem. See [`incident_stem`].
const STEM_PREFIX: &str = "mirrord-crash_";

/// The longest process name an incident stem or a layer log's name carries. See [`stem_name`].
const STEM_NAME_LEN: usize = 64;

/// The longest stem [`incident_stem`] builds: the prefix, a `%Y%m%d_%H%M%S` timestamp, the
/// bounded name and the largest pid, with their separators.
///
/// Far below a file name's limit, with room for the longest suffix an incident's files add.
const MAX_STEM_LEN: usize = STEM_PREFIX.len()
    + "20260101_120000".len()
    + "_".len()
    + STEM_NAME_LEN
    + "_pid".len()
    + "4294967295".len();

/// The prefix of every layer log file name.
///
/// On Windows the names are built by [`crate::layer_log::LogName`]. `mirrord_layer_lib::logging`
/// keeps its own copy of the prefix for the Unix layer, and a layer-lib test checks that the
/// copies match and that the names the Windows layer builds pass [`is_log_name`].
pub const LOG_PREFIX: &str = "mirrord-layer_";

/// The longest file name Windows file systems take, and so the longest layer log name that can
/// exist.
pub(crate) const MAX_FILE_NAME_LEN: usize = 255;

/// Whether `name` is a layer log's file name the monitor opens in the session directory.
///
/// A registered log is opened only under such a name, so a layer whose log names failed this
/// would have its log missing from every crash bundle.
pub fn is_log_name(name: &str) -> bool {
    server::is_plain_file_name(name, LOG_PREFIX, MAX_FILE_NAME_LEN)
}

/// How long [`report_init_failure_for`] may spend connecting.
const INIT_FAILURE_REPORT_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// How long the whole [`report_init_failure_for`] exchange may take, connect included.
const INIT_FAILURE_REPORT_BUDGET: Duration = Duration::from_secs(3);

/// Sends a message and reads the monitor's one-byte answer, all within `budget`.
///
/// The message is encoded and checked against the monitor's size limit before anything is sent.
///
/// # Arguments
///
/// * `address` - the monitor's TCP endpoint.
/// * `message` - what to send.
/// * `connect_timeout` - how much of the budget the connect may use.
/// * `budget` - the bound on the whole exchange.
///
/// # Returns
///
/// The acknowledgement byte, [`ACK_READY`] or [`ACK_FAILED`].
fn exchange(
    address: SocketAddr,
    message: &Message,
    connect_timeout: Duration,
    budget: Duration,
) -> io::Result<u8> {
    exchange_with_ack::<0>(address, message, connect_timeout, budget).map(|(ack, _)| ack)
}

/// Reads the optional success payload within the same deadline as the acknowledgement.
fn exchange_with_ack<const N: usize>(
    address: SocketAddr,
    message: &Message,
    connect_timeout: Duration,
    budget: Duration,
) -> io::Result<(u8, [u8; N])> {
    let deadline = Instant::now() + budget;
    let remaining = || {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the crash monitor did not answer in time",
            ))
        } else {
            Ok(left)
        }
    };

    let message = encode_message(message)?;

    let mut stream = TcpStream::connect_timeout(&address, connect_timeout.min(budget))?;

    // Not `write_all`: a socket timeout bounds one call, so a monitor that drains slowly would
    // restart it on every partial write and stretch the exchange past the budget. Each write gets
    // only what is left of it.
    let mut unsent = message.as_slice();
    while !unsent.is_empty() {
        stream.set_write_timeout(Some(remaining()?))?;
        match stream.write(unsent) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => unsent = unsent.get(written..).unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }

    // One byte arrives in one read, so one timeout bounds it.
    stream.set_read_timeout(Some(remaining()?))?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    let mut payload = [0u8; N];
    if ack[0] == ACK_READY {
        let mut unread = payload.as_mut_slice();
        while !unread.is_empty() {
            stream.set_read_timeout(Some(remaining()?))?;
            match stream.read(unread) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(read) => unread = unread.split_at_mut(read).1,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok((ack[0], payload))
}

/// Name prefix for the per-pid crash event. The handler sets it; the monitor waits on it.
const CRASH_EVENT_PREFIX: &str = "mirrord_crash_event_";
/// Name prefix for the per-pid done event. The monitor sets it; the handler waits on it.
const DONE_EVENT_PREFIX: &str = "mirrord_crash_done_";
/// Name prefix for the per-pid clean-shutdown event. The layer sets it on `DLL_PROCESS_DETACH`.
///
/// This is the signal that distinguishes a normal close from a kill or a crash. An orderly exit
/// runs the detach and sets it; an abrupt `TerminateProcess` or a crash does not. The monitor reads
/// its state when the process dies. So the death verdict never has to guess from the exit code.
const CLEAN_EVENT_PREFIX: &str = "mirrord_crash_clean_";
/// Name prefix for the per-pid shared crash-info section.
const INFO_SECTION_PREFIX: &str = "mirrord_crash_info_";

/// Registration accepted; the per-pid objects are ready to open.
pub const ACK_READY: u8 = 1;
/// Registration rejected; the monitor could not prepare.
const ACK_FAILED: u8 = 0;

/// Upper bound on a message, to guard the reader. A module list of a few hundred modules with long
/// paths stays well below it.
const MAX_MESSAGE_LEN: usize = 1024 * 1024;

/// How long the crashing process waits for the monitor to finish the dump.
const DUMP_ACK_TIMEOUT_MS: u32 = 10_000;

/// A `CrashInfo.kind` for a real crash: a dump should be written.
const KIND_CRASH: u32 = 0;
/// A `CrashInfo.kind` for an early layer-init failure: no exception, no dump, just `reason`.
const KIND_INIT_FAILURE: u32 = 1;
/// Capacity of the init-failure reason carried in the shared section.
const REASON_CAPACITY: usize = 512;

/// The crash facts shared from the crashing process to the monitor.
///
/// This is the `#[repr(C)]` layout of the per-pid shared section (`mirrord_crash_info_<pid>`). The
/// layer maps it and writes; the monitor maps the same named section and reads. Both sides must
/// agree on this layout for the shared bytes to mean the same thing.
///
/// `exception_pointers` is an address inside the crashing process. The monitor passes it to
/// `MiniDumpWriteDump` with `ClientPointers = TRUE`, which reads it from the target. For an
/// init-failure (`kind == KIND_INIT_FAILURE`) there is no exception; the `reason`/`reason_len`
/// bytes carry a human-readable cause instead, and no dump is written.
#[repr(C)]
#[derive(Clone, Copy)]
struct CrashInfo {
    thread_id: u32,
    kind: u32,
    exception_pointers: u64,
    reason_len: u32,
    reason: [u8; REASON_CAPACITY],
}

/// What a client sends the monitor over TCP, one per connection.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone)]
pub enum Message {
    /// A process registers, or a startup problem is reported on its behalf.
    Registration(Registration),
    /// A registered process's modules, for the vendor scan.
    Modules(ModuleReport),
}

/// A layer's registration with the monitor.
#[derive(bincode::Encode, bincode::Decode, Debug, Clone)]
pub struct Registration {
    /// The registering process's id.
    pub pid: u32,
    /// Its parent's id.
    pub parent_pid: u32,
    /// Its image name.
    pub name: String,
    /// Its session role label.
    pub role: String,
    /// The shared incident stem the monitor reuses for every artifact file name, so the in-process
    /// record and the monitor's dump/report/modules files cluster together. The layer fills it in
    /// `crash::register_monitor`.
    pub stem: String,
    /// Its layer log's file name, inside the session directory, when file logging is active and
    /// writes there.
    ///
    /// Registered so a crash bundles this precise file, never a pid-glob that could match a prior
    /// session's log. Only the name travels: the monitor already knows the directory, and it opens
    /// nothing else.
    pub log_name: Option<String>,
    /// A startup problem reported on this process's behalf.
    ///
    /// Set only by [`report_init_failure_for`]. The monitor reports it at once: the layer in that
    /// process never got as far as talking to the monitor. It watches nothing for it, except a
    /// process handed over as [`InitReport::Late`].
    pub init_report: Option<InitReport>,
    /// The launch that created the process, when it has one (see [`LaunchIdentity`]).
    ///
    /// A pid names one process at a time, and a session can see it reused. The launch id names
    /// one creation for good, so the monitor files every startup report of one process under one
    /// incident, and those of a later process with the same pid under another.
    ///
    /// [`LaunchIdentity`]: crate::layer_log::LaunchIdentity
    pub launch: Option<LaunchId>,
}

/// A startup problem a launcher saw in a process it created. See [`report_init_failure_for`].
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub enum InitReport {
    /// mirrord could not be set up in the process. A crash-level incident, with the dialog.
    Failed(String),
    /// The layer did not report ready in time, but nothing says it failed. A note in the
    /// session's files: no dialog, and the session is not marked as crashed for it.
    SlowStart(String),
    /// The layer did not report ready in time, and the launcher hands the wait over to the
    /// monitor, so the report says what became of the process rather than what had not happened
    /// yet.
    ///
    /// The monitor opens the process and its two readiness events (see [`crate::readiness`])
    /// before it acknowledges. The launcher still holds its own handles until then, so the pid
    /// still names the process it created, and the events are still the ones it created for it.
    Late(LateHandover),
}

/// What a launcher hands over with a late process. See [`InitReport::Late`].
#[derive(bincode::Encode, bincode::Decode, Debug, Clone, PartialEq, Eq)]
pub struct LateHandover {
    /// How long the launcher waited, counted from when it began loading the layer.
    pub waited_ms: u32,
    /// What only the launcher knows: where the process's layer log is.
    pub detail: String,
}

impl InitReport {
    /// The text the report shows.
    pub fn reason(&self) -> &str {
        match self {
            Self::Failed(reason) | Self::SlowStart(reason) => reason,
            Self::Late(late) => &late.detail,
        }
    }
}

/// Reads the init-failure reason out of the shared section.
fn read_reason(info: &CrashInfo) -> String {
    let len = (info.reason_len as usize).min(REASON_CAPACITY);
    let bytes = info.reason.get(..len).unwrap_or(&[]);
    String::from_utf8_lossy(bytes).into_owned()
}

/// Encodes a message as the length-prefixed bincode the monitor reads.
fn encode_message(message: &Message) -> io::Result<Vec<u8>> {
    let bytes = bincode::encode_to_vec(message, bincode::config::standard())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // The monitor refuses anything larger, so there is no point sending it.
    if bytes.len() > MAX_MESSAGE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "monitor message too large",
        ));
    }

    let mut message = Vec::with_capacity(4 + bytes.len());
    message.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    message.extend_from_slice(&bytes);
    Ok(message)
}

/// Reads a length-prefixed bincode message.
pub fn read_message(stream: &mut TcpStream) -> io::Result<Message> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_MESSAGE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "monitor message too large",
        ));
    }

    let mut bytes = vec![0u8; length];
    stream.read_exact(&mut bytes)?;
    let (message, _) = bincode::decode_from_slice(&bytes, bincode::config::standard())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(message)
}

/// Reads a message that has to be a registration, for the tests that play the monitor.
pub fn read_registration(stream: &mut TcpStream) -> io::Result<Registration> {
    match read_message(stream)? {
        Message::Registration(registration) => Ok(registration),
        Message::Modules(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a registration, got a module list",
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    fn registration(init_failure: Option<&str>) -> Registration {
        Registration {
            pid: 4242,
            parent_pid: 7,
            name: "child.exe".to_owned(),
            role: "child".to_owned(),
            stem: "stem".to_owned(),
            log_name: None,
            init_report: init_failure.map(|reason| InitReport::Failed(reason.to_owned())),
            launch: None,
        }
    }

    /// The reason has to arrive with the registration, because the process it is about may be
    /// gone by the time the monitor reads it.
    #[test]
    fn an_init_failure_travels_in_the_registration() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");

        let monitor = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let received = read_registration(&mut stream).expect("read the registration");
            stream.write_all(&[ACK_READY]).expect("ack");
            received
        });

        let ack = exchange(
            address,
            &Message::Registration(registration(Some("the layer failed"))),
            Duration::from_secs(1),
            Duration::from_secs(5),
        )
        .expect("exchange");
        let received = monitor.join().expect("monitor thread");

        assert_eq!(ack, ACK_READY);
        assert_eq!(
            received.init_report,
            Some(InitReport::Failed("the layer failed".to_owned()))
        );
        assert_eq!(received.pid, 4242);
    }

    /// A layer's module list reaches the monitor whole, NT paths included, as the second kind of
    /// message on the registration endpoint.
    #[test]
    fn a_module_list_travels_as_its_own_message() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let monitor = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let received = read_message(&mut stream).expect("read the message");
            stream.write_all(&[ACK_READY]).expect("ack");
            received
        });
        let report = ModuleReport {
            pid: 4242,
            modules: vec![vendor_scan::ModulePath {
                name: "kernel32.dll".to_owned(),
                mapped: Some(r"\Device\HarddiskVolume3\Windows\System32\kernel32.dll".to_owned()),
            }],
        };

        let ack = exchange(
            address,
            &Message::Modules(report.clone()),
            Duration::from_secs(1),
            Duration::from_secs(5),
        )
        .expect("exchange");
        let received = monitor.join().expect("monitor thread");

        assert_eq!(ack, ACK_READY);
        assert!(
            matches!(&received, Message::Modules(received) if *received == report),
            "the same module list arrives: {received:?}"
        );
    }

    /// A registration the monitor would refuse is not sent at all.
    #[test]
    fn an_oversized_registration_is_refused_before_sending() {
        let mut oversized = registration(Some(&"x".repeat(MAX_MESSAGE_LEN)));
        oversized.name = "child.exe".to_owned();
        let oversized = Message::Registration(oversized);
        let error = encode_message(&oversized).expect_err("too large to send");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        // Nothing listens here; the size check has to fail first.
        let unreachable = SocketAddr::from(([127, 0, 0, 1], 9));
        let error = exchange(
            unreachable,
            &oversized,
            Duration::from_secs(1),
            Duration::from_secs(1),
        )
        .expect_err("too large to send");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// The report is sent from a `CreateProcess` detour, so a monitor that accepts and then says
    /// nothing must not hold that call for longer than the budget.
    #[test]
    fn a_silent_monitor_cannot_stall_the_exchange() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let monitor = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            // Hold the connection open, never answering, until the client has given up.
            std::thread::sleep(Duration::from_secs(3));
            drop(stream);
        });

        let started = Instant::now();
        let result = exchange(
            address,
            &Message::Registration(registration(Some("the layer failed"))),
            Duration::from_millis(500),
            Duration::from_millis(700),
        );
        let elapsed = started.elapsed();
        monitor.join().expect("monitor thread");

        assert!(result.is_err(), "a monitor that never answers is an error");
        assert!(
            elapsed < Duration::from_secs(2),
            "the budget bounds the whole exchange, took {elapsed:?}"
        );
    }

    fn info_with(reason: &[u8], reason_len: u32) -> CrashInfo {
        let mut buffer = [0u8; REASON_CAPACITY];
        let take = reason.len().min(REASON_CAPACITY);
        if let (Some(dst), Some(src)) = (buffer.get_mut(..take), reason.get(..take)) {
            dst.copy_from_slice(src);
        }
        CrashInfo {
            thread_id: 0,
            kind: KIND_INIT_FAILURE,
            exception_pointers: 0,
            reason_len,
            reason: buffer,
        }
    }

    #[test]
    fn read_reason_reads_the_written_prefix() {
        let text = b"parent pid=19580 (node.exe) dead";
        assert_eq!(
            read_reason(&info_with(text, text.len() as u32)),
            "parent pid=19580 (node.exe) dead"
        );
    }

    #[test]
    fn read_reason_clamps_an_oversized_length() {
        // A length past the buffer must clamp to the capacity, not read out of bounds.
        let reason = read_reason(&info_with(b"hello", u32::MAX));
        assert_eq!(reason.len(), REASON_CAPACITY);
        assert!(reason.starts_with("hello"));
    }

    #[test]
    fn read_reason_is_lossy_on_invalid_utf8() {
        let bytes = [0xFF, 0xFE, b'x'];
        let reason = read_reason(&info_with(&bytes, bytes.len() as u32));
        assert!(reason.ends_with('x'));
    }

    #[test]
    fn read_reason_zero_length_is_empty() {
        assert_eq!(read_reason(&info_with(b"ignored", 0)), "");
    }
}
