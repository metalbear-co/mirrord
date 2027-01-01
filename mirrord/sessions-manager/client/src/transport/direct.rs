//! A standalone sessions-manager reached at its own base URL.

use std::{fmt, sync::Arc, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{
    Request,
    header::{ACCEPT, AUTHORIZATION, HeaderMap},
    upgrade::Upgraded,
};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{Client as HyperClient, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use kube::client::UpgradeConnectionError;
use mirrord_operator_websocket::{
    connection::OperatorConnection,
    upgrade::{BoxError, ConnectError, UpgradeContract, UpgradeFailure, connect_ws_direct},
};
use mirrord_protocol_io::ProtocolEndpoint;
use mirrord_sessions_manager_protocol::{
    AssignmentSubscription, ConnectionAssignment, ServiceScope, SessionList,
};
use reqwest::StatusCode;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use url::Url;

use super::{SessionsManagerTransport, assignment_authorization};
use crate::{
    control_plane::{
        ControlPlaneEventStream,
        api::{ControlPlaneApi, ControlPlaneEndpoint},
        verify_event_stream,
    },
    credentials::{
        CredentialProvider, LoginTokenSource, NoCredentials, SESSIONS_MANAGER_URL_DEFAULT,
        credentials_from_env, intproxy_credentials_from_env,
    },
    error::SessionsManagerClientError,
    retry::with_deadline,
    tls,
};

/// Complete sessions-manager API base URL, including any deployment-specific path prefix.
///
/// For example, both `https://example.com/sm` and `https://sm.example.com` are valid; API version
/// and resource segments are appended to the configured path.
pub const SESSIONS_MANAGER_URL_ENV: &str = "MIRRORD_SESSIONS_MANAGER_URL";

/// Why a standalone sessions-manager was chosen, so agents and the CLI can tell the user where a
/// session connects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSource {
    /// Set by the user, through [`SESSIONS_MANAGER_URL_ENV`] or the CLI's
    /// `sessions_manager.url`.
    Explicit,
    /// Nothing selected a sessions-manager, so it is the MetalBear Cloud one at
    /// [`SESSIONS_MANAGER_URL_DEFAULT`].
    Default,
}

/// Base URL of the standalone sessions-manager to reach, and why it was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionsManagerEndpoint {
    pub url: Url,
    pub source: EndpointSource,
}

impl SessionsManagerEndpoint {
    /// The sessions-manager at `explicit` when it is set, and the MetalBear Cloud one otherwise.
    ///
    /// Choosing the operator-hosted sessions-manager instead comes first and is up to the caller,
    /// since agents and the CLI each select it in their own way.
    pub fn resolve(explicit: Option<&str>) -> Result<Self, SessionsManagerClientError> {
        let (url, source) = match explicit {
            Some(url) => (url, EndpointSource::Explicit),
            None => (SESSIONS_MANAGER_URL_DEFAULT, EndpointSource::Default),
        };

        Ok(Self {
            url: Url::parse(url)?,
            source,
        })
    }
}

/// Shows the URL without its username, password, query or fragment, since the endpoint is printed
/// to CLI output and logs, and an explicit URL may carry credentials in any of them.
impl fmt::Display for SessionsManagerEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut url = self.url.clone();
        // These fail only for URLs that cannot carry credentials in the first place.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        url.fmt(f)
    }
}

/// Bound on establishing the TCP (and TLS) connection for control-plane HTTP requests.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on receiving response headers for the assignments subscription.
///
/// Covers only the initial response; the event stream body stays open without a deadline.
const RESPONSE_HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound on a whole WebSocket dial, from connecting through completing the WebSocket upgrade.
const WEBSOCKET_UPGRADE_TIMEOUT: Duration = Duration::from_secs(30);

