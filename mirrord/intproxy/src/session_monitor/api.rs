//! Per-session HTTP API. Routes (`/health`, `/info`, `/events`, `/kill`) are platform-agnostic
//! axum handlers; the transport itself is provided by the platform-specific submodule
//! (`transport_unix` / `transport_windows`), which exposes a single `bind_session_transport`
//! that returns the bound listener and a cleanup guard for the filesystem footprint.
//!
//! - **unix**: `UnixListener` at `{sessions_dir}/{session_id}.sock`, mode `0o600`.
//! - **windows**: `NamedPipeServer` at `\\.\pipe\mirrord-session-{session_id}` with a DACL
//!   restricted to the current user. A zero-byte sentinel file at
//!   `{sessions_dir}/{session_id}.pipe` lets file-watcher-based discovery work the same way the
//!   unix socket does.
//!
//! Confidentiality and authentication come from the OS-level access control on the transport
//! itself; the HTTP layer is unauthenticated.

use std::{
    convert::Infallible,
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, Weak},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    response::{
        IntoResponse,
        sse::{Event, Sse},
    },
    routing::{get, post},
};
use mirrord_session_monitor_protocol::{
    PortSubscription, ProcessInfo, REPLAY_REQUESTS_ROUTE, SessionInfo,
};
use tokio::sync::{RwLock, broadcast::error::RecvError};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;

use super::{MonitorEvent, MonitorTx};
use crate::session_monitor::{
    chaos::{ChaosWatcherTx, analytics::ChaosAnalyticsReporter, chaos_router},
    replay::{ReplayStore, replay_router},
};

#[cfg(unix)]
#[path = "transport_unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "transport_windows.rs"]
mod transport;

use transport::bind_session_transport;

/// Per-session API state. Access control is provided by the OS-level permissions on the
/// transport (`0o600` on the unix socket; restrictive DACL on the named pipe), so the HTTP
/// layer itself is unauthenticated.
#[derive(Clone)]
pub(crate) struct AppState {
    session_info: Arc<RwLock<SessionInfo>>,
    monitor_tx: MonitorTx,
    shutdown: CancellationToken,
    /// We receive requests from the [`chaos_router`] api to update the state of our `ChaosRule`s
    /// storage, and we use this [`ChaosWatcherTx`] to propagate the changes to the many `*Proxy`
    /// (e.g. `OutgoingProxy`).
    pub(crate) chaos_tx: ChaosWatcherTx,
    pub(crate) reporter: Weak<RwLock<ChaosAnalyticsReporter>>,
    /// The requests that the [`replay_router`] routes list and replay.
    pub(crate) replay_store: ReplayStore,
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({"status": "ok"}))
}

async fn info(State(state): State<AppState>) -> impl IntoResponse {
    let info = state.session_info.read().await;
    Json(info.clone())
}

