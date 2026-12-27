//! The local runtime adapter for AWS Lambda targets (`mirrord lambda runtime`).
//!
//! The mirrord layer of a Lambda function delivers each invocation that this session steals as an
//! HTTP request on the invocation port. A runtime interface client (`awslambdaric`,
//! `aws-lambda-ric`, a custom `bootstrap`) can't take those: it pulls invocations from the Lambda
//! Runtime API at `AWS_LAMBDA_RUNTIME_API`. The adapter sits between the two. It runs under
//! mirrord's local layer, so its listener on the invocation port is what the session steals for,
//! and it serves the Runtime API to the user's command, which it starts as its child.
//!
//! `mirrord exec` wraps the user's command in the adapter by itself when the target's
//! environment has [`INVOCATION_PORT_ENV`].

#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::{
    env,
    ffi::OsString,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    path::PathBuf,
    process::ExitStatus,
    sync::Arc,
};

use axum::{Router, extract::DefaultBodyLimit};
use miette::Diagnostic;
use mirrord_command::resolve_tokio_command;
use thiserror::Error;
use tokio::net::TcpListener;

use crate::{config::LambdaRuntimeArgs, error::GENERAL_HELP};

mod invocation;
mod runtime_api;
#[cfg(unix)]
mod signals;

/// Set by the mirrord layer of a Lambda function, in the environment of the agent it starts, to the
/// port it delivers invocations on. It marks the target as a Lambda function.
///
/// The operator repository's `crates/mirrord-lambda-hub/src/config.rs` sets it.
pub(crate) const INVOCATION_PORT_ENV: &str = "MIRRORD_HUB_INVOCATION_PORT";

/// The layer's `MIRRORD_IGNORE_DEBUGGER_PORTS_ENV` (`mirrord_layer_lib::debugger_ports`), a
/// comma-separated list of local ports it leaves alone. The CLI doesn't link that crate on Unix.
const IGNORE_DEBUGGER_PORTS_ENV: &str = "MIRRORD_IGNORE_DEBUGGER_PORTS";

/// The largest synchronous invocation payload Lambda accepts, which bounds both an invocation's
/// event and the runtime's response.
const MAX_PAYLOAD: usize = 6 * 1024 * 1024;

#[derive(Debug, Error, Diagnostic)]
pub(crate) enum LambdaError {
    #[error("failed to listen on the invocation port {port}")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    InvocationListener {
        port: NonZeroU16,
        #[source]
        error: std::io::Error,
    },

    #[error("failed to listen for the local Runtime API")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    RuntimeApiListener(#[source] std::io::Error),

    #[error("failed to start `{program}`")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Spawn {
        program: String,
        #[source]
        error: std::io::Error,
    },

    #[error("failed to wait for `{program}`")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Wait {
        program: String,
        #[source]
        error: std::io::Error,
    },

    /// In mirror mode the session gets only a copy of each invocation, which the Lambda layer
    /// keeps offering to it until it gives up, so the local command runs the invocation over and
    /// over, and the deployed function runs it too.
    #[error(
        "an AWS Lambda target needs `feature.network.incoming.mode` set to `steal`, otherwise the \
         deployed function also runs every invocation"
    )]
    #[diagnostic(help(
        "Set `feature.network.incoming.mode` to `steal` in your mirrord config, or pass \
         `--steal`. An HTTP filter in `feature.network.incoming.http_filter` limits which \
         invocations the session takes."
    ))]
    NeedsSteal,

    #[cfg(unix)]
    #[error("failed to listen for signals")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    Signals(#[source] std::io::Error),

    #[cfg(not(target_os = "windows"))]
    #[error("failed to find the mirrord binary to run the Lambda runtime adapter")]
    #[diagnostic(help("{GENERAL_HELP}"))]
    CurrentExe(#[source] std::io::Error),
}

