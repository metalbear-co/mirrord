//! The `list_captured_requests`, `get_captured_request` and `replay_request` tools: the HTTP
//! requests that a local session keeps, through the session's API. They need a running session, and
//! never reach the cluster themselves.

use std::{collections::BTreeMap, time::Duration};

use mirrord_session_monitor_client::{
    SessionInfo,
    replay::{self, ReplayError},
};
use mirrord_session_monitor_protocol::{
    CapturedBody, CapturedRequest, CapturedRequestSummary, CapturedResponse, ReplayRun,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::timeout;

/// How long the session may take to answer, apart from the local application.
const SESSION_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `replay_request` waits for the local application when the agent doesn't say.
const DEFAULT_REPLAY_TIMEOUT_SECS: u64 = 60;
const MAX_REPLAY_TIMEOUT_SECS: u64 = 600;

/// How many characters of the traffic an answer holds. Answers go into the context of a model, and
/// the session keeps up to 32 KiB of each body and doesn't limit paths and headers.
const MAX_PATH_CHARS: usize = 500;
const MAX_HEADERS: usize = 100;
const MAX_HEADER_CHARS: usize = 1000;
const MAX_BODY_CHARS: usize = 16_000;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListCapturedRequestsArgs {
    /// The local session. Leave out while exactly one is running.
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetCapturedRequestArgs {
    /// The request's `id`, as `list_captured_requests` returns it.
    id: u64,
    /// The local session. Leave out while exactly one is running.
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplayRequestArgs {
    /// The request's `id`, as `list_captured_requests` returns it.
    id: u64,
    /// The local session. Leave out while exactly one is running.
    #[serde(default)]
    session_id: Option<String>,
    /// Headers to set on the replayed request. Each replaces the captured values of that header.
    #[serde(default)]
    set_headers: BTreeMap<String, String>,
    /// Names of captured headers to leave out of the replayed request.
    #[serde(default)]
    remove_headers: Vec<String>,
    /// How many seconds to wait for the application, 60 by default and from 1 to 600.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Error)]
pub enum ReplayToolError {
    #[error("{}", several_sessions(.0))]
    SeveralSessions(Vec<SessionInfo>),

    #[error("the session did not answer in {} seconds", SESSION_TIMEOUT.as_secs())]
    SessionTimeout,

    #[error(
        "the application did not answer in {0} seconds, for example because it is on a \
        breakpoint. It may have handled the request, so check before replaying it again."
    )]
    ApplicationTimeout(u64),

    #[error("`timeout_secs` must be from 1 to {MAX_REPLAY_TIMEOUT_SECS}")]
    InvalidTimeout,

    #[error(transparent)]
    Replay(ReplayError),

    #[error("failed to serialize the answer of the session: {0}")]
    Serialize(#[from] serde_json::Error),
}

impl From<ReplayError> for ReplayToolError {
    fn from(error: ReplayError) -> Self {
        match error {
            ReplayError::SeveralSessions(sessions) => Self::SeveralSessions(sessions),
            error => Self::Replay(error),
        }
    }
}

fn several_sessions(sessions: &[SessionInfo]) -> String {
    let sessions = sessions
        .iter()
        .map(|session| format!("`{}` ({})", session.session_id, session.target))
        .collect::<Vec<_>>()
        .join(", ");

    format!("several local sessions are running, pass `session_id` with one of: {sessions}")
}

async fn in_time<T>(
    call: impl Future<Output = Result<T, ReplayError>>,
) -> Result<T, ReplayToolError> {
    Ok(timeout(SESSION_TIMEOUT, call)
        .await
        .map_err(|_| ReplayToolError::SessionTimeout)??)
}

#[derive(Serialize)]
struct CapturedRequests {
    session_id: String,
    target: String,
    requests: Vec<CapturedRequestSummary>,
}

#[derive(Serialize)]
struct RequestDetail {
    #[serde(flatten)]
    summary: CapturedRequestSummary,
    version: String,
    headers: Vec<(String, String)>,
    body: CapturedBody,
    response: Option<CapturedResponse>,
    replays: Vec<ReplaySummary>,
}

/// A replay without its response headers and body, which `replay_request` already returned.
#[derive(Serialize)]
struct ReplaySummary {
    number: u32,
    status: u16,
    duration_ms: u64,
}

impl From<CapturedRequest> for RequestDetail {
    fn from(request: CapturedRequest) -> Self {
        Self {
            summary: short_summary(request.summary),
            version: request.version,
            headers: short_headers(request.headers),
            body: short_body(request.body),
            response: request.response.map(short_response),
            replays: request
                .replays
                .into_iter()
                .map(|run| ReplaySummary {
                    number: run.number,
                    status: run.response.status,
                    duration_ms: run.response.duration_ms,
                })
                .collect(),
        }
    }
}

/// Returns the first `max` characters of `text`, and how many are left out.
fn short(text: String, max: usize) -> String {
    let left_out = text.chars().count().saturating_sub(max);
    if left_out == 0 {
        return text;
    }

    let start: String = text.chars().take(max).collect();
    format!("{start}... [{left_out} more characters]")
}

fn short_summary(summary: CapturedRequestSummary) -> CapturedRequestSummary {
    CapturedRequestSummary {
        path: short(summary.path, MAX_PATH_CHARS),
        ..summary
    }
}

fn short_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .take(MAX_HEADERS)
        .map(|(name, value)| {
            (
                short(name, MAX_HEADER_CHARS),
                short(value, MAX_HEADER_CHARS),
            )
        })
        .collect()
}

fn short_body(body: CapturedBody) -> CapturedBody {
    CapturedBody {
        text: short(body.text, MAX_BODY_CHARS),
        ..body
    }
}

fn short_response(response: CapturedResponse) -> CapturedResponse {
    CapturedResponse {
        headers: short_headers(response.headers),
        ..response
    }
}

/// Answers in JSON text, as the other functions here do: structured output would carry the traffic
/// twice.
pub async fn list_captured_requests(
    args: ListCapturedRequestsArgs,
) -> Result<String, ReplayToolError> {
    let session = in_time(replay::connect(args.session_id.as_deref())).await?;
    let requests = in_time(session.client.captured_requests()).await?;

    Ok(serde_json::to_string(&CapturedRequests {
        session_id: session.info.session_id,
        target: session.info.target,
        requests: requests.into_iter().map(short_summary).collect(),
    })?)
}

pub async fn get_captured_request(args: GetCapturedRequestArgs) -> Result<String, ReplayToolError> {
    let session = in_time(replay::connect(args.session_id.as_deref())).await?;
    let request = in_time(session.client.captured_request(args.id)).await?;

    Ok(serde_json::to_string(&RequestDetail::from(request))?)
}

pub async fn replay_request(args: ReplayRequestArgs) -> Result<String, ReplayToolError> {
    let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_REPLAY_TIMEOUT_SECS);
    if !(1..=MAX_REPLAY_TIMEOUT_SECS).contains(&timeout_secs) {
        return Err(ReplayToolError::InvalidTimeout);
    }
    let options = replay::replay_options(
        args.set_headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
        args.remove_headers.iter().map(String::as_str),
    )?;

    let session = in_time(replay::connect(args.session_id.as_deref())).await?;
    let run = timeout(
        Duration::from_secs(timeout_secs),
        session.client.replay_request(args.id, &options),
    )
    .await
    .map_err(|_| ReplayToolError::ApplicationTimeout(timeout_secs))??;

    Ok(serde_json::to_string(&ReplayRun {
        response: short_response(run.response),
        body: short_body(run.body),
        ..run
    })?)
}