async fn events(
    State(state): State<AppState>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = state
        .monitor_tx
        .subscribe()
        .expect("monitor_tx should be enabled when API server is running");

    let stream = BroadcastStream::new(rx).filter_map(|result| match result {
        Ok(event) => {
            let data =
                serde_json::to_string(&event).expect("MonitorEvent serialization cannot fail");
            Some(Ok(Event::default().data(data)))
        }
        Err(_) => None,
    });

    Sse::new(stream).keep_alive(
        axum::response::sse::KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

/// Ends the mirrord session by cancelling the token that the intproxy shuts down on.
///
/// The intproxy does not exit on its own while a process with a layer is connected, so this is how
/// a user ends a session that a forgotten child process keeps open. See
/// [`IntProxy::run_with_shutdown`](crate::IntProxy::run_with_shutdown) for what happens to those
/// processes.
async fn kill(State(state): State<AppState>) -> impl IntoResponse {
    state.shutdown.cancel();
    Json(serde_json::json!({"status": "shutting_down"}))
}

async fn update_session_info_from_events(
    state: AppState,
    mut rx: tokio::sync::broadcast::Receiver<MonitorEvent>,
) {
    loop {
        match rx.recv().await {
            Ok(MonitorEvent::LayerConnected {
                pid,
                parent_pid,
                process_name,
                cmdline,
            }) => {
                let mut info = state.session_info.write().await;
                if !info.processes.iter().any(|p| p.pid == pid) {
                    info.processes.push(ProcessInfo {
                        pid,
                        parent_pid,
                        process_name,
                        cmdline,
                    });
                }
            }
            Ok(MonitorEvent::LayerDisconnected { pid }) => {
                let mut info = state.session_info.write().await;
                info.processes.retain(|p| p.pid != pid);
            }
            Ok(MonitorEvent::PortSubscription {
                port,
                mode,
                hit_count,
            }) => {
                let mut info = state.session_info.write().await;
                match info
                    .port_subscriptions
                    .iter_mut()
                    .find(|ps| ps.port == port)
                {
                    Some(existing) => {
                        existing.mode = mode;
                        existing.hit_count = hit_count;
                    }
                    None => info.port_subscriptions.push(PortSubscription {
                        port,
                        mode,
                        hit_count,
                    }),
                }
            }
            Ok(_) => {}
            Err(RecvError::Lagged(n)) => {
                tracing::warn!(n, "Session info updater lagged, dropped events");
            }
            Err(RecvError::Closed) => break,
        }
    }
}

/// Returns `true` when `session_id` is a single normal path component, so that joining it with
/// the sessions directory cannot escape that directory or produce an absolute path.
fn verify_session_id(session_id: &str) -> bool {
    let as_path = Path::new(session_id);
    let mut components = as_path.components();
    matches!(
        std::array::from_fn::<_, 2, _>(|_| components.next()),
        [Some(Component::Normal(..)), None]
    )
}

/// Starts the per-session API server.
///
/// `sessions_dir` is created on demand (and on unix, set to mode `0o700`). Tests pass a
/// tempdir; the production caller passes `~/.mirrord/sessions`.
///
/// `/kill` cancels `shutdown`, which must be the token of the intproxy whose session this serves,
/// or the route stops only this server.
pub async fn start_api_server(
    sessions_dir: PathBuf,
    session_info: SessionInfo,
    monitor_tx: MonitorTx,
    monitor_rx: tokio::sync::broadcast::Receiver<MonitorEvent>,
    shutdown: CancellationToken,
    chaos_tx: ChaosWatcherTx,
    reporter: Weak<RwLock<ChaosAnalyticsReporter>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let session_id = session_info.session_id.clone();

    if !verify_session_id(&session_id) {
        return Err(format!("invalid session_id: {session_id}").into());
    }

    fs::create_dir_all(&sessions_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o700))?;
    }

    // The API serves what the session monitor records, so it can't run with a disabled one.
    let replay_store = monitor_tx
        .replay_store()
        .cloned()
        .ok_or("the session monitor is disabled")?;

    let state = AppState {
        session_info: Arc::new(RwLock::new(session_info)),
        replay_store,
        monitor_tx,
        shutdown: shutdown.clone(),
        chaos_tx,
        reporter,
    };

    tokio::spawn(update_session_info_from_events(state.clone(), monitor_rx));

    serve_session(&sessions_dir, &session_id, router(state), shutdown).await
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/info", get(info))
        .route("/events", get(events))
        .route("/kill", post(kill))
        .nest("/chaos/rules/", chaos_router())
        .nest(REPLAY_REQUESTS_ROUTE, replay_router())
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// The routes of the API, without its transport, for a session that records into `monitor_tx`.
#[cfg(test)]
pub(crate) fn test_router(monitor_tx: MonitorTx) -> Router {
    let session_info = serde_json::from_value(serde_json::json!({
        "session_id": "test",
        "target": "deployment/web",
        "started_at": "2020-01-01T00:00:00Z",
        "mirrord_version": "0.0.0-test",
        "is_operator": false,
        "config": {},
    }))
    .unwrap();

    router(AppState {
        session_info: Arc::new(RwLock::new(session_info)),
        replay_store: monitor_tx.replay_store().cloned().unwrap(),
        monitor_tx,
        shutdown: CancellationToken::new(),
        chaos_tx: ChaosWatcherTx::new(tokio::sync::watch::channel(Default::default()).0),
        reporter: Weak::new(),
    })
}

async fn serve_session(
    sessions_dir: &Path,
    session_id: &str,
    app: Router,
    shutdown: CancellationToken,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (listener, _cleanup) = bind_session_transport(sessions_dir, session_id)?;

    tracing::info!(session_id, "Session monitor API server starting");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await?;

    tracing::info!("Session monitor API server stopped");

    Ok(())
}
