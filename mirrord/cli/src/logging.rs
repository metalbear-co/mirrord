#[cfg(windows)]
use std::{fs::File, io, path::PathBuf, sync::OnceLock};
use std::{fs::OpenOptions, future::Future, ops::Not, path::Path};

use futures::StreamExt;
use miette::{Diagnostic, JSONReportHandler, ReportHandler, set_hook};
use mirrord_config::LayerConfig;
#[cfg(windows)]
use mirrord_config::internal_proxy::KUBE_REQUESTS_LOG_DIRECTIVE;
use mirrord_up::OutputFormat;
#[cfg(windows)]
use mirrord_utils_win::diagnostics::monitor::SERVER_LOG_DIRECTIVE;
use tokio::io::AsyncWriteExt;
use tokio_stream::Stream;
#[cfg(windows)]
use tracing::Subscriber;
use tracing_subscriber::{EnvFilter, prelude::*};
#[cfg(windows)]
use tracing_subscriber::{Layer, registry::LookupSpan};

use crate::{
    config::Commands,
    error::{CliError, ExternalProxyError, InternalProxyError},
};

/// What the CLI log keeps when `MIRRORD_LOG` is not set.
///
/// The file is read later, by whoever looks into a session, so it keeps more than the quiet
/// console: every `info` line of mirrord's own crates, every crate's warnings, the kube client's
/// request lines, and the crash monitor's verdicts on each process. Those last two are `debug`,
/// and they answer what a slow or failed start needs first: was the time spent on credentials or
/// on the cluster, and how did each process end.
#[cfg(windows)]
fn cli_log_default_directives() -> String {
    format!("mirrord=info,{KUBE_REQUESTS_LOG_DIRECTIVE},{SERVER_LOG_DIRECTIVE},warn")
}

/// The CLI log this process writes to, once [`init_tracing_registry`] opened it.
#[cfg(windows)]
static CLI_LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

/// This process's CLI log (see [`open_cli_log`]), when it writes one.
#[cfg(windows)]
pub(crate) fn cli_log_file() -> Option<&'static Path> {
    CLI_LOG_FILE.get().map(PathBuf::as_path)
}

/// The CLI log could not be opened, so this run keeps none.
#[cfg(windows)]
#[derive(Debug, thiserror::Error)]
#[error("failed to open the CLI log at {}", path.display())]
struct OpenCliLogError {
    path: PathBuf,
    #[source]
    source: io::Error,
}

/// Opens the CLI log `command` writes to, if it keeps one.
///
/// On Windows, `mirrord exec` keeps one in the session's log directory, next to the layer logs.
/// Its crash monitor appends its own lines to the same file. So a run without `MIRRORD_LOG` still
/// leaves a record of where its startup went, for the crash bundle and for anyone who kept the
/// directory with `MIRRORD_LAYER_LOG_PATH`.
///
/// # Returns
///
/// The open file, or `None` for a command that keeps no CLI log.
#[cfg(windows)]
fn open_cli_log(command: &Commands) -> Result<Option<File>, OpenCliLogError> {
    let path = match command {
        Commands::Exec(_) => {
            let Some((directory, _)) = crate::execution::this_session_log_directory() else {
                return Ok(None);
            };
            let name = format!(
                "mirrord-cli_{}_pid{}.log",
                chrono::Local::now().format("%Y%m%d_%H%M%S"),
                std::process::id()
            );
            Path::new(directory).join(name)
        }
        Commands::CrashMonitor {
            log_file: Some(path),
            ..
        } => path.clone(),
        _ => return Ok(None),
    };

    // The user's `MIRRORD_LAYER_LOG_PATH` may not exist yet: the layers make it only later.
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory).map_err(|source| OpenCliLogError {
            path: path.clone(),
            source,
        })?;
    }

    // Appending, because the crash monitor writes to the same file from its own process.
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|source| OpenCliLogError {
            path: path.clone(),
            source,
        })?;
    let _ = CLI_LOG_FILE.set(path);
    Ok(Some(file))
}