/// Reaches a standalone sessions-manager over plain HTTP(S).
///
/// Every request carries the [`CredentialProvider`]'s headers, for deployments that front
/// sessions-manager with an authenticating proxy. The data-plane upgrade additionally carries the
/// assignment's own authorization in `Authorization`.
#[derive(Clone)]
pub struct DirectTransport {
    http: reqwest::Client,
    /// Dials the WebSocket upgrades, which need the raw [`Upgraded`] connection that
    /// reqwest does not expose.
    websocket: HyperClient<HttpsConnector<HttpConnector>, Empty<Bytes>>,
    api: ControlPlaneApi,
    credentials: Arc<dyn CredentialProvider>,
}

impl DirectTransport {
    /// Reaches the sessions-manager at `base_url` without credentials.
    pub fn new(base_url: Url) -> Result<Self, SessionsManagerClientError> {
        let websocket_connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls::rustls_config()?)
            .https_or_http()
            .enable_http1()
            .build();

        Ok(Self {
            http: tls::http_client_builder()?
                .connect_timeout(CONNECT_TIMEOUT)
                .build()?,
            websocket: HyperClient::builder(TokioExecutor::new()).build(websocket_connector),
            api: ControlPlaneApi::new(validate_base_url(base_url)?),
            credentials: Arc::new(NoCredentials),
        })
    }

    /// Reaches the sessions-manager at `endpoint` as an agent, with the shared secret and the API
    /// key the environment configures, if any.
    pub fn from_env(endpoint: SessionsManagerEndpoint) -> Result<Self, SessionsManagerClientError> {
        let credentials = credentials_from_env(endpoint.source)?;
        Ok(Self::new(endpoint.url)?.with_credentials(credentials))
    }

    /// Reaches the sessions-manager at `endpoint` as an intproxy, with the shared secret the
    /// environment configures, if any, and the developer's login token from `login_tokens`.
    pub fn intproxy_from_env(
        endpoint: SessionsManagerEndpoint,
        login_tokens: Option<Arc<dyn LoginTokenSource>>,
    ) -> Result<Self, SessionsManagerClientError> {
        let credentials =
            intproxy_credentials_from_env(endpoint.source, login_tokens, &endpoint.url)?;

        Ok(Self::new(endpoint.url)?.with_credentials(credentials))
    }

    pub fn with_credentials(mut self, credentials: Arc<dyn CredentialProvider>) -> Self {
        self.credentials = credentials;
        self
    }

    /// The live sessions of the organization the credentials name, for showing them without an
    /// operator (`mirrord ui`).
    pub async fn list_sessions(&self) -> Result<SessionList, SessionsManagerClientError> {
        let deadline = Instant::now() + RESPONSE_HEADER_TIMEOUT;
        let endpoint = self.api.endpoint(ControlPlaneEndpoint::Sessions)?;
        let credentials =
            with_deadline(Some(deadline), self.credentials.control_plane_headers()).await??;
        let sent_authorization = credentials.contains_key(AUTHORIZATION);
        let request = self.http.get(endpoint).headers(credentials).send();
        let response = with_deadline(Some(deadline), request).await??;
        self.check_refused(response.status(), sent_authorization)?;
        if !response.status().is_success() {
            return Err(SessionsManagerClientError::HttpStatus(response.status()));
        }
        Ok(with_deadline(Some(deadline), response.json()).await??)
    }

    /// Explains a control-plane request the sessions-manager refused by who it refused, the
    /// credentials (`401`) or the caller they name (`403`). `sent_authorization` is whether the
    /// request carried an `Authorization` header, without which a `401` says nothing about them.
    fn check_refused(
        &self,
        status: StatusCode,
        sent_authorization: bool,
    ) -> Result<(), SessionsManagerClientError> {
        if status == StatusCode::UNAUTHORIZED
            && sent_authorization
            && let Some(error) = self.credentials.unauthorized_error()
        {
            return Err(error);
        }
        if status == StatusCode::FORBIDDEN {
            return Err(SessionsManagerClientError::Forbidden);
        }
        Ok(())
    }

    /// Dials and authorizes the data-plane WebSocket described by a control-plane assignment.
    ///
    /// Assignment endpoints are relative to the configured base URL. The assignment
    /// authorization is forwarded only after resolving the endpoint against that trusted origin.
    async fn connect_websocket(
        &self,
        assignment: &ConnectionAssignment,
    ) -> Result<WebSocketStream<TokioIo<Upgraded>>, SessionsManagerClientError> {
        let authorization = data_plane_authorization_headers(assignment)?;
        let base_url = self.api.base_url();
        let scheme = match base_url.scheme() {
            "http" | "ws" => "http",
            "https" | "wss" => "https",
            _ => {
                return Err(SessionsManagerClientError::InvalidBaseUrlScheme(
                    base_url.clone(),
                ));
            }
        };

        let url = assignment.data_plane_endpoint.resolve(base_url, scheme)?;

        // The credentials are gathered inside the timeout: a provider may have to reach the
        // network for them, and that wait belongs to the upgrade it is holding up.
        let started_at = Instant::now();
        tokio::time::timeout(WEBSOCKET_UPGRADE_TIMEOUT, async {
            let mut headers = self.credentials.data_plane_headers().await?;
            headers.extend(authorization);
            let stream = self.upgrade(&url, headers).await?;
            let elapsed = started_at.elapsed();
            tracing::debug!(
                ?url,
                ?elapsed,
                "WebSocket data-plane connection established"
            );
            Ok(stream)
        })
        .await
        .map_err(|_| SessionsManagerClientError::WebSocketUpgradeTimeout)?
    }

    /// Dials a control-plane `endpoint` that is a WebSocket, with the same credentials as the
    /// control plane's other requests.
    pub(crate) async fn connect_control_websocket(
        &self,
        endpoint: ControlPlaneEndpoint<'_>,
        query: Option<(&str, &str)>,
    ) -> Result<WebSocketStream<TokioIo<Upgraded>>, SessionsManagerClientError> {
        let mut url = self.api.endpoint(endpoint)?;
        if let Some((name, value)) = query {
            url.query_pairs_mut().append_pair(name, value);
        }

        tokio::time::timeout(WEBSOCKET_UPGRADE_TIMEOUT, async {
            let headers = self.credentials.control_plane_headers().await?;
            let sent_authorization = headers.contains_key(AUTHORIZATION);
            let error = match self.upgrade(&url, headers).await {
                Ok(stream) => return Ok(stream),
                Err(error) => error,
            };
            let SessionsManagerClientError::WebSocketUpgrade(ConnectError::Upgrade(
                UpgradeFailure::Upgrade(UpgradeConnectionError::ProtocolSwitch(status)),
            )) = &error
            else {
                return Err(error);
            };
            self.check_refused(*status, sent_authorization)?;
            Err(match *status {
                // The names in the path were validated, so the route itself isn't there.
                StatusCode::NOT_FOUND => SessionsManagerClientError::QueueSplitsNotServed,
                status => SessionsManagerClientError::HttpStatus(status),
            })
        })
        .await
        .map_err(|_| SessionsManagerClientError::WebSocketUpgradeTimeout)?
    }

    /// Opens the WebSocket at `url`. The caller bounds the wait.
    async fn upgrade(
        &self,
        url: &Url,
        headers: HeaderMap,
    ) -> Result<WebSocketStream<TokioIo<Upgraded>>, SessionsManagerClientError> {
        let mut request = Request::builder().uri(url.as_str()).body(Vec::new())?;
        request.headers_mut().extend(headers);

        // The upgrade request never carries a body, so the (always-empty) `Vec<u8>` built above is
        // simply dropped in favor of the client's own `Empty<Bytes>` body type.
        Ok(
            connect_ws_direct(request, UpgradeContract::Direct, |request| async {
                let response = self
                    .websocket
                    .request(request.map(|_| Empty::<Bytes>::new()))
                    .await
                    .map_err(|error| Box::new(error) as BoxError)?;
                Ok(response.map(|body| {
                    body.map_err(|error| Box::new(error) as BoxError)
                        .boxed_unsync()
                }))
            })
            .await?,
        )
    }
}

