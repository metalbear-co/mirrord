//! The internal `mirrord crash-monitor` subcommand.
//!
//! One monitor runs per session on Windows. It accepts layer registrations over TCP, writes an
//! out-of-process minidump when a registered process signals a crash, and logs the exit code when a
//! registered process dies with no handler firing (the external-kill case).
//!
//! The heavy lifting lives in [`mirrord_utils_win::diagnostics::monitor`]. This module only binds
//! the socket, reports its address to the parent CLI, and runs the server.
//!
//! NOTE: more of the Windows-specific plumbing that still lives in the CLI (for instance next to
//! the UI/token code) should migrate into `utils-win`, so platform logic has a single home instead
//! of being spread across the CLI.

use std::{
    fs::File,
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::Arc,
};

use mirrord_config::MIRRORD_CRASH_EPHEMERAL_DIR;
use mirrord_utils_win::diagnostics::{
    crash_dir, full_memory_dump,
    monitor::{MonitorConfig, serve},
    report::{LogWriter, SessionLog},
};
use tracing_subscriber::EnvFilter;

use crate::error::{CliError, CliResult};

/// The logs of mirrord's own processes in this session, as the CLI named them when it spawned the
/// monitor.
pub(crate) struct MirrordLogs {
    /// The CLI's log, which the monitor writes to as well.
    pub(crate) cli: Option<PathBuf>,
    /// The internal proxy's log.
    pub(crate) intproxy: Option<PathBuf>,
    /// Where the session's part of [`MirrordLogs::intproxy`] starts.
    pub(crate) intproxy_start: u64,
}

impl MirrordLogs {
    /// The logs, opened for the crash bundle. One that does not exist is left out quietly, and one
    /// that exists but does not open is left out with a warning.
    fn open(self) -> Vec<SessionLog> {
        [(self.cli, 0), (self.intproxy, self.intproxy_start)]
            .into_iter()
            .filter_map(|(path, start)| open_mirrord_log(&path?, start))
            .collect()
    }
}

/// Opens one of mirrord's own logs for the crash bundle.
///
/// It is opened now and held open, as the layers' logs are, so the bundle reads the file the CLI
/// named, whatever is at that path by the time something crashes.
fn open_mirrord_log(path: &Path, start: u64) -> Option<SessionLog> {
    let file = match File::open(path) {
        Ok(file) => file,
        // No file is no log to miss: a session with no internal proxy of its own (a test that
        // sets `MIRRORD_TEST_INTPROXY_ADDR`) never writes one.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(
                path = %path.display(),
                "crash monitor: no such log of mirrord's own to bundle"
            );
            return None;
        }
        Err(error) => {
            tracing::warn!(
                %error,
                path = %path.display(),
                "crash monitor: a log of mirrord's own will be missing from crash bundles"
            );
            return None;
        }
    };
    Some(SessionLog {
        name: path.file_name()?.to_string_lossy().into_owned(),
        file: Arc::new(file),
        start,
        writer: LogWriter::Mirrord,
    })
}

/// Runs the crash-dump monitor until the session ends.
///
/// It binds a localhost registration socket, prints the bound address to stdout for the parent CLI
/// to forward to the layers, then serves on a blocking task.
///
/// # Arguments
///
/// * `port` - the registration port. `0` binds an ephemeral port.
/// * `root_pid` - the root CLI process id, recorded for the process-tree report.
/// * `mirrord_logs` - the logs of mirrord's own processes, which every crash bundle carries.
#[mirrord_macros::boxed_future]
pub(crate) async fn monitor(port: u16, root_pid: u32, mirrord_logs: MirrordLogs) -> CliResult<()> {
    init_tracing();

    let listener = TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port))
        .map_err(|error| CliError::CrashMonitorError(format!("failed to bind: {error}")))?;
    let address = listener.local_addr().map_err(|error| {
        CliError::CrashMonitorError(format!("failed to read local address: {error}"))
    })?;

    // The parent CLI reads this line off our stdout and forwards it to the layers.
    let mut stdout = io::stdout();
    writeln!(stdout, "{address}")
        .and_then(|()| stdout.flush())
        .map_err(|error| {
            CliError::CrashMonitorError(format!("failed to write address: {error}"))
        })?;

    let config = MonitorConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        dump_directory: crash_dir(),
        full_memory: full_memory_dump(),
        // The CLI sets this when it made an ephemeral session dir; the monitor removes it on a
        // clean exit.
        ephemeral: std::env::var_os(MIRRORD_CRASH_EPHEMERAL_DIR).is_some(),
        mirrord_logs: mirrord_logs.open(),
    };

    tracing::info!(%address, root_pid, "crash monitor started");

    tokio::task::spawn_blocking(move || serve(listener, root_pid, config))
        .await
        .map_err(|error| CliError::CrashMonitorError(format!("monitor task failed: {error}")))?
        .map_err(|error| CliError::CrashMonitorError(format!("monitor server error: {error}")))?;

    Ok(())
}

/// Sets up a stderr tracing subscriber for the monitor process.
///
/// The monitor's stderr is inherited by the parent, so these lines appear in the user's console.
fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .try_init();
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rstest::rstest;
    use tracing_subscriber::{filter::LevelFilter, prelude::*};

    use super::open_mirrord_log;

    /// A log path the CLI may name, by what is there when the monitor starts.
    #[derive(Debug)]
    enum Named {
        /// No file: no internal proxy started, so none wrote its log.
        Missing,
        /// Something that exists but doesn't open as a file.
        Unopenable,
    }

    /// Whether opening a log warned.
    #[derive(Debug, PartialEq)]
    enum Warned {
        Yes,
        No,
    }

    /// The path for `named`, inside `directory`.
    fn path_of(named: &Named, directory: &Path) -> PathBuf {
        match named {
            Named::Missing => directory.join("mirrord-intproxy-1-missing.log"),
            Named::Unopenable => directory.to_path_buf(),
        }
    }

    /// A log that isn't there is no log to miss, so it's left out quietly. One that is there but
    /// doesn't open is a log the bundle will lack, so that still warns.
    #[rstest]
    // A session without its own internal proxy, like one with `MIRRORD_TEST_INTPROXY_ADDR`.
    #[case::missing(Named::Missing, Warned::No)]
    // A directory, which `File::open` refuses on Windows.
    #[case::unopenable(Named::Unopenable, Warned::Yes)]
    fn only_a_log_that_exists_but_does_not_open_warns(
        #[case] named: Named,
        #[case] expected: Warned,
    ) {
        let directory = tempfile::tempdir().expect("a temp directory");
        let path = path_of(&named, directory.path());
        let warnings = tempfile::NamedTempFile::new().expect("a temp file for the warnings");
        let writer = warnings.reopen().expect("the temp file opens again");
        let subscriber = tracing_subscriber::registry().with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_filter(LevelFilter::WARN),
        );

        let opened = tracing::subscriber::with_default(subscriber, || open_mirrord_log(&path, 0));

        assert!(opened.is_none(), "{named:?} gives no log to bundle");
        let text = std::fs::read_to_string(warnings.path()).expect("the warnings read back");
        let warned = if text.is_empty() {
            Warned::No
        } else {
            Warned::Yes
        };
        assert_eq!(warned, expected, "{named:?} logged: {text:?}");
    }
}
