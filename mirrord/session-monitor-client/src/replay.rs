//! Lists and replays the HTTP requests that a local session keeps, through the session's API.

use std::path::Path;

use http::StatusCode;
use mirrord_session_monitor_protocol::{
    CapturedRequest, CapturedRequestSummary, REPLAY_REQUESTS_ROUTE, ReplayOptions, ReplayRun,
};
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::{
    SessionClient, SessionConnection, SessionError, SessionInfo, connect_to_session,
    find_session_endpoint, session_endpoints, sessions_dir,
};

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("could not determine home directory")]
    NoHomeDir,

    #[error("no local mirrord session is running")]
    NoSession,

    #[error("no local session has id `{0}`")]
    UnknownSession(String),

    #[error("several local sessions are running")]
    SeveralSessions(Vec<SessionInfo>),

    #[error(
        "header `{0}` is given more than once, and a replay can only set it to one value or \
        remove it"
    )]
    RepeatedHeader(String),

    #[error("the session was started by a mirrord version that doesn't keep requests")]
    Unsupported,

    /// The session says why it refused, for example that the request can't be replayed.
    #[error("{0}")]
    Refused(String),

    #[error(transparent)]
    Session(SessionError),
}

impl From<SessionError> for ReplayError {
    fn from(error: SessionError) -> Self {
        match error {
            // The session API of a mirrord version without replay answers the replay routes with
            // an empty 404.
            SessionError::Upstream { status, body }
                if status == StatusCode::NOT_FOUND && body.is_empty() =>
            {
                Self::Unsupported
            }

            SessionError::Upstream { body, .. } if !body.is_empty() => Self::Refused(body),

            error => Self::Session(error),
        }
    }
}

/// Connects to the local session `session_id`, or to the only running local session when
/// `session_id` is [`None`].
pub async fn connect(session_id: Option<&str>) -> Result<SessionConnection, ReplayError> {
    let sessions_dir = sessions_dir().ok_or(ReplayError::NoHomeDir)?;

    match session_id {
        Some(session_id) => connect_by_id(&sessions_dir, session_id).await,
        None => connect_to_only(&sessions_dir).await,
    }
}

async fn connect_by_id(
    sessions_dir: &Path,
    session_id: &str,
) -> Result<SessionConnection, ReplayError> {
    let endpoint = find_session_endpoint(sessions_dir, session_id)
        .ok_or_else(|| ReplayError::UnknownSession(session_id.to_owned()))?;

    Ok(connect_to_session(&endpoint.sentinel_path).await?)
}

async fn connect_to_only(sessions_dir: &Path) -> Result<SessionConnection, ReplayError> {
    let mut sessions = Vec::new();
    for (session_id, endpoint) in session_endpoints(sessions_dir) {
        match connect_to_session(&endpoint.sentinel_path).await {
            Ok(session) => sessions.push(session),
            Err(error) => {
                tracing::debug!(%session_id, ?error, "Failed to connect to local session");
            }
        }
    }

    match sessions.len() {
        0 => Err(ReplayError::NoSession),
        1 => Ok(sessions.swap_remove(0)),
        _ => Err(ReplayError::SeveralSessions(
            sessions.into_iter().map(|session| session.info).collect(),
        )),
    }
}

/// Returns the options that set the headers in `set` and remove the headers in `removed`.
///
/// The options hold one value for each header, so a header named twice is an error, whether in
/// another case or once in each list.
pub fn replay_options<'a>(
    set: impl IntoIterator<Item = (&'a str, &'a str)>,
    removed: impl IntoIterator<Item = &'a str>,
) -> Result<ReplayOptions, ReplayError> {
    let set = set
        .into_iter()
        .map(|(name, value)| (name, Some(value.trim().to_owned())));
    let removed = removed.into_iter().map(|name| (name, None));

    let mut options = ReplayOptions::default();
    for (name, value) in set.chain(removed) {
        // Header names are not case-sensitive.
        let key = name.trim().to_ascii_lowercase();
        if options.headers.insert(key, value).is_some() {
            return Err(ReplayError::RepeatedHeader(name.trim().to_owned()));
        }
    }

    Ok(options)
}

impl SessionClient {
    /// Lists the requests that the session keeps, oldest first.
    pub async fn captured_requests(&self) -> Result<Vec<CapturedRequestSummary>, ReplayError> {
        self.get_captured(REPLAY_REQUESTS_ROUTE.to_owned()).await
    }

    pub async fn captured_request(&self, id: u64) -> Result<CapturedRequest, ReplayError> {
        self.get_captured(format!("{REPLAY_REQUESTS_ROUTE}/{id}"))
            .await
    }

    /// Sends the request `id` to the local application again, and waits for the application to
    /// answer it.
    pub async fn replay_request(
        &self,
        id: u64,
        options: &ReplayOptions,
    ) -> Result<ReplayRun, ReplayError> {
        let response = self
            .post(format!("{REPLAY_REQUESTS_ROUTE}/{id}/replay"))
            .json(options)
            .send()
            .await?;

        Ok(response.json().await?)
    }

    async fn get_captured<T: DeserializeOwned>(&self, path: String) -> Result<T, ReplayError> {
        Ok(self.get(path).send().await?.json().await?)
    }
}
