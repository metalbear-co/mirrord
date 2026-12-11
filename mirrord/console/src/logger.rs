use std::{
    cell::Cell,
    fmt,
    io::{BufWriter, ErrorKind},
    mem,
    net::{Shutdown, TcpStream},
    sync::{
        Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use log::LevelFilter;
use mirrord_intproxy_protocol::codec::{self, CodecError, SyncDecoder, SyncEncoder};
#[cfg(windows)]
use winapi::um::errhandlingapi::{GetLastError, SetLastError};

use crate::{
    error::{ConsoleError, Result},
    protocol::{
        CONTEXT_VERSION, ContextAccepted, ContextRecord, EncodableLevel, Hello, Metadata, Record,
        RecordContext,
    },
};

/// How long one write to the console may block before the console counts as gone.
///
/// Records are sent on the thread that logs them, which inside the layer is usually one of the
/// application's own threads, in the middle of a hook. A console that stops reading must not
/// stall the application, so a write that blocks this long fails, and the logger stops sending.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long [`ConsoleLogger::connect_early`] waits for the console to answer
/// [`Record::context_offer`].
///
/// A console answers as soon as it reads the offer, one round trip after it was sent. An older
/// console never answers, and the records logged during this wait reach it
/// only after it, so a process that exits sooner loses them. Kept short for that reason: a slower
/// console just gets plain records.
const CONTEXT_OFFER_TIMEOUT: Duration = Duration::from_millis(50);

/// Most bytes of messages an early logger keeps before it connects.
///
/// A hooked PowerShell that starts, prints and exits logs about 112 KB at trace level, so this
/// holds the early lines many times over. It bounds the memory of a process whose console is slow
/// to accept.
const EARLY_RECORDS_CAPACITY: usize = 1 << 20;

type Encoder = SyncEncoder<ContextRecord, BufWriter<TcpStream>>;

/// The logger [`init_early_logger`] installed, for [`connect_early_logger`] to connect.
static EARLY_LOGGER: OnceLock<&'static ConsoleLogger> = OnceLock::new();

/// Whether records carry their [`RecordContext`], which only a console that accepted it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContextMode {
    Sent,
    Omitted,
}

impl ContextMode {
    fn record(self, record: Record, context: RecordContext) -> ContextRecord {
        let context = match self {
            Self::Sent => Some(context),
            Self::Omitted => None,
        };
        ContextRecord { record, context }
    }
}

/// The records an early logger keeps until it connects, in the order they were logged.
#[derive(Default)]
struct EarlyRecords {
    records: Vec<(Record, RecordContext)>,
    /// Bytes of message and target in `records`, held under [`EARLY_RECORDS_CAPACITY`].
    bytes: usize,
    /// Records that did not fit.
    dropped: usize,
}

impl EarlyRecords {
    fn push(&mut self, record: Record, context: RecordContext) {
        let size = record.message.len() + record.metadata.target.len();
        if self.bytes + size > EARLY_RECORDS_CAPACITY {
            self.dropped += 1;
            return;
        }

        self.bytes += size;
        self.records.push((record, context));
    }

    fn is_empty(&self) -> bool {
        self.records.is_empty() && self.dropped == 0
    }
}

/// Where [`ConsoleLogger`] puts a record.
enum Sink {
    /// Not connected yet: records wait in memory for [`ConsoleLogger::connect_early`].
    Early(EarlyRecords),
    /// Connected: each record is sent on the thread that logs it.
    Connected {
        encoder: Encoder,
        context: ContextMode,
    },
    /// An early logger whose console could not be reached: records are dropped.
    Closed,
}

/// Writes one line where the user can see it, without anything that is unsafe inside a hook.
///
/// The logger calls it once, when it stops sending. The layer passes its own stderr writer, which
/// takes no lock and touches no Rust thread state.
pub type Report = fn(fmt::Arguments<'_>);

thread_local! {
    /// Set while this thread is inside the logger.
    ///
    /// A blocking socket write can run APCs on the writing thread, and an APC that calls a hooked
    /// API logs again, from inside the logger, on the same thread. That call would wait forever
    /// for the encoder lock its own thread holds, so it drops its record instead.
    ///
    /// `const` and without `Drop`, so reading it registers no destructor and stays valid while
    /// the thread is torn down.
    static IN_LOGGER: Cell<bool> = const { Cell::new(false) };
}

/// Keeps the thread's last error across a call into the logger.
///
/// Inside the layer the logger runs in the middle of a hook, often after the hooked API has set
/// the error its caller reads next. Sending a record writes to a socket, which sets it again.
#[cfg(windows)]
struct LastErrorGuard(u32);

#[cfg(windows)]
impl LastErrorGuard {
    fn save() -> Self {
        Self(unsafe { GetLastError() })
    }
}

#[cfg(windows)]
impl Drop for LastErrorGuard {
    fn drop(&mut self) {
        unsafe { SetLastError(self.0) };
    }
}

/// Marks this thread as inside the logger until dropped.
struct ReentryGuard;

impl ReentryGuard {
    /// # Returns
    ///
    /// `None` when this thread is already inside the logger, or can no longer reach its
    /// thread-local storage.
    fn enter() -> Option<Self> {
        let entered = IN_LOGGER.try_with(|inside| !inside.replace(true)).ok()?;
        entered.then_some(Self)
    }
}

impl Drop for ReentryGuard {
    fn drop(&mut self) {
        let _ = IN_LOGGER.try_with(|inside| inside.set(false));
    }
}

/// Console logger that sends log messages to the console app using
/// [`codec`]. It does not use any additional threads, but simply
/// sends the log records through a [`SyncEncoder`].
///
/// A failed write disconnects it for good: the stream is in an unknown state after a partial or
/// timed-out write, and retrying would cost every later record another [`WRITE_TIMEOUT`]. The
/// first failure shuts the socket down, so the console sees the session end, and writes one line
/// through the [`Report`] it was given.
///
/// Records logged after that are dropped. Nothing takes over from inside the logger: switching to
/// file or stderr sinks there would open files and install a subscriber in the middle of
/// whatever hook happened to log.
///
/// An early logger (see [`init_early_logger`]) is installed before it can connect, and keeps
/// every record in memory until [`ConsoleLogger::connect_early`] sends them to the console.
pub struct ConsoleLogger {
    sink: Mutex<Sink>,
    /// Second handle to the encoder's socket, so a failure can shut it down without the lock.
    /// Set once the logger is connected.
    stream: OnceLock<TcpStream>,
    disconnected: AtomicBool,
    report: Report,
}

impl ConsoleLogger {
    /// Connects to the console at `address` and sends it the [`Hello`] message.
    ///
    /// Its records carry no [`RecordContext`]: offering it means waiting for the console's
    /// answer, on whichever thread connects.
    ///
    /// # Arguments
    ///
    /// * `address` - where the console listens.
    /// * `report` - called once, if the logger later stops sending.
    ///
    /// # Errors
    ///
    /// Fails when the console cannot be reached, or when it does not take the hello within
    /// [`WRITE_TIMEOUT`].
    pub fn connect(address: &str, report: Report) -> Result<Self> {
        let stream = open_stream(address)?;

        Ok(Self {
            stream: OnceLock::from(stream.try_clone()?),
            sink: Mutex::new(Sink::Connected {
                encoder: SyncEncoder::new(BufWriter::new(stream)),
                context: ContextMode::Omitted,
            }),
            disconnected: AtomicBool::new(false),
            report,
        })
    }

    /// A logger that keeps its records in memory until [`ConsoleLogger::connect_early`].
    ///
    /// # Arguments
    ///
    /// * `report` - called once, if the logger later stops sending.
    pub fn early(report: Report) -> Self {
        Self {
            sink: Mutex::new(Sink::Early(EarlyRecords::default())),
            stream: OnceLock::new(),
            disconnected: AtomicBool::new(false),
            report,
        }
    }

    /// Connects an early logger to the console at `address`, and sends it every record kept so
    /// far before any record logged later.
    ///
    /// Each record carries its [`RecordContext`], the time it was logged, when the console
    /// accepts it. Blocks until the console has every kept record, so callers run it on a thread
    /// of their own.
    ///
    /// The records are sent outside the lock, in turns: a record logged meanwhile waits for the
    /// next turn. The logger sends directly only once a turn finds nothing left, so the console
    /// gets every record once, in the order they were logged.
    ///
    /// # Errors
    ///
    /// Fails, and drops every kept record, when the console cannot be reached, or when this is
    /// not an early logger waiting to connect. A console that fails after it was reached
    /// disconnects the logger as a failed write would, and is reported through its [`Report`].
    pub fn connect_early(&self, address: &str) -> Result<()> {
        if !matches!(self.lock_sink().as_deref(), Some(Sink::Early(_))) {
            return Err(ConsoleError::NotEarly);
        }

        let connected = open_stream(address).and_then(|stream| {
            let context = offer_context(&stream)?;
            Ok((stream, context))
        });
        let (stream, context) = match connected {
            Ok(connected) => connected,
            Err(error) => {
                self.disconnected.store(true, Ordering::Release);
                if let Some(mut sink) = self.lock_sink() {
                    *sink = Sink::Closed;
                }
                return Err(error);
            }
        };

        // A failed clone leaves only the failing write to end the connection.
        if let Ok(shutdown_handle) = stream.try_clone() {
            let _ = self.stream.set(shutdown_handle);
        }
        let mut encoder = SyncEncoder::new(BufWriter::new(stream));

        loop {
            let turn = {
                let Some(mut sink) = self.lock_sink() else {
                    return Ok(());
                };
                match &mut *sink {
                    Sink::Early(early) if early.is_empty() => {
                        *sink = Sink::Connected { encoder, context };
                        return Ok(());
                    }
                    Sink::Early(early) => mem::take(early),
                    Sink::Connected { .. } | Sink::Closed => return Ok(()),
                }
            };

            if let Err(error) = send_early(&mut encoder, turn, context) {
                self.disconnect(format_args!("{error}"));
                return Ok(());
            }
        }
    }

    /// Locks the sink, or disconnects the logger when the lock is poisoned.
    fn lock_sink(&self) -> Option<MutexGuard<'_, Sink>> {
        match self.sink.lock() {
            Ok(sink) => Some(sink),
            Err(_) => {
                self.disconnect(format_args!("the logger's lock is poisoned"));
                None
            }
        }
    }

    /// Runs `send` on the sink, unless an earlier write already failed or this thread is
    /// already inside the logger (see [`IN_LOGGER`]).
    ///
    /// Any failure, including a poisoned lock, disconnects the logger.
    fn with_sink(&self, send: impl FnOnce(&mut Sink) -> codec::Result<()>) {
        let Some(_reentry) = ReentryGuard::enter() else {
            return;
        };

        if self.disconnected.load(Ordering::Acquire) {
            return;
        }

        let error = {
            let Some(mut sink) = self.lock_sink() else {
                return;
            };

            // Another thread may have failed while this one waited for the lock.
            if self.disconnected.load(Ordering::Acquire) {
                return;
            }

            match send(&mut sink) {
                Ok(()) => return,
                Err(error) => error,
            }
        };

        self.disconnect(format_args!("{error}"));
    }

    /// Stops the logger for good.
    ///
    /// Only the first caller shuts the socket down and reports. It runs outside the sink lock,
    /// and still inside the caller's [`ReentryGuard`], so a hook reached from the report cannot
    /// log back into this logger.
    fn disconnect(&self, reason: fmt::Arguments<'_>) {
        if self.disconnected.swap(true, Ordering::AcqRel) {
            return;
        }

        if let Some(stream) = self.stream.get() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        (self.report)(format_args!(
            "mirrord-console logging stopped ({reason}), later logs from this process are dropped"
        ));
    }
}

/// Sends one turn of an early logger's kept records, and says how many did not fit.
fn send_early(
    encoder: &mut Encoder,
    early: EarlyRecords,
    context: ContextMode,
) -> codec::Result<()> {
    for (record, logged) in early.records {
        encoder.send(&context.record(record, logged))?;
    }

    if early.dropped > 0 {
        let dropped = Record {
            metadata: Metadata {
                level: EncodableLevel::Warn,
                target: "mirrord_console::logger".to_owned(),
            },
            message: format!(
                "{} records logged before mirrord-console was reached were dropped, past the \
                 {EARLY_RECORDS_CAPACITY} bytes kept",
                early.dropped
            ),
            module_path: None,
            file: None,
            line: None,
        };
        encoder.send(&context.record(dropped, RecordContext::now()))?;
    }

    encoder.flush()
}

impl log::Log for ConsoleLogger {
    /// Returns true if the log is generated by mirrord code.
    /// We can have this more fine-grained and also inclusive but
    /// be aware that you might get into a recursive scenario if you let
    /// other module logs slide in.
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.target().contains("mirrord")
    }

    /// Serialize the logs into our protocol then send it over the wire, or keep them until the
    /// logger connects.
    fn log(&self, record: &log::Record) {
        #[cfg(windows)]
        let _last_error = LastErrorGuard::save();

        if self.enabled(record.metadata()) {
            let logged = RecordContext::now();
            let msg = Record::from(record);

            self.with_sink(|sink| match sink {
                Sink::Early(early) => {
                    early.push(msg, logged);
                    Ok(())
                }
                Sink::Connected { encoder, context } => {
                    encoder.send(&context.record(msg, logged))?;
                    // Crucial for getting as many of the most interesting logs as possible right
                    // before the process exits.
                    encoder.flush()
                }
                Sink::Closed => Ok(()),
            });
        }
    }

    fn flush(&self) {
        #[cfg(windows)]
        let _last_error = LastErrorGuard::save();

        self.with_sink(|sink| match sink {
            Sink::Connected { encoder, .. } => encoder.flush(),
            Sink::Early(_) | Sink::Closed => Ok(()),
        });
    }
}