/// The CLI log's sink: plain lines with a timestamp each, filtered on their own, so the console
/// stays as quiet as `MIRRORD_LOG` leaves it.
///
/// # Arguments
///
/// * `file` - the open CLI log.
/// * `mirrord_log` - the value of `MIRRORD_LOG`. When set, it replaces the defaults, as it does for
///   the layer's log file, so whoever sets it decides what every log keeps.
#[cfg(windows)]
fn cli_log_layer<S>(file: File, mirrord_log: Option<&str>) -> impl Layer<S>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    let directives = mirrord_log
        .filter(|value| value.trim().is_empty().not())
        .map(str::to_owned)
        .unwrap_or_else(cli_log_default_directives);

    tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_writer(file)
        .with_filter(EnvFilter::builder().parse_lossy(directives))
}

/// Commands usually called from the IDE plugins, which parse the final error as JSON.
pub(crate) fn reports_json_errors(command: &Commands) -> bool {
    matches!(
        command,
        Commands::ListTargets(_) | Commands::ExtensionExec(_) | Commands::ExtensionContainer(_)
    )
}

/// The handler [`report_errors_as_json`] installs, for every error the process reports.
fn json_report_handler(_: &(dyn Diagnostic + 'static)) -> Box<dyn ReportHandler> {
    Box::new(JSONReportHandler::new())
}

/// Makes the process's final error print as miette's JSON report, for a reader that parses it.
fn report_errors_as_json() {
    // Fails only when a hook is installed already, which then reports the error instead.
    let _ = set_hook(Box::new(json_report_handler));
}

/// Tries to initialize tracing in the current process.
pub async fn init_tracing_registry(
    command: &Commands,
    watch: drain::Watch,
) -> Result<(), CliError> {
    // Choose the error format separately: the caller parses stderr regardless of the log sink.
    let ide_errors = reports_json_errors(command);
    if ide_errors
        || (matches!(command, Commands::Exec(_) | Commands::Container(_))
            && OutputFormat::of_session() == OutputFormat::Json)
    {
        report_errors_as_json();
    }

    // Logging to the mirrord-console always takes precedence.
    if let Ok(console_addr) = std::env::var("MIRRORD_CONSOLE_ADDR") {
        mirrord_console::init_async_logger(&console_addr, watch.clone(), 124).await?;

        return Ok(());
    }

    let do_init = match command {
        // These commands are usually called from the plugins.
        //
        // They should log only when explicitly instructed.
        _ if ide_errors => std::env::var("MIRRORD_FORCE_LOG")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(false),

        // Proxies initialize tracing independently, after log file setup.
        Commands::InternalProxy { .. } | Commands::ExternalProxy { .. } => false,

        _ => true,
    };

    if do_init.not() {
        return Ok(());
    }

    // Each sink has its own filter: one on the registry would hold the file to the console's.
    let registry = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_file(true)
            .with_line_number(true)
            .with_ansi(false)
            .pretty()
            .with_filter(
                tracing_subscriber::EnvFilter::builder()
                    .with_env_var("MIRRORD_LOG")
                    .from_env_lossy(),
            ),
    );

    #[cfg(windows)]
    {
        let (cli_log, open_error) = match open_cli_log(command) {
            Ok(file) => (file, None),
            Err(error) => (None, Some(error)),
        };
        let mirrord_log = std::env::var("MIRRORD_LOG").ok();
        registry
            .with(cli_log.map(|file| cli_log_layer(file, mirrord_log.as_deref())))
            .init();

        if let Some(error) = open_error {
            tracing::warn!(%error, cause = %error.source, "this run keeps no CLI log");
        }
    }

    #[cfg(not(windows))]
    registry.init();

    Ok(())
}

/// Initializes mirrord intproxy/extproxy tracing registry.
///
/// Fails if the specified log file cannot be opened/created for writing.
///
/// # Log format
///
/// Proxies output logs in JSON, which is not really human-readable.
/// However, it allows us to use some nice tools, like [hl](https://github.com/pamburus/hl).
async fn init_proxy_tracing_registry(
    log_destination: &Path,
    log_level: &str,
    json_log: bool,
) -> std::io::Result<()> {
    if std::env::var("MIRRORD_CONSOLE_ADDR").is_ok() {
        return Ok(());
    }

    if let Some(parent) = log_destination.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let output_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_destination)?;

    let env_filter = EnvFilter::builder().parse_lossy(log_level);

    let fmt_layer_base = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_file(true)
        .with_line_number(true)
        .with_writer(output_file);
    let fmt_layer = if json_log {
        fmt_layer_base.json().boxed()
    } else {
        fmt_layer_base.pretty().boxed()
    };

    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(env_filter)
        .init();

    Ok(())
}

