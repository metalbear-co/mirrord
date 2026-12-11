use std::{fs::OpenOptions, future::Future, ops::Not, path::Path};

use futures::StreamExt;
use miette::{Diagnostic, JSONReportHandler, ReportHandler, set_hook};
use mirrord_config::LayerConfig;
use mirrord_up::OutputFormat;
use tokio::io::AsyncWriteExt;
use tokio_stream::Stream;
use tracing_subscriber::{EnvFilter, prelude::*};

use crate::{
    config::Commands,
    error::{CliError, ExternalProxyError, InternalProxyError},
};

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

    if do_init {
        tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_file(true)
                    .with_line_number(true)
                    .with_ansi(false)
                    .pretty(),
            )
            .with(
                tracing_subscriber::EnvFilter::builder()
                    .with_env_var("MIRRORD_LOG")
                    .from_env_lossy(),
            )
            .init();
    }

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

    /// A kind of line a log file may keep or leave out.
    #[derive(Clone, Copy, Debug)]
    enum Line {
        MirrordInfo,
        OtherCrateInfo,
        OtherCrateWarning,
        /// The kube client's line for a request going out.
        KubeRequest,
    }

    impl Line {
        /// The text every sample line carries, to find it in the file.
        const TEXT: &str = "the sample line";

        /// Logs this kind of line, with the target the real lines have.
        fn log(self) {
            match self {
                Line::MirrordInfo => tracing::info!(target: "mirrord::execution", "{}", Self::TEXT),
                Line::OtherCrateInfo => tracing::info!(target: "hyper::client", "{}", Self::TEXT),
                Line::OtherCrateWarning => {
                    tracing::warn!(target: "hyper::client", "{}", Self::TEXT)
                }
                Line::KubeRequest => {
                    tracing::debug!(target: "kube_client::client::builder", "{}", Self::TEXT)
                }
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

    /// The internal proxy's log keeps the kube client's request lines by default, next to
    /// mirrord's `info` lines and every crate's warnings.
    #[rstest]
    // What the internal proxy log always kept.
    #[case::mirrord_info(Line::MirrordInfo, Kept::Yes)]
    // Credential time vs cluster time.
    #[case::kube_requests(Line::KubeRequest, Kept::Yes)]
    // What the internal proxy log always kept.
    #[case::other_crates_warnings(Line::OtherCrateWarning, Kept::Yes)]
    // Other crates' chatter stays out.
    #[case::other_crates_info(Line::OtherCrateInfo, Kept::No)]
    fn the_internal_proxy_log_keeps_kube_requests_by_default(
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