/// Connects to the console at `address`, and sends the [`Hello`] message.
fn open_stream(address: &str) -> Result<TcpStream> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

    let mut encoder: SyncEncoder<Hello, &mut TcpStream> = SyncEncoder::new(&mut stream);
    encoder.send(&Hello::from_env())?;

    Ok(stream)
}

/// Offers [`RecordContext`] to the console, and waits up to [`CONTEXT_OFFER_TIMEOUT`] for it to
/// accept.
///
/// # Returns
///
/// [`ContextMode::Omitted`] for a console that does not answer in time, which an older console
/// never does.
fn offer_context(stream: &TcpStream) -> Result<ContextMode> {
    SyncEncoder::<Record, &TcpStream>::new(stream).send(&Record::context_offer())?;

    stream.set_read_timeout(Some(CONTEXT_OFFER_TIMEOUT))?;
    let answer = SyncDecoder::<ContextAccepted, &TcpStream>::new(stream).receive();
    // Nothing reads from the console after this.
    stream.set_read_timeout(None)?;

    match answer {
        Ok(Some(accepted)) if accepted.version >= CONTEXT_VERSION => Ok(ContextMode::Sent),
        Ok(_) => Ok(ContextMode::Omitted),
        Err(CodecError::IoError(error))
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            Ok(ContextMode::Omitted)
        }
        Err(error) => Err(error.into()),
    }
}

