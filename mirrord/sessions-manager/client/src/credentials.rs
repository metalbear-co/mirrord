//! Credentials sent with sessions-manager requests.
//!
//! Two independent mechanisms live here, and a deployment may use either, both, or neither:
//!
//! - [`SharedSecretCredentials`] proves a request may reach sessions-manager at all, to an
//!   authenticating proxy or load balancer placed in front of it.
//! - An identity credential proves *who* is calling to sessions-manager itself. Each side of a
//!   session has its own: an agent exchanges a long-lived MetalBear API key for a short-lived token
//!   ([`CloudTokenCredentials`]), and an intproxy presents the developer's `mirrord login` token
//!   ([`LoginTokenCredentials`]).
//!
//! Neither is the per-assignment authorization the control plane hands out; that one is minted
//! per data-plane connection and travels with the assignment.

mod cloud_token;
mod login_token;
mod shared_secret;

use std::sync::Arc;

pub use cloud_token::{CloudTokenCredentials, SESSIONS_MANAGER_URL_DEFAULT, cloud_url_from_env};
use futures::future::{BoxFuture, FutureExt};
pub use login_token::{LoginToken, LoginTokenCredentials, LoginTokenSource};
use reqwest::header::HeaderMap;
pub use shared_secret::SharedSecretCredentials;
use url::Url;

use crate::{error::SessionsManagerClientError, transport::EndpointSource};

/// Supplies the headers that authenticate a client's sessions-manager requests.
///
/// The two planes are asked separately because they do not authenticate against the same thing.
/// The control plane is a plain HTTP/SSE API that has to establish the caller's identity from
/// scratch on every request; the data-plane upgrade sends its headers alongside the single-use
/// credential the control plane minted for that one assignment, which is always sent under
/// `authorization` and replaces any `authorization` header the provider returns. A credential
/// that belongs to only one of the two would otherwise have to be filtered out by the transport
/// that must not send it.
///
/// Producing the headers is asynchronous because a provider may have to reach the network for
/// them (see [`CloudTokenCredentials`]). Both callers are already inside a deadline-bounded async
/// path, so a slow or failing provider fails the attempt that needed it and is retried with it,
/// rather than being handled out of band.
pub trait CredentialProvider: Send + Sync {
    fn control_plane_headers(&self)
    -> BoxFuture<'_, Result<HeaderMap, SessionsManagerClientError>>;

    /// Defaults to [`CredentialProvider::control_plane_headers`], which is right for anything
    /// that authenticates the client to a fronting proxy: the proxy sees both planes and has to
    /// be satisfied by both.
    fn data_plane_headers(&self) -> BoxFuture<'_, Result<HeaderMap, SessionsManagerClientError>> {
        self.control_plane_headers()
    }

    /// The error to report when sessions-manager answers a control-plane request that carried
    /// this provider's `Authorization` header with `401 Unauthorized`, for a credential that can
    /// tell the user how to fix it. [`None`] reports the bare status, as does a 401 to a request
    /// without `Authorization`, which no identity credential was sent with.
    fn unauthorized_error(&self) -> Option<SessionsManagerClientError> {
        None
    }
}

fn ready_headers(
    headers: HeaderMap,
) -> BoxFuture<'static, Result<HeaderMap, SessionsManagerClientError>> {
    std::future::ready(Ok(headers)).boxed()
}

/// Supplies no headers for directly reachable sessions-manager deployments.
#[derive(Default)]
pub(crate) struct NoCredentials;

impl CredentialProvider for NoCredentials {
    fn control_plane_headers(
        &self,
    ) -> BoxFuture<'_, Result<HeaderMap, SessionsManagerClientError>> {
        ready_headers(HeaderMap::new())
    }
}

/// The shared secret the environment configures together with the caller's identity credential,
/// which may be both mechanisms at once: they answer to different parties (a fronting proxy, and
/// sessions-manager itself), so neither implies nor excludes the other.
struct EnvCredentials {
    shared_secret: Option<SharedSecretCredentials>,
    identity: Option<Box<dyn CredentialProvider>>,
}

