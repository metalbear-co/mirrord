use eventsource_stream::EventStreamError;
use mirrord_operator_websocket::upgrade::ConnectError;
use mirrord_sessions_manager_protocol::SessionsManagerProtocolError;
use url::Url;

#[derive(thiserror::Error, Debug)]
pub enum SessionsManagerClientError {
    #[error("WebSocket error: {0}")]
    WebSocket(#[from] Box<tokio_tungstenite::tungstenite::Error>),
    #[error("HTTP control plane request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("failed to set up TLS for sessions-manager connections: {0}")]
    Tls(#[from] rustls::Error),
    #[error("WebSocket upgrade failed: {0}")]
    WebSocketUpgrade(#[from] ConnectError),
    #[error("Kubernetes request to the operator-hosted sessions-manager failed: {0}")]
    Kube(Box<kube::Error>),
    #[error(
        "the mirrord operator does not serve sessions-manager routes (HTTP {0}); \
         enable `operator.sessionsManager=true` in the operator Helm chart"
    )]
    ServerlessSessionsManagerNotServed(reqwest::StatusCode),

    #[error("URL is invalid: {0}")]
    Url(#[from] url::ParseError),
    #[error("HTTP control plane returned {0}")]
    HttpStatus(reqwest::StatusCode),
    #[error("HTTP control plane returned unexpected content type {0:?}")]
    InvalidContentType(Option<String>),
    #[error(transparent)]
    SseEventStream(#[from] EventStreamError<reqwest::Error>),
    #[error(transparent)]
    KubeSseEventStream(Box<EventStreamError<kube::Error>>),
    #[error("failed to encode the control-plane subscription query: {0}")]
    QueryEncoding(#[from] serde_urlencoded::ser::Error),
    #[error("sessions-manager {0} stream ended")]
    SseStreamEnded(&'static str),
    #[error(
        "sessions-manager base URL must be a hierarchical HTTP(S) URL without query or fragment"
    )]
    InvalidBaseUrl,
    #[error("sessions-manager base URL must be of schema http/s")]
    InvalidBaseUrlScheme(Url),
    #[error("Missing serverless environment")]
    MissingConfigEnvironment,
    #[error("Missing serverless service")]
    MissingConfigService,
    #[error(
        "serverless {field} {value:?} has no letters or digits, so it cannot be used as a \
         sessions-manager scope"
    )]
    UnsluggableScope { field: &'static str, value: String },
    #[error("Missing serverless replica id")]
    MissingAgentReplicaID,
    #[error(transparent)]
    ProtocolError(#[from] SessionsManagerProtocolError),
    #[error("authorization header is invalid")]
    InvalidAuthorization,
    #[error("the sessions-manager subscription options are not a valid header value")]
    InvalidSubscriptionOptions,
    /// The operator answered 400, with its message as the body. A registration's options are
    /// what it validates, so the message names the filter or option it refused.
    #[error("the operator refused the sessions-manager subscription: {0}")]
    SubscriptionRefused(String),
    #[error("assignment contains an invalid operator data-plane endpoint")]
    InvalidOperatorDataPlaneEndpoint,
    #[error("sessions-manager shared secret is not a valid header value")]
    InvalidSharedSecret,
    #[error(
        "MIRRORD_SESSIONS_MANAGER_AUTH_TOKEN is set without a sessions-manager URL; set \
         MIRRORD_SESSIONS_MANAGER_URL (or `sessions_manager.url`) to the sessions-manager behind \
         the proxy it authenticates to, since the MetalBear Cloud sessions-manager doesn't take it"
    )]
    SharedSecretWithoutUrl,
    #[error("the mirrord login token is not a valid header value")]
    InvalidLoginToken,
    #[error(
        "sessions-manager refused your mirrord login, which has expired, been revoked, or is for \
         another organization; run `mirrord login` to log in again"
    )]
    LoginTokenRejected,
    #[error(
        "sessions-manager or the proxy in front of it refused this session: either your mirrord \
         login has expired, been revoked, or is for another organization, and `mirrord login` \
         logs you in again, or MIRRORD_SESSIONS_MANAGER_AUTH_TOKEN is wrong"
    )]
    LoginTokenOrSharedSecretRejected,
    #[error(
        "sessions-manager refused the token MIRRORD_SESSIONS_MANAGER_API_KEY was exchanged for. \
         CI sessions authenticate with it only to a sessions-manager that admits API-key clients, \
         such as MetalBear Cloud staging's, and only for services whose agents use a key \
         of the same organization"
    )]
    ApiKeyClientRejected,
    #[error(
        "sessions-manager or the proxy in front of it refused this session: either it refused the \
         token MIRRORD_SESSIONS_MANAGER_API_KEY was exchanged for, which CI sessions \
         authenticate with only to a sessions-manager that admits API-key clients, and only for \
         services whose agents use a key of the same organization, or \
         MIRRORD_SESSIONS_MANAGER_AUTH_TOKEN is wrong"
    )]
    ApiKeyClientOrSharedSecretRejected,
    /// The CLI chose the API key for the session, but the process opening this connection has no
    /// key in its environment.
    #[error(
        "this CI session authenticates to sessions-manager with \
         MIRRORD_SESSIONS_MANAGER_API_KEY, which is not set"
    )]
    ApiKeyClientWithoutApiKey,
    /// sessions-manager itself answers a refused token with 401, so a 403 comes from whatever
    /// fronts it.
    #[error(
        "the proxy in front of sessions-manager refused this session with 403 Forbidden; check \
         MIRRORD_SESSIONS_MANAGER_AUTH_TOKEN, the shared secret that proxy expects, and that \
         MIRRORD_SESSIONS_MANAGER_URL (or `sessions_manager.url`) points at sessions-manager"
    )]
    Forbidden,
    #[error(
        "MIRRORD_SESSIONS_MANAGER_API_KEY must hold a MetalBear API key, which begins with \
         `metalbear_key_`"
    )]
    InvalidApiKey,
    #[error("MIRRORD_METALBEAR_CLOUD_BAGGAGE_SESSION is not a valid header value")]
    InvalidCloudBaggageSession,
    #[error(
        "MIRRORD_METALBEAR_CLOUD_URL must be an https URL (http is accepted only in debug \
         builds), got {0}"
    )]
    InsecureCloudUrl(Url),
    #[error(
        "the MetalBear API key was rejected; check MIRRORD_SESSIONS_MANAGER_API_KEY and the \
         cloud endpoint it is being presented to"
    )]
    ApiKeyRejected,
    #[error("MetalBear token exchange returned {0}")]
    TokenExchangeStatus(reqwest::StatusCode),
    /// Carries no source: the body is not echoed back, as it may hold a token.
    #[error("MetalBear token exchange response did not contain a `token`")]
    TokenExchangeMissingToken,
    #[error("MetalBear token exchange returned a token that is not a valid header value")]
    TokenNotHeaderValue,
    #[error("WebSocket request construction failed: {0}")]
    WebSocketRequest(#[from] tokio_tungstenite::tungstenite::http::Error),
    #[error("JSON serialization or deserialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("sessions-manager operation timed out")]
    OperationTimeout,
    #[error("WebSocket upgrade timed out")]
    WebSocketUpgradeTimeout,
    #[error("sessions-manager control-plane subscription was superseded")]
    Superseded,
    /// The sessions-manager said that the agent replica this connection is pinned to is gone,
    /// and no reconnect can reach it again.
    #[error("the serverless task this session is attached to is gone")]
    PinnedReplicaGone,
    #[error(
        "the sessions-manager at this URL doesn't serve queue splitting: it is an older version, \
         or the URL misses a part of its path. The URL comes from `sessions_manager.url` or \
         MIRRORD_SESSIONS_MANAGER_URL, and is mirrord's default when neither is set"
    )]
    QueueSplitsNotServed,
    #[error("the sessions-manager closed the queue splitting connection")]
    QueueSplitsEnded,
    #[error("sessions-manager control-plane subscription is closed")]
    SubscriptionClosed,
    #[error("Missing required env var: {0}")]
    VarError(#[from] std::env::VarError),
    #[error("control-plane task already shut down")]
    AlreadyShutdown,
    #[error("control-plane task panicked")]
    TaskPanicked,
    #[error("control-plane task was cancelled")]
    TaskCancelled,
    /// The client for a request to the operator couldn't be built, for example because the
    /// operator login it reads expired.
    #[error(transparent)]
    OperatorClient(Box<dyn std::error::Error + Send + Sync>),
}