/// Initializes the [`ConsoleLogger`] and sets the global logger to use it.
///
/// # Arguments
///
/// * `address` - where the console listens.
/// * `report` - called once, if the logger later stops sending. See [`ConsoleLogger`].
pub fn init_logger(address: &str, report: Report) -> Result<()> {
    let logger = ConsoleLogger::connect(address, report)?;

    log::set_boxed_logger(Box::new(logger)).map(|()| log::set_max_level(LevelFilter::Trace))?;

    Ok(())
}

/// Sets the global logger to an early [`ConsoleLogger`], which keeps every record in memory until
/// [`connect_early_logger`] connects it.
///
/// For a process that logs long before it may open a socket: a Windows `DllMain` must not, and a
/// logger that attached only afterwards lost everything logged until then. Needs no socket, file
/// or thread, so it is safe under the loader lock.
///
/// # Arguments
///
/// * `report` - called once, if the logger later stops sending. See [`ConsoleLogger`].
pub fn init_early_logger(report: Report) -> Result<()> {
    // Lives as long as the process, as the global logger must.
    let logger: &'static ConsoleLogger = Box::leak(Box::new(ConsoleLogger::early(report)));

    log::set_logger(logger)?;
    log::set_max_level(LevelFilter::Trace);
    let _ = EARLY_LOGGER.set(logger);

    Ok(())
}