impl CredentialProvider for EnvCredentials {
    fn control_plane_headers(
        &self,
    ) -> BoxFuture<'_, Result<HeaderMap, SessionsManagerClientError>> {
        async move {
            let mut headers = HeaderMap::new();
            if let Some(shared_secret) = &self.shared_secret {
                headers.extend(shared_secret.control_plane_headers().await?);
            }
            if let Some(identity) = &self.identity {
                headers.extend(identity.control_plane_headers().await?);
            }
            Ok(headers)
        }
        .boxed()
    }

    fn data_plane_headers(&self) -> BoxFuture<'_, Result<HeaderMap, SessionsManagerClientError>> {
        async move {
            let mut headers = HeaderMap::new();
            if let Some(shared_secret) = &self.shared_secret {
                headers.extend(shared_secret.data_plane_headers().await?);
            }
            if let Some(identity) = &self.identity {
                headers.extend(identity.data_plane_headers().await?);
            }
            Ok(headers)
        }
        .boxed()
    }

    /// Explains a 401 by the identity credential, the one sessions-manager itself checks. With a
    /// shared secret configured too, the 401 may as well come from the fronting proxy refusing
    /// that secret, so a refused login or exchanged API key names both.
    fn unauthorized_error(&self) -> Option<SessionsManagerClientError> {
        match self.identity.as_ref()?.unauthorized_error()? {
            SessionsManagerClientError::LoginTokenRejected if self.shared_secret.is_some() => {
                Some(SessionsManagerClientError::LoginTokenOrSharedSecretRejected)
            }
            SessionsManagerClientError::ApiKeyClientRejected if self.shared_secret.is_some() => {
                Some(SessionsManagerClientError::ApiKeyClientOrSharedSecretRejected)
            }
            error => Some(error),
        }
    }
}

/// The credentials an agent uses unless the caller supplies its own: the environment's shared
/// secret and API key.
pub(crate) fn credentials_from_env(
    source: EndpointSource,
) -> Result<Arc<dyn CredentialProvider>, SessionsManagerClientError> {
    let cloud = CloudTokenCredentials::from_env()?;
    if let Some(cloud) = &cloud {
        tracing::debug!(
            endpoint = %cloud.endpoint,
            "authenticating sessions-manager control-plane requests with a MetalBear cloud token"
        );
    }

    with_shared_secret_from_env(
        source,
        cloud.map(|cloud| Box::new(cloud) as Box<dyn CredentialProvider>),
    )
}

/// The credentials an intproxy uses: the environment's shared secret and the developer's login
/// token from `login_tokens`. The API key in the environment is never read here, since
/// sessions-manager refuses it from an intproxy unless it admits API-key clients: a `mirrord ci`
/// session that relies on that passes it in as `login_tokens`
/// ([`SessionsManagerConnectInfo::login_tokens`](crate::SessionsManagerConnectInfo::login_tokens)).
pub(crate) fn intproxy_credentials_from_env(
    source: EndpointSource,
    login_tokens: Option<Arc<dyn LoginTokenSource>>,
    base_url: &Url,
) -> Result<Arc<dyn CredentialProvider>, SessionsManagerClientError> {
    let login = login_tokens.map(|source| {
        tracing::debug!(
            "authenticating sessions-manager control-plane requests with a mirrord login token"
        );
        Box::new(LoginTokenCredentials::new(source, base_url)) as Box<dyn CredentialProvider>
    });

    with_shared_secret_from_env(source, login)
}

fn with_shared_secret_from_env(
    source: EndpointSource,
    identity: Option<Box<dyn CredentialProvider>>,
) -> Result<Arc<dyn CredentialProvider>, SessionsManagerClientError> {
    with_shared_secret(source, SharedSecretCredentials::from_env()?, identity)
}