impl SessionsManagerClientError {
    /// Whether the same request can succeed later without the user changing anything.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::HttpStatus(status) | Self::TokenExchangeStatus(status) => {
                is_retryable_status(*status)
            }
            Self::Kube(error) => is_retryable_kube_error(error),
            Self::KubeSseEventStream(error) => match error.as_ref() {
                EventStreamError::Transport(error) => is_retryable_kube_error(error),
                _ => false,
            },
            Self::WebSocket(_)
            | Self::Http(_)
            | Self::SseEventStream(EventStreamError::Transport(_))
            | Self::SseStreamEnded(_)
            | Self::QueueSplitsEnded
            | Self::OperationTimeout
            | Self::WebSocketUpgradeTimeout
            | Self::WebSocketUpgrade(_) => true,
            _ => false,
        }
    }
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn is_retryable_kube_error(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => {
            reqwest::StatusCode::from_u16(status.code).is_ok_and(is_retryable_status)
        }
        kube::Error::HyperError(_) => true,
        kube::Error::Service(error) => is_retryable_transport_error(error.as_ref()),
        kube::Error::ReadEvents(error) => is_retryable_io_error(error),
        _ => false,
    }
}

fn is_retryable_transport_error(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(error) = error.downcast_ref::<kube::Error>() {
        return is_retryable_kube_error(error);
    }
    if error.downcast_ref::<kube::client::AuthError>().is_some() {
        return false;
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return is_retryable_io_error(error);
    }
    if error.downcast_ref::<hyper::Error>().is_some() {
        return true;
    }
    error.source().is_some_and(is_retryable_transport_error)
}

