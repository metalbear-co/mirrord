//! What a standalone intproxy presents to sessions-manager, with the agent's API key configured in
//! the same environment.
//!
//! The test sets the API key in the environment, which the other unit tests expect to be unset.
//! nextest runs each test in a process of its own, so they don't see it.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    DirectTransport, IntproxyClient, LoginToken, LoginTokenSource, ServiceScope,
    SessionsManagerClientError, SessionsManagerConnectInfo, SessionsManagerEndpoint,
};
use axum::{
    Router,
    http::{StatusCode, Uri, header::AUTHORIZATION},
    response::IntoResponse,
};
use futures::future::{BoxFuture, FutureExt};
use tokio::net::TcpListener;

struct FixedLogin;

impl LoginTokenSource for FixedLogin {
    fn login_token(&self) -> BoxFuture<'_, Result<Option<LoginToken>, SessionsManagerClientError>> {
        std::future::ready(Ok(Some(LoginToken::from("login-token".to_owned())))).boxed()
    }
}

/// The intproxy authenticates with the login token and never exchanges the API key, which
/// sessions-manager refuses from an intproxy, and a refused login points the user at
/// `mirrord login` rather than at a bare status. Only a session that recorded
/// [`SessionsManagerConnectInfo::api_key_client`], as `mirrord ci` does, presents the token the
/// key is exchanged for, and its refusal names the key.
///
/// One test, since both halves set the process-wide environment the client reads.
#[tokio::test]
async fn intproxy_presents_the_api_key_token_only_when_the_session_says_so() {
    let recorded_requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = recorded_requests.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: axum::http::HeaderMap| {
        let recorded = recorded.clone();
        async move {
            let authorization = headers
                .get(AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_owned());
            recorded
                .lock()
                .unwrap()
                .push((uri.path().to_owned(), authorization));
            if uri.path() == "/api/v2/token" {
                // `exp` far in the future, so the client may reuse it.
                return axum::Json(serde_json::json!({
                    "token": "e30.eyJleHAiOjQxMDI0NDQ4MDB9.sig"
                }))
                .into_response();
            }
            StatusCode::UNAUTHORIZED.into_response()
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // SAFETY: nextest runs each test in a process of its own, and nothing in this one reads the
    // environment yet.
    unsafe {
        std::env::set_var("MIRRORD_METALBEAR_CLOUD_URL", format!("http://{address}"));
        std::env::set_var("MIRRORD_SESSIONS_MANAGER_API_KEY", "metalbear_key_test");
    }

    let endpoint = SessionsManagerEndpoint::resolve(Some(&format!("http://{address}/sm"))).unwrap();
    let connect_info = SessionsManagerConnectInfo {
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
    };
    let transport =
        DirectTransport::intproxy_from_env(endpoint.clone(), Some(Arc::new(FixedLogin))).unwrap();
    let client = IntproxyClient::with_transport(connect_info.clone(), transport).unwrap();

    let error = client.connect(Duration::from_secs(5)).await.unwrap_err();

    assert!(
        matches!(error, SessionsManagerClientError::LoginTokenRejected),
        "a 401 should be reported as a refused login, got {error:?}"
    );
    {
        let mut requests = recorded_requests.lock().unwrap();
        assert!(!requests.is_empty());
        for (path, authorization) in requests.iter() {
            assert!(path.starts_with("/sm/"), "unexpected request to {path}");
            assert_eq!(authorization.as_deref(), Some("Bearer login-token"));
        }
        requests.clear();
    }

    let client = IntproxyClient::new(
        SessionsManagerConnectInfo {
            api_key_client: true,
            ..connect_info
        },
        endpoint,
        Some(Arc::new(FixedLogin)),
    )
    .unwrap();

    let error = client.connect(Duration::from_secs(5)).await.unwrap_err();

    assert!(
        matches!(error, SessionsManagerClientError::ApiKeyClientRejected),
        "a 401 should be reported as a refused API-key token, got {error:?}"
    );
    let requests = recorded_requests.lock().unwrap();
    assert!(
        requests.iter().any(|(path, _)| path == "/api/v2/token"),
        "the API key should be exchanged"
    );
    for (path, authorization) in requests.iter().filter(|(path, _)| path.starts_with("/sm/")) {
        assert_eq!(
            authorization.as_deref(),
            Some("Bearer e30.eyJleHAiOjQxMDI0NDQ4MDB9.sig"),
            "{path} should carry the exchanged token"
        );
    }
}