/// Connects the logger [`init_early_logger`] installed. See [`ConsoleLogger::connect_early`].
///
/// # Errors
///
/// Fails when the console cannot be reached, and when no early logger waits to connect.
pub fn connect_early_logger(address: &str) -> Result<()> {
    EARLY_LOGGER
        .get()
        .ok_or(ConsoleError::NotEarly)?
        .connect_early(address)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        net::{SocketAddr, TcpListener},
        process,
        sync::{Arc, atomic::AtomicUsize, mpsc},
        thread,
        time::{Instant, SystemTime},
    };

    use log::Log;
    #[cfg(windows)]
    use winapi::shared::winerror::WSAEADDRINUSE;

    use super::*;
    use crate::protocol::CONTEXT_OFFER_TARGET;

    /// [`Report`] for tests that do not look at the report.
    fn ignore_report(_: fmt::Arguments<'_>) {}

    /// Logs one record with `message` through `logger`.
    fn log_message(logger: &ConsoleLogger, message: &str) {
        logger.log(
            &log::Record::builder()
                .target("mirrord_console::tests")
                .level(log::Level::Info)
                .args(format_args!("{message}"))
                .build(),
        );
    }

    /// A loopback listener for the logger to connect to.
    fn console() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind console listener");
        let address = listener.local_addr().expect("console address");
        (listener, address)
    }

    /// A console that is not running is an error for the caller to handle, not a panic.
    #[test]
    fn refused_console_is_an_error() {
        let (listener, address) = console();
        drop(listener);

        assert!(ConsoleLogger::connect(&address.to_string(), ignore_report).is_err());
    }

    /// Records sent after the console went away are dropped, the logger stops trying, and it
    /// says so exactly once.
    #[test]
    fn disconnected_console_drops_records() {
        static REPORTS: AtomicUsize = AtomicUsize::new(0);

        fn count_report(_: fmt::Arguments<'_>) {
            REPORTS.fetch_add(1, Ordering::AcqRel);
        }

        let (listener, address) = console();
        let logger = ConsoleLogger::connect(&address.to_string(), count_report).expect("connect");

        let (peer, _) = listener.accept().expect("accept");
        drop(peer);
        drop(listener);

        // The first writes can still land in the socket buffer before the reset arrives.
        let start = Instant::now();
        while !logger.disconnected.load(Ordering::Acquire) && start.elapsed() < WRITE_TIMEOUT * 5 {
            log_message(&logger, "after disconnect");
            thread::sleep(Duration::from_millis(10));
        }

        assert!(logger.disconnected.load(Ordering::Acquire));
        log_message(&logger, "dropped without a panic");
        logger.flush();

        assert_eq!(REPORTS.load(Ordering::Acquire), 1);
    }

    /// A console that accepts but never reads must not block the logging thread for more than
    /// [`WRITE_TIMEOUT`] at a time, and must see the connection close once the logger gives up.
    #[test]
    fn stalled_console_does_not_block_logging() {
        let (listener, address) = console();
        let logger = ConsoleLogger::connect(&address.to_string(), ignore_report).expect("connect");
        let (mut peer, _) = listener.accept().expect("accept");

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let message = "x".repeat(1 << 20);
            while !logger.disconnected.load(Ordering::Acquire) {
                log_message(&logger, &message);
            }

            // Once disconnected, logging returns without touching the socket.
            let start = Instant::now();
            log_message(&logger, &message);
            // The logger goes back with the result, so its socket stays open unless the
            // logger itself shut it down.
            let _ = done_tx.send((start.elapsed(), logger));
        });

        let (after_disconnect, _logger) = done_rx
            .recv_timeout(WRITE_TIMEOUT * 15)
            .expect("logging blocked on a stalled console");
        assert!(after_disconnect < WRITE_TIMEOUT);

        peer.set_read_timeout(Some(WRITE_TIMEOUT * 5))
            .expect("console read timeout");
        let mut buffer = vec![0; 1 << 16];
        let closed = loop {
            match peer.read(&mut buffer) {
                Ok(0) => break true,
                Ok(_) => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break false;
                }
                Err(_) => break true,
            }
        };
        assert!(closed, "the console never saw the connection close");
    }

    /// A record logged while the same thread is already inside the logger, as an APC run during
    /// a blocking write would, is dropped instead of waiting for the lock that thread holds.
    #[test]
    fn reentrant_logging_does_not_deadlock() {
        let (listener, address) = console();
        let logger = ConsoleLogger::connect(&address.to_string(), ignore_report).expect("connect");
        let (_peer, _) = listener.accept().expect("accept");

        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            logger.with_sink(|_| {
                log_message(&logger, "logged from inside the logger");
                Ok(())
            });
            let _ = done_tx.send(logger.disconnected.load(Ordering::Acquire));
        });

        let disconnected = done_rx
            .recv_timeout(WRITE_TIMEOUT * 5)
            .expect("a nested log call deadlocked");
        assert!(!disconnected);
    }

    /// How a fake console answers the context offer.
    #[derive(Clone, Copy)]
    enum Console {
        /// Accepts the context, as this crate's console does.
        Current,
        /// Never answers, and decodes every frame as a plain [`Record`], as an older console
        /// does.
        Older,
    }

    /// A console on loopback, on a thread of its own. It reads the hello, then every record up
    /// to the one whose message is `last`.
    ///
    /// # Returns
    ///
    /// Its address, and a channel that gets the records it read, in order. The channel closes
    /// without them if a frame fails to decode.
    fn fake_console(
        kind: Console,
        last: &'static str,
    ) -> (String, mpsc::Receiver<Vec<ContextRecord>>) {
        let (listener, address) = console();
        let (records_tx, records_rx) = mpsc::channel();

        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(WRITE_TIMEOUT * 5))
                .expect("console read timeout");
            SyncDecoder::<Hello, _>::new(&stream)
                .receive()
                .expect("the hello decodes")
                .expect("the hello comes first");

            let mut records = Vec::new();
            loop {
                let received = match kind {
                    Console::Current => SyncDecoder::<ContextRecord, _>::new(&stream)
                        .receive()
                        .expect("this console decodes every frame"),
                    Console::Older => SyncDecoder::<Record, _>::new(&stream)
                        .receive()
                        .expect("an older console decodes every frame as a plain record")
                        .map(|record| ContextRecord {
                            record,
                            context: None,
                        }),
                };
                let received = received.expect("the logger closed before the last record");

                // An older console takes the offer for an ordinary record.
                if received.record.metadata.target == CONTEXT_OFFER_TARGET
                    && let Console::Current = kind
                {
                    SyncEncoder::<ContextAccepted, _>::new(&stream)
                        .send(&ContextAccepted {
                            version: CONTEXT_VERSION,
                        })
                        .expect("answer the offer");
                    continue;
                }

                let done = received.record.message == last;
                records.push(received);
                if done {
                    break;
                }
            }

            let _ = records_tx.send(records);
        });

        (address.to_string(), records_rx)
    }

    /// The messages of `records`, in order.
    fn messages(records: &[ContextRecord]) -> Vec<&str> {
        records
            .iter()
            .map(|received| received.record.message.as_str())
            .collect()
    }

    /// Records logged before the logger connects reach the console first, with the time they
    /// were logged rather than the time they were sent, and the pid that logged them.
    #[test]
    fn early_records_arrive_first_with_the_time_they_were_logged() {
        let logger = ConsoleLogger::early(ignore_report);
        log_message(&logger, "early");
        let logged_before = SystemTime::now();

        let (address, records_rx) = fake_console(Console::Current, "live");
        logger.connect_early(&address).expect("connect");
        log_message(&logger, "live");

        let records = records_rx
            .recv_timeout(WRITE_TIMEOUT * 5)
            .expect("the console read every record");
        assert_eq!(messages(&records), ["early", "live"]);

        let early = records
            .first()
            .and_then(|received| received.context)
            .expect("a console that accepted the context gets it");
        assert!(
            early.time <= logged_before,
            "the early record carries the time it was logged, not the time it was sent"
        );
        assert_eq!(early.pid, process::id());
    }

    /// Records logged while the logger connects and sends its kept records still arrive once
    /// each, in the order they were logged.
    #[test]
    fn records_logged_while_connecting_arrive_once_in_order() {
        const EARLY: usize = 2000;
        const DURING: usize = 2000;

        let logger = Arc::new(ConsoleLogger::early(ignore_report));
        for index in 0..EARLY {
            log_message(&logger, &format!("early {index}"));
        }

        let (address, records_rx) = fake_console(Console::Current, "last");
        let connecting = {
            let logger = logger.clone();
            thread::spawn(move || logger.connect_early(&address))
        };
        for index in 0..DURING {
            log_message(&logger, &format!("during {index}"));
        }
        connecting
            .join()
            .expect("connecting does not panic")
            .expect("connect");
        log_message(&logger, "last");

        let records = records_rx
            .recv_timeout(WRITE_TIMEOUT * 5)
            .expect("the console read every record");
        let expected = (0..EARLY)
            .map(|index| format!("early {index}"))
            .chain((0..DURING).map(|index| format!("during {index}")))
            .chain(["last".to_owned()])
            .collect::<Vec<_>>();
        assert_eq!(
            messages(&records),
            expected,
            "every record arrives once, in the order it was logged"
        );
    }

    /// An early logger keeps the records that fit, drops the rest, and tells the console how
    /// many it dropped.
    #[test]
    fn a_full_early_logger_says_how_many_records_it_dropped() {
        // Four fit with room to spare, the fifth and sixth do not.
        let padding = "x".repeat(EARLY_RECORDS_CAPACITY / 4 - 100);
        let logger = ConsoleLogger::early(ignore_report);
        for index in 0..6 {
            log_message(&logger, &format!("{index}{padding}"));
        }

        let (address, records_rx) = fake_console(Console::Current, "live");
        logger.connect_early(&address).expect("connect");
        log_message(&logger, "live");

        let records = records_rx
            .recv_timeout(WRITE_TIMEOUT * 5)
            .expect("the console read every record");
        let received = messages(&records);
        let kept = received
            .iter()
            .filter_map(|message| message.strip_suffix(padding.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            ["0", "1", "2", "3"],
            "the first records that fit are kept"
        );
        assert!(
            received
                .iter()
                .any(|message| message.starts_with("2 records logged before mirrord-console")),
            "the console is told how many records were dropped, got {:?}",
            received
                .iter()
                .filter(|message| !message.ends_with(padding.as_str()))
                .collect::<Vec<_>>()
        );
        assert_eq!(received.last(), Some(&"live"));
    }

    /// An older console never answers the offer, and reads every record, the kept ones too, as a
    /// plain record.
    #[test]
    fn an_older_console_gets_every_record_without_context() {
        let logger = ConsoleLogger::early(ignore_report);
        log_message(&logger, "early");

        let (address, records_rx) = fake_console(Console::Older, "live");
        logger.connect_early(&address).expect("connect");
        log_message(&logger, "live");

        let records = records_rx
            .recv_timeout(WRITE_TIMEOUT * 5)
            .expect("an older console read every record");
        let offer = Record::context_offer().message;
        assert_eq!(messages(&records), [offer.as_str(), "early", "live"]);
    }

    /// An early logger whose console cannot be reached reports it to its caller, which falls back
    /// to other sinks, and keeps nothing for a second attempt.
    #[test]
    fn an_unreachable_console_fails_the_early_logger() {
        let (listener, address) = console();
        drop(listener);
        let logger = ConsoleLogger::early(ignore_report);
        log_message(&logger, "early");

        let first = logger.connect_early(&address.to_string());
        assert!(
            matches!(first, Err(ConsoleError::Connect(_))),
            "an unreachable console is a connect error, got {first:?}"
        );

        let second = logger.connect_early(&address.to_string());
        assert!(
            matches!(second, Err(ConsoleError::NotEarly)),
            "the kept records are gone after a failed attempt, got {second:?}"
        );
    }

    /// A record sent from inside a hook leaves the caller the error the hooked API set, also
    /// when sending fails and sets an error of its own.
    #[cfg(windows)]
    #[test]
    fn logging_keeps_the_last_error() {
        const CALL_ERROR: u32 = WSAEADDRINUSE;

        let assert_kept = |log: &dyn Fn()| {
            unsafe { SetLastError(CALL_ERROR) };
            log();
            assert_eq!(unsafe { GetLastError() }, CALL_ERROR);
        };

        let (listener, address) = console();
        let logger = ConsoleLogger::connect(&address.to_string(), ignore_report).expect("connect");

        let (peer, _) = listener.accept().expect("accept");
        assert_kept(&|| log_message(&logger, "while connected"));

        drop(peer);
        drop(listener);

        // The first writes can still land in the socket buffer before the reset arrives.
        let start = Instant::now();
        while !logger.disconnected.load(Ordering::Acquire) && start.elapsed() < WRITE_TIMEOUT * 5 {
            assert_kept(&|| log_message(&logger, "after disconnect"));
            thread::sleep(Duration::from_millis(10));
        }

        assert!(logger.disconnected.load(Ordering::Acquire));
        assert_kept(&|| logger.flush());
    }
}
