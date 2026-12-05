//! Defines the [`replay_router`], which forwards the UI's calls to the routes of a session that
//! list and replay its captured requests.

use axum::{
    Extension, Json, Router,
    extract::Path,
    http::{StatusCode, header::CONTENT_TYPE},
    middleware,
    response::IntoResponse,
    routing::{get, post},
};
use bytes::Bytes;
use mirrord_session_monitor_client::SessionClient;
use mirrord_session_monitor_protocol::{REPLAY_REQUESTS_ROUTE, SessionInfo};
use serde::Deserialize;
use tracing::Level;

use crate::{
    error::CliError,
    replay::{KeptMessage, ReplayedMessage, list_queue_messages, replay_queue_message},
    ui::{
        chaos::{api::get_session_client_middleware, error::ChaosApiError},
        server::AppState,
    },
};

/// Routes for `/api/replay/{...}`, authenticated like every other API route.
///
/// The session monitor of each mirrord session keeps the HTTP requests that the session received
/// for the local application. These routes forward to the session monitor of `session_id`:
///
/// - `GET /{session_id}`: lists the requests;
/// - `GET /{session_id}/{request_id}`: gets one request with its headers, body and replays;
/// - `POST /{session_id}/{request_id}/replay`: sends the request to the local application again,
///   unchanged, and returns the response;
/// - `GET /{session_id}/messages`: lists the queue messages that the operator kept for the
///   session;
/// - `POST /{session_id}/messages/{message_id}/replay`: publishes one of them to the session's
///   output queue again.
pub(super) fn replay_router(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/{session_id}", get(list_requests))
        .route("/{session_id}/messages", get(list_messages))
        .route(
            "/{session_id}/messages/{message_id}/replay",
            post(replay_message),
        )
        .route("/{session_id}/{request_id}", get(get_request))
        .route("/{session_id}/{request_id}/replay", post(replay_request))
        .route_layer(middleware::from_fn_with_state(
            state,
            get_session_client_middleware,
        ))
}

/// The part of the path that names a captured request.
#[derive(Deserialize)]
struct RequestPath {
    request_id: u64,
}

/// Returns the JSON that the session answered, unchanged.
///
/// Parsing it would fail on a value that a newer session added, and would cost a copy of an answer
/// that holds bodies.
fn json(body: Bytes) -> impl IntoResponse {
    ([(CONTENT_TYPE, "application/json")], body)
}

#[tracing::instrument(level = Level::DEBUG, err)]
async fn list_requests(
    Extension(client): Extension<SessionClient>,
) -> Result<impl IntoResponse, ChaosApiError> {
    let requests = client
        .get(REPLAY_REQUESTS_ROUTE)
        .send()
        .await?
        .bytes()
        .await?;

    Ok(json(requests))
}

#[tracing::instrument(level = Level::DEBUG, err)]
async fn get_request(
    Extension(client): Extension<SessionClient>,
    Path(RequestPath { request_id }): Path<RequestPath>,
) -> Result<impl IntoResponse, ChaosApiError> {
    let request = client
        .get(format!("{REPLAY_REQUESTS_ROUTE}/{request_id}"))
        .send()
        .await?
        .bytes()
        .await?;

    Ok(json(request))
}

#[tracing::instrument(level = Level::DEBUG, err)]
async fn replay_request(
    Extension(client): Extension<SessionClient>,
    Path(RequestPath { request_id }): Path<RequestPath>,
) -> Result<impl IntoResponse, ChaosApiError> {
    let run = client
        .post(format!("{REPLAY_REQUESTS_ROUTE}/{request_id}/replay"))
        .send()
        .await?
        .bytes()
        .await?;

    Ok(json(run))
}

/// The part of the path that names a queue message kept by the operator.
#[derive(Deserialize)]
struct MessagePath {
    message_id: u64,
}

/// The session's own description, which names its operator session key and kube context.
async fn session_info(client: &SessionClient) -> Result<SessionInfo, ChaosApiError> {
    Ok(client.get("/info").send().await?.json().await?)
}

/// A failed queue replay call, as the text that the UI shows.
fn to_upstream_error(error: CliError) -> ChaosApiError {
    let body = match error {
        CliError::Replay(reason) => reason,
        CliError::FeatureDisabledInOperatorError {
            feature,
            enable_hint,
        } => {
            format!("{feature} is turned off in the operator's Helm values; enable it{enable_hint}")
        }
        error => error.to_string(),
    };

    ChaosApiError::Upstream {
        status: StatusCode::BAD_GATEWAY,
        body,
    }
}

#[tracing::instrument(level = Level::DEBUG, err)]
async fn list_messages(
    Extension(client): Extension<SessionClient>,
) -> Result<Json<Vec<KeptMessage>>, ChaosApiError> {
    let info = session_info(&client).await?;
    let messages = list_queue_messages(&info)
        .await
        .map_err(to_upstream_error)?;

    Ok(Json(messages))
}

#[tracing::instrument(level = Level::DEBUG, err)]
async fn replay_message(
    Extension(client): Extension<SessionClient>,
    Path(MessagePath { message_id }): Path<MessagePath>,
) -> Result<Json<ReplayedMessage>, ChaosApiError> {
    let info = session_info(&client).await?;
    let replayed = replay_queue_message(&info, message_id)
        .await
        .map_err(to_upstream_error)?;

    Ok(Json(replayed))
}