impl SessionsManagerTransport for DirectTransport {
    /// Ignores `subscription_options`: only the operator-hosted sessions-manager reads them, and
    /// the standalone and MetalBear Cloud sessions-managers select no tasks by their tags.
    async fn subscribe_assignments(
        &self,
        scope: &ServiceScope,
        subscription: &AssignmentSubscription,
        _subscription_options: Option<&str>,
    ) -> Result<ControlPlaneEventStream, SessionsManagerClientError> {
        let deadline = Instant::now() + RESPONSE_HEADER_TIMEOUT;
        let endpoint = self
            .api
            .endpoint(ControlPlaneEndpoint::Assignments { scope })?;
        tracing::debug!(
            %endpoint,
            subscription = ?subscription,
            "requesting sessions-manager assignments"
        );
        // The whole attempt, credentials included, shares one deadline: a provider that has to
        // fetch something before it can answer is part of what makes subscribing slow.
        let credentials =
            with_deadline(Some(deadline), self.credentials.control_plane_headers()).await??;
        let sent_authorization = credentials.contains_key(AUTHORIZATION);
        let request = self
            .http
            .get(endpoint)
            .query(subscription)
            .headers(credentials)
            .header(ACCEPT, "text/event-stream")
            .send();
        let response = with_deadline(Some(deadline), request).await??;
        self.check_refused(response.status(), sent_authorization)?;
        verify_event_stream(response.status(), response.headers())?;

        Ok(ControlPlaneEventStream::from_bytes(response.bytes_stream()))
    }