pub async fn init_intproxy_tracing_registry(
    config: &LayerConfig,
) -> Result<(), InternalProxyError> {
    if crate::util::intproxy_container_mode().not() {
        init_proxy_tracing_registry(
            &config.internal_proxy.log_destination,
            &config.internal_proxy.log_level,
            config.internal_proxy.json_log,
        )
        .await
        .map_err(|fail| {
            InternalProxyError::OpenLogFile(
                config
                    .internal_proxy
                    .log_destination
                    .to_string_lossy()
                    .to_string(),
                fail,
            )
        })
    } else {
        // When the intproxy runs in a sidecar container, it logs directly to stderr.
        // The logs are then piped to the log file on the host.

        let env_filter = EnvFilter::builder().parse_lossy(&config.internal_proxy.log_level);

        let fmt_layer_base = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_file(true)
            .with_line_number(true)
            .with_writer(std::io::stderr);
        let fmt_layer = if config.internal_proxy.json_log {
            fmt_layer_base.json().boxed()
        } else {
            fmt_layer_base.pretty().boxed()
        };

        tracing_subscriber::registry()
            .with(fmt_layer)
            .with(env_filter)
            .init();

        Ok(())
    }
}

pub async fn init_extproxy_tracing_registry(
    config: &LayerConfig,
) -> Result<(), ExternalProxyError> {
    let log_destination = &config.external_proxy.log_destination;
    init_proxy_tracing_registry(
        log_destination,
        &config.external_proxy.log_level,
        config.external_proxy.json_log,
    )
    .await
    .map_err(|fail| {
        ExternalProxyError::OpenLogFile(log_destination.to_string_lossy().to_string(), fail)
    })
}