fn is_retryable_io_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::WouldBlock
    )
}

impl From<kube::Error> for SessionsManagerClientError {
    fn from(error: kube::Error) -> Self {
        Self::Kube(Box::new(error))
    }
}

impl From<EventStreamError<kube::Error>> for SessionsManagerClientError {
    fn from(error: EventStreamError<kube::Error>) -> Self {
        Self::KubeSseEventStream(Box::new(error))
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for SessionsManagerClientError {
    fn from(error: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::WebSocket(Box::new(error))
    }
}

pub type Result<T> = std::result::Result<T, SessionsManagerClientError>;

#[cfg(test)]
mod tests {
    use super::SessionsManagerClientError;

    #[test]
    fn authentication_errors_are_terminal() {
        let errors = [
            kube::Error::Auth(kube::client::AuthError::ExecPluginFailed),
            kube::Error::Service(Box::new(kube::Error::Auth(
                kube::client::AuthError::ExecPluginFailed,
            ))),
            kube::Error::Service(Box::new(kube::client::AuthError::AuthExecStart(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "auth exec timed out"),
            ))),
        ];
        for error in errors {
            assert!(!SessionsManagerClientError::from(error).is_retryable());
        }
    }

    #[test]
    fn connection_reset_is_retryable() {
        let error = kube::Error::Service(Box::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        )));
        assert!(SessionsManagerClientError::from(error).is_retryable());
    }

    #[test]
    fn kube_sse_authentication_errors_are_terminal() {
        let error = eventsource_stream::EventStreamError::Transport(kube::Error::Auth(
            kube::client::AuthError::ExecPluginFailed,
        ));
        assert!(!SessionsManagerClientError::from(error).is_retryable());
    }
}