/// Runs `mirrord lambda runtime`: serves invocations to the user's command until it exits, then
/// exits with its status.
pub(crate) async fn runtime_command(args: LambdaRuntimeArgs) -> Result<(), LambdaError> {
    let LambdaRuntimeArgs {
        invocation_port,
        command,
    } = args;

    // Loopback with port 0 binds don't trigger a steal subscription in the layer, so the Runtime
    // API stays a private channel between this process and its child.
    let runtime_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(LambdaError::RuntimeApiListener)?;
    let runtime_address = runtime_listener
        .local_addr()
        .map_err(LambdaError::RuntimeApiListener)?;

    let invocation_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, invocation_port.get()))
        .await
        .map_err(|error| LambdaError::InvocationListener {
            port: invocation_port,
            error,
        })?;

    let invocations = Arc::new(runtime_api::Invocations::default());

    let runtime_router =
        runtime_api::router(invocations.clone()).layer(DefaultBodyLimit::max(MAX_PAYLOAD));
    tokio::spawn(async move {
        if let Err(error) = axum::serve(runtime_listener, runtime_router).await {
            tracing::warn!(%error, "The local Runtime API stopped");
        }
    });

    let invocation_router = Router::new()
        .fallback(invocation::handle)
        .with_state(invocations);
    tokio::spawn(async move {
        if let Err(error) = axum::serve(invocation_listener, invocation_router).await {
            tracing::warn!(%error, "The invocation listener stopped");
        }
    });

    let status = run_child(&command, runtime_address).await?;
    tracing::debug!(?status, "The local runtime exited");

    std::process::exit(exit_code(status));
}

/// Starts the runtime interface client with the environment Lambda would give it, and waits for
/// it to exit.
async fn run_child(
    command: &[OsString],
    runtime_address: SocketAddr,
) -> Result<ExitStatus, LambdaError> {
    let (program, program_args) = command
        .split_first()
        .expect("clap requires the command to have at least one part");
    // Only the program goes into errors: its arguments can carry credentials.
    let program_name = program.to_string_lossy().into_owned();

    let mut child = resolve_tokio_command(program);
    child
        .args(program_args)
        .env("AWS_LAMBDA_RUNTIME_API", runtime_address.to_string())
        .kill_on_drop(true);

    // Lambda's paths for the function code and the runtime don't exist on the developer's machine,
    // and code that builds paths from them has to find the local checkout and runtime instead.
    if let Ok(task_root) = env::current_dir() {
        child.env("LAMBDA_TASK_ROOT", task_root);
    }
    if let Some(runtime_dir) = which::which(program)
        .ok()
        .and_then(|path| path.parent().map(PathBuf::from))
    {
        child.env("LAMBDA_RUNTIME_DIR", runtime_dir);
    }

    // The child loads the layer too, which by default sends connections to localhost through the
    // agent, so the child's Runtime API calls would reach the function instead of this process. The
    // layer leaves these ports alone before it looks at the user's outgoing filter.
    let mut local_ports = runtime_address.port().to_string();
    if let Ok(configured) = env::var(IGNORE_DEBUGGER_PORTS_ENV) {
        local_ports = format!("{configured},{local_ports}");
    }
    child.env(IGNORE_DEBUGGER_PORTS_ENV, local_ports);

    // Installed before the child starts, so that no signal ends this process and leaves it behind.
    #[cfg(unix)]
    let mut signals = signals::Signals::listen().map_err(LambdaError::Signals)?;

    let mut child = child.spawn().map_err(|error| LambdaError::Spawn {
        program: program_name.clone(),
        error,
    })?;

    #[cfg(unix)]
    let status = signals.forward_until_exit(&mut child).await;
    #[cfg(not(unix))]
    let status = child.wait().await;

    status.map_err(|error| LambdaError::Wait {
        program: program_name,
        error,
    })
}

#[cfg(unix)]
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

#[cfg(not(unix))]
fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// The command `mirrord exec` runs for a Lambda target: this binary as the local runtime adapter,
/// with the user's command as its child.
///
/// Returns the binary to run and its arguments, starting with `argv[0]`.
#[cfg(not(target_os = "windows"))]
pub(crate) fn wrap_command(
    invocation_port: NonZeroU16,
    binary_args: Vec<String>,
) -> Result<(String, Vec<String>), LambdaError> {
    let mirrord = env::current_exe()
        .map_err(LambdaError::CurrentExe)?
        .to_string_lossy()
        .into_owned();

    let wrapped = [
        mirrord.clone(),
        "lambda".to_owned(),
        "runtime".to_owned(),
        "--invocation-port".to_owned(),
        invocation_port.to_string(),
        "--".to_owned(),
    ]
    .into_iter()
    .chain(binary_args)
    .collect();

    Ok((mirrord, wrapped))
}