    async fn connect_data_plane<E: ProtocolEndpoint + Send + Unpin + 'static>(
        &self,
        assignment: ConnectionAssignment,
    ) -> Result<OperatorConnection<E>, SessionsManagerClientError> {
        Ok(OperatorConnection::new(
            self.connect_websocket(&assignment).await?,
        ))
    }
}

/// Headers that authorize the data-plane upgrade for `assignment`.
///
/// A standalone sessions-manager validates the assignment's one-use credential from the standard
/// `Authorization` header. [`CredentialProvider`] headers use their own names, so both can travel
/// on the same upgrade request.
fn data_plane_authorization_headers(
    assignment: &ConnectionAssignment,
) -> Result<HeaderMap, SessionsManagerClientError> {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, assignment_authorization(assignment)?);
    Ok(headers)
}

/// Accepts only hierarchical HTTP(S) URLs without query or fragment, and normalizes the path to
/// end in `/` so endpoint segments are appended rather than replacing the last one.
fn validate_base_url(mut base_url: Url) -> Result<Url, SessionsManagerClientError> {
    if !matches!(base_url.scheme(), "http" | "https")
        || base_url.cannot_be_a_base()
        || base_url.host().is_none()
        || base_url.query().is_some()
        || base_url.fragment().is_some()
    {
        return Err(SessionsManagerClientError::InvalidBaseUrl);
    }

    if !base_url.path().ends_with('/') {
        let path = format!("{}/", base_url.path());
        base_url.set_path(&path);
    }

    Ok(base_url)
}

#[cfg(test)]
mod tests {
    use axum::{Router, response::IntoResponse};
    use futures::future::{BoxFuture, FutureExt};
    use mirrord_sessions_manager_protocol::ServiceScope;
    use tokio::net::TcpListener;

    use super::*;
    use crate::{IntproxyClient, LoginToken, LoginTokenCredentials, SessionsManagerConnectInfo};

    struct NoLogin;