pub async fn pipe_intproxy_sidecar_logs<'s, S>(
    config: &LayerConfig,
    stream: S,
) -> Result<impl Future<Output = ()> + 's + use<'s, S>, InternalProxyError>
where
    S: Stream<Item = std::io::Result<String>> + 's,
{
    let log_destination = &config.internal_proxy.log_destination;

    if let Some(parent) = log_destination.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            InternalProxyError::OpenLogFile(log_destination.to_string_lossy().to_string(), error)
        })?;
    }

    let mut output_file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_destination)
        .await
        .map_err(|fail| {
            InternalProxyError::OpenLogFile(log_destination.to_string_lossy().to_string(), fail)
        })?;

    Ok(async move {
        let mut stream = std::pin::pin!(stream);

        while let Some(line) = stream.next().await {
            let result: std::io::Result<()> = async {
                output_file.write_all(line?.as_bytes()).await?;
                output_file.write_u8(b'\n').await?;

                output_file.flush().await?;

                Ok(())
            }
            .await;

            if let Err(error) = result {
                tracing::error!(?error, "unable to pipe logs from intproxy");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use mirrord_config::{LayerConfig, config::ConfigContext};
    use rstest::rstest;
    use tracing_subscriber::{EnvFilter, Layer, Registry, prelude::*};

    #[cfg(windows)]
    use super::cli_log_layer;

    /// A kind of line a log file may keep or leave out.
    #[derive(Clone, Copy, Debug)]
    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "only the CLI log's tests log these")
    )]
    enum Line {
        MirrordInfo,
        MirrordDebug,
        OtherCrateInfo,
        OtherCrateWarning,
        /// The kube client's line for a request going out.
        KubeRequest,
        /// The crash monitor's verdict on how a process ended.
        MonitorVerdict,
    }

    impl Line {
        /// The text every sample line carries, to find it in the file.
        const TEXT: &str = "the sample line";

        /// Logs this kind of line, with the target the real lines have.
        fn log(self) {
            match self {
                Line::MirrordInfo => tracing::info!(target: "mirrord::execution", "{}", Self::TEXT),
                Line::MirrordDebug => {
                    tracing::debug!(target: "mirrord::execution", "{}", Self::TEXT)
                }
                Line::OtherCrateInfo => tracing::info!(target: "hyper::client", "{}", Self::TEXT),
                Line::OtherCrateWarning => {
                    tracing::warn!(target: "hyper::client", "{}", Self::TEXT)
                }
                Line::KubeRequest => {
                    tracing::debug!(target: "kube_client::client::builder", "{}", Self::TEXT)
                }
                Line::MonitorVerdict => tracing::debug!(
                    target: "mirrord_utils_win::diagnostics::monitor::server",
                    "{}",
                    Self::TEXT
                ),
            }
        }
    }

    /// Whether a log file keeps a line.
    #[derive(Debug, PartialEq)]
    enum Kept {
        Yes,
        No,
    }

    /// Whether the sink `sink` builds around a file writes `line` to it.
    fn kept_by<L>(sink: impl FnOnce(File) -> L, line: Line) -> Kept
    where
        L: Layer<Registry> + Send + Sync + 'static,
    {
        let log = tempfile::NamedTempFile::new().expect("a temp file for the log");
        let file = log.reopen().expect("the temp file opens again");
        tracing::subscriber::with_default(tracing_subscriber::registry().with(sink(file)), || {
            line.log()
        });

        let text = std::fs::read_to_string(log.path()).expect("the log reads back");
        if text.contains(Line::TEXT) {
            Kept::Yes
        } else {
            Kept::No
        }
    }

    /// Without `MIRRORD_LOG`, the CLI log keeps mirrord's `info` lines and the few `debug` lines
    /// that explain a slow or failed start. `MIRRORD_LOG` replaces that default, as it does for
    /// the layer's log file.
    #[cfg(windows)]
    #[rstest]
    // What every default run keeps.
    #[case::mirrord_info(Line::MirrordInfo, None, Kept::Yes)]
    // mirrord's own `debug` stays out, to keep the file small.
    #[case::mirrord_debug(Line::MirrordDebug, None, Kept::No)]
    // Other crates' chatter stays out.
    #[case::other_crates_info(Line::OtherCrateInfo, None, Kept::No)]
    // Their warnings don't.
    #[case::other_crates_warnings(Line::OtherCrateWarning, None, Kept::Yes)]
    // Credential time vs cluster time.
    #[case::kube_requests(Line::KubeRequest, None, Kept::Yes)]
    // How each process of the session ended.
    #[case::monitor_verdicts(Line::MonitorVerdict, None, Kept::Yes)]
    // An empty value is no setting at all.
    #[case::empty_mirrord_log(Line::MirrordInfo, Some(""), Kept::Yes)]
    // A setting adds what it names.
    #[case::mirrord_log_adds(Line::MirrordDebug, Some("mirrord=debug"), Kept::Yes)]
    // The odd one out: a setting that leaves the kube client out drops its lines too.
    #[case::mirrord_log_replaces(Line::KubeRequest, Some("mirrord=debug"), Kept::No)]
    fn the_cli_log_keeps_its_default_lines_unless_mirrord_log_is_set(
        #[case] line: Line,
        #[case] mirrord_log: Option<&str>,
        #[case] expected: Kept,
    ) {
        assert_eq!(
            kept_by(|file| cli_log_layer(file, mirrord_log), line),
            expected,
            "a {line:?} line with MIRRORD_LOG={mirrord_log:?}"
        );
    }

    /// On Windows the internal proxy's log keeps the kube client's request lines by default, next
    /// to mirrord's `info` lines and every crate's warnings. Linux and macOS keep the old default.
    #[rstest]
    // What the internal proxy log always kept.
    #[case::mirrord_info(Line::MirrordInfo, Kept::Yes)]
    // Credential time vs cluster time, on Windows only.
    #[case::kube_requests(Line::KubeRequest, if cfg!(windows) { Kept::Yes } else { Kept::No })]
    // What the internal proxy log always kept.
    #[case::other_crates_warnings(Line::OtherCrateWarning, Kept::Yes)]
    // Other crates' chatter stays out.
    #[case::other_crates_info(Line::OtherCrateInfo, Kept::No)]
    fn the_internal_proxy_log_keeps_kube_requests_by_default_on_windows(
        #[case] line: Line,
        #[case] expected: Kept,
    ) {
        let config = LayerConfig::resolve(&mut ConfigContext::default().strict_env(true))
            .expect("the default config resolves");
        let filter = EnvFilter::builder().parse_lossy(&config.internal_proxy.log_level);

        assert_eq!(
            kept_by(
                |file| tracing_subscriber::fmt::layer()
                    .with_writer(file)
                    .with_filter(filter),
                line
            ),
            expected,
            "a {line:?} line with the default log_level {:?}",
            config.internal_proxy.log_level
        );
    }
}