/// Combines `shared_secret` and `identity` into the credentials sent to the sessions-manager
/// chosen by `source`.
///
/// The shared secret belongs to a proxy in front of a sessions-manager the user deployed, so it
/// requires an explicit URL: sent to the MetalBear Cloud default instead, it would hand that
/// proxy's secret to a third party, and the session would fail there anyway.
fn with_shared_secret(
    source: EndpointSource,
    shared_secret: Option<SharedSecretCredentials>,
    identity: Option<Box<dyn CredentialProvider>>,
) -> Result<Arc<dyn CredentialProvider>, SessionsManagerClientError> {
    if shared_secret.is_some() {
        if source == EndpointSource::Default {
            return Err(SessionsManagerClientError::SharedSecretWithoutUrl);
        }
        tracing::debug!("authenticating sessions-manager connections with a shared secret");
    }

    match (shared_secret, identity) {
        (None, None) => Ok(Arc::new(NoCredentials)),
        (shared_secret, identity) => Ok(Arc::new(EnvCredentials {
            shared_secret,
            identity,
        })),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::{
        cloud_token::{
            SESSIONS_MANAGER_API_KEY_ENV,
            tests::{TokenEndpoint, token},
        },
        shared_secret::{AUTH_HEADER_NAME, SESSIONS_MANAGER_AUTH_TOKEN_ENV},
        *,
    };

    /// Both mechanisms configured at once: the proxy secret goes to both planes, the cloud token
    /// only to the control plane.
    #[tokio::test]
    async fn both_mechanisms_can_be_configured_at_once() {
        let endpoint = TokenEndpoint::start([(StatusCode::OK, token("abc"))]).await;
        let credentials = EnvCredentials {
            shared_secret: Some(SharedSecretCredentials::new("shhh").unwrap()),
            identity: Some(Box::new(endpoint.credentials())),
        };

        let control_plane = credentials.control_plane_headers().await.unwrap();
        let data_plane = credentials.data_plane_headers().await.unwrap();

        assert_eq!(control_plane.get(AUTH_HEADER_NAME).unwrap(), "shhh");
        assert!(control_plane.contains_key(reqwest::header::AUTHORIZATION));
        assert_eq!(data_plane.get(AUTH_HEADER_NAME).unwrap(), "shhh");
        assert!(!data_plane.contains_key(reqwest::header::AUTHORIZATION));
    }

    /// A shared secret refused by the fronting proxy also comes back as a 401, so a refused login
    /// names it too.
    #[test]
    fn a_refused_login_names_the_shared_secret_when_one_is_configured() {
        struct NoLogin;

        impl LoginTokenSource for NoLogin {
            fn login_token(
                &self,
            ) -> BoxFuture<'_, Result<Option<LoginToken>, SessionsManagerClientError>> {
                std::future::ready(Ok(None)).boxed()
            }
        }

        let base_url = Url::parse("https://sm.example.com/sm").unwrap();
        let credentials = |shared_secret: Option<&str>| EnvCredentials {
            shared_secret: shared_secret
                .map(|secret| SharedSecretCredentials::new(secret).unwrap()),
            identity: Some(Box::new(LoginTokenCredentials::new(
                Arc::new(NoLogin),
                &base_url,
            ))),
        };

        assert!(matches!(
            credentials(None).unauthorized_error(),
            Some(SessionsManagerClientError::LoginTokenRejected)
        ));
        assert!(matches!(
            credentials(Some("shhh")).unauthorized_error(),
            Some(SessionsManagerClientError::LoginTokenOrSharedSecretRejected)
        ));
    }

    /// Without an API key the provider is not built at all, and a client with neither mechanism
    /// configured sends no credential headers.
    #[tokio::test]
    async fn is_a_no_op_when_the_api_key_is_unset() {
        for name in [
            SESSIONS_MANAGER_API_KEY_ENV,
            SESSIONS_MANAGER_AUTH_TOKEN_ENV,
        ] {
            assert!(
                std::env::var(name).is_err(),
                "{name} must not be set while these tests run"
            );
        }

        assert!(CloudTokenCredentials::from_env().unwrap().is_none());
        assert!(
            credentials_from_env(EndpointSource::Default)
                .unwrap()
                .control_plane_headers()
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// The shared secret goes only to a sessions-manager the user pointed at, never to the
    /// MetalBear Cloud default.
    #[tokio::test]
    async fn shared_secret_requires_an_explicit_url() {
        let shared_secret = || Some(SharedSecretCredentials::new("shhh").unwrap());

        assert!(matches!(
            with_shared_secret(EndpointSource::Default, shared_secret(), None),
            Err(SessionsManagerClientError::SharedSecretWithoutUrl)
        ));

        let headers = with_shared_secret(EndpointSource::Explicit, shared_secret(), None)
            .unwrap()
            .control_plane_headers()
            .await
            .unwrap();
        assert_eq!(headers.get(AUTH_HEADER_NAME).unwrap(), "shhh");
    }
}