    impl LoginTokenSource for NoLogin {
        fn login_token(
            &self,
        ) -> BoxFuture<'_, Result<Option<LoginToken>, SessionsManagerClientError>> {
            std::future::ready(Ok(None)).boxed()
        }
    }

    struct FixedLogin;

    impl LoginTokenSource for FixedLogin {
        fn login_token(
            &self,
        ) -> BoxFuture<'_, Result<Option<LoginToken>, SessionsManagerClientError>> {
            std::future::ready(Ok(Some(LoginToken::from("login-token".to_owned())))).boxed()
        }
    }

    /// Connects an intproxy authenticating with `login` to a sessions-manager that answers every
    /// request with `status`, and returns the error the connect fails with.
    async fn connect_error(
        status: StatusCode,
        login: Arc<dyn LoginTokenSource>,
    ) -> SessionsManagerClientError {
        let app = Router::new().fallback(move || async move { status.into_response() });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url =
            Url::parse(&format!("http://{}/sm", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let transport = DirectTransport::new(base_url.clone())
            .unwrap()
            .with_credentials(Arc::new(LoginTokenCredentials::new(login, &base_url)));
        let client = IntproxyClient::with_transport(
            SessionsManagerConnectInfo {
                scope: ServiceScope {
                    environment: "staging".to_owned(),
                    service: "api".to_owned(),
                },
                user_session_id: "session".to_owned(),
                replica_filter: None,
                agent_selector: None,
                assigned_replica: None,
                task_owner: false,
                login_url: None,
                api_key_client: false,
            },
            transport,
        )
        .unwrap();

        client.connect(Duration::from_secs(5)).await.unwrap_err()
    }

    /// No login token was sent, so `mirrord login` is not what refused the session, and the 401
    /// is reported as is.
    #[tokio::test]
    async fn a_401_without_a_login_token_is_reported_as_the_bare_status() {
        let error = connect_error(StatusCode::UNAUTHORIZED, Arc::new(NoLogin)).await;

        assert!(
            matches!(
                error,
                SessionsManagerClientError::HttpStatus(StatusCode::UNAUTHORIZED)
            ),
            "got {error:?}"
        );
    }

    /// sessions-manager never answers 403, so even with a login token sent, a 403 is the
    /// fronting proxy's, and the login is not blamed for it.
    #[tokio::test]
    async fn a_403_with_a_login_token_blames_the_proxy() {
        let error = connect_error(StatusCode::FORBIDDEN, Arc::new(FixedLogin)).await;

        assert!(
            matches!(error, SessionsManagerClientError::Forbidden),
            "got {error:?}"
        );
    }

    #[test]
    fn explicit_url_is_used_as_set() {
        let endpoint = SessionsManagerEndpoint::resolve(Some("https://sm.example.com/sm")).unwrap();

        assert_eq!(endpoint.url.as_str(), "https://sm.example.com/sm");
        assert_eq!(endpoint.source, EndpointSource::Explicit);
    }

    #[test]
    fn metalbear_cloud_is_the_default() {
        let endpoint = SessionsManagerEndpoint::resolve(None).unwrap();

        assert_eq!(
            endpoint.url.as_str(),
            "https://sm-aws-use1.app.metalbear.com/sm"
        );
        assert_eq!(endpoint.source, EndpointSource::Default);
        DirectTransport::new(endpoint.url).expect("the default must be a valid base URL");
    }

    #[test]
    fn display_hides_credentials() {
        let endpoint = SessionsManagerEndpoint::resolve(Some(
            "https://user:password@sm.example.com/sm?token=secret#fragment",
        ))
        .unwrap();

        assert_eq!(endpoint.to_string(), "https://sm.example.com/sm");
    }

    /// An explicit URL that doesn't parse is an error, not a reason to fall back to MetalBear
    /// Cloud.
    #[test]
    fn invalid_explicit_url_is_an_error() {
        assert!(matches!(
            SessionsManagerEndpoint::resolve(Some("not a url")),
            Err(SessionsManagerClientError::Url(_))
        ));
    }
}
