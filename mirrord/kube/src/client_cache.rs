//! One kube [`Client`] per process for each cluster and user.
//!
//! Building a kube client runs the kubeconfig's exec credential helper (for example `kubelogin`),
//! which can take seconds and can prompt the user. One mirrord process needs a client in several
//! places, such as the operator check, the certified operator client and the agent setup, so each
//! building its own ran the helper again. [`shared_client_builder`] builds the client once per
//! [`ClientKey`], and every caller layers its own retries or rerouting over a clone of it.
//!
//! The client caches the helper's token itself and refreshes it shortly before it expires, so
//! sharing one client also shares that refresh.
//!
//! The config's extra `headers` go on each request instead of into the shared client, so callers
//! that add their own, such as the operator's client certificate, still share it.

use std::{
    collections::HashMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use http::{HeaderName, HeaderValue};
use kube::{
    Client, Config,
    client::{Body, ClientBuilder},
};
use tower::{BoxError, Service};

use crate::error::{KubeApiError, Result};

/// What decides how a client reaches and authenticates to the cluster. Two configs with the same
/// key build clients that behave the same, so they share one.
///
/// It's taken from the resolved [`Config`], not from what the config was resolved from (the
/// kubeconfig paths, the context, an operator login). Those matter only through the cluster, the
/// user and the TLS settings they pick, which are all here.
///
/// The config's extra `headers` aren't part of it: [`ThroughClient`] adds them per request.
///
/// No `Debug`: the user entry can hold a token.
#[derive(PartialEq, Eq, Hash)]
pub struct ClientKey {
    cluster_url: String,
    default_namespace: String,
    root_cert: Option<Vec<Vec<u8>>>,
    root_cert_file: Option<PathBuf>,
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    accept_invalid_certs: bool,
    /// The kubeconfig user, serialized whole: the exec helper's command, arguments and
    /// environment, or a token or certificate. A different helper is a different key.
    auth_info: String,
    disable_compression: bool,
    proxy_url: Option<String>,
    tls_server_name: Option<String>,
    default_retry: bool,
}

impl ClientKey {
    pub fn of(config: &Config) -> Result<Self> {
        Ok(Self {
            cluster_url: config.cluster_url.to_string(),
            default_namespace: config.default_namespace.clone(),
            root_cert: config.root_cert.clone(),
            root_cert_file: config.root_cert_file.clone(),
            connect_timeout: config.connect_timeout,
            read_timeout: config.read_timeout,
            write_timeout: config.write_timeout,
            accept_invalid_certs: config.accept_invalid_certs,
            auth_info: serde_json::to_string(&config.auth_info).map_err(KubeApiError::ClientKey)?,
            disable_compression: config.disable_compression,
            proxy_url: config.proxy_url.as_ref().map(ToString::to_string),
            tls_server_name: config.tls_server_name.clone(),
            default_retry: config.default_retry,
        })
    }
}

/// The clients this process built, one per [`ClientKey`].
static CLIENTS: LazyLock<Mutex<HashMap<ClientKey, Client>>> = LazyLock::new(Default::default);

/// The process's client for `config`, built on first use. A failed build isn't kept, so the
/// next caller tries again.
///
/// The lock is held while the client builds, so two callers that need the same client at once
/// run the credential helper once, not twice.
fn shared_client(config: &Config) -> Result<Client> {
    let key = ClientKey::of(config)?;
    // A poisoned lock means a build panicked; the map only ever holds finished clients.
    let mut clients = CLIENTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(client) = clients.get(&key) {
        return Ok(client.clone());
    }

    // Without the headers: whoever builds it first must not leave theirs on everyone's requests.
    // See #5493.
    let mut shared_config = config.clone();
    shared_config.headers.clear();
    let client = Client::try_from(shared_config)?;
    clients.insert(key, client.clone());
    Ok(client)
}

/// A [`ClientBuilder`] over the process's shared client for `config`, for the caller to add its
/// own layers to. It sends `config.headers` on every request. Its `valid_until` and default
/// namespace are the shared client's.
pub fn shared_client_builder(config: &Config) -> Result<ClientBuilder<ThroughClient>> {
    let client = shared_client(config)?;
    let valid_until = *client.valid_until();
    let default_namespace = client.default_namespace().to_owned();
    let through = ThroughClient {
        client,
        headers: Arc::new(config.headers.clone()),
    };

    Ok(ClientBuilder::new(through, default_namespace).with_valid_until(valid_until))
}

/// The service behind [`shared_client_builder`]: sends each request through the shared client,
/// with the caller's headers added.
#[derive(Clone)]
pub struct ThroughClient {
    client: Client,
    headers: Arc<Vec<(HeaderName, HeaderValue)>>,
}

impl Service<http::Request<Body>> for ThroughClient {
    type Response = http::Response<Body>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// The shared client waits for its own readiness inside [`Client::send`].
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        request.headers_mut().extend(self.headers.iter().cloned());
        let client = self.client.clone();
        Box::pin(async move { client.send(request).await.map_err(BoxError::from) })
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use kube::config::{ExecConfig, ExecInteractiveMode};
    use rstest::rstest;

    use super::*;

    /// The file `name` in `src/testdata`, from the test's runfiles (the BUILD file's `data`).
    fn testdata(name: &str) -> PathBuf {
        mirrord_runfiles::runfile(&format!("kube/src/testdata/{name}"))
    }

    /// A config whose exec helper appends a line to `runs` each time it runs. Nothing listens on
    /// its cluster URL: building a client sends no request.
    fn config_with_counting_helper(runs: &Path) -> Config {
        let (command, mut args) = if cfg!(windows) {
            let script = testdata("count_helper_runs.cmd");
            (script.display().to_string(), Vec::new())
        } else {
            let script = testdata("count_helper_runs.sh");
            ("sh".to_owned(), vec![script.display().to_string()])
        };
        args.push(runs.display().to_string());
        args.push(testdata("exec_credential.json").display().to_string());

        let mut config = Config::new("http://127.0.0.1:1".parse().expect("a valid test URL"));
        config.auth_info.exec = Some(ExecConfig {
            api_version: Some("client.authentication.k8s.io/v1".to_owned()),
            command: Some(command),
            args: Some(args),
            interactive_mode: Some(ExecInteractiveMode::Never),
            ..Default::default()
        });
        config
    }

    /// How many times the fake helper ran: one line per run, no file if it never ran.
    fn helper_runs(runs: &Path) -> usize {
        match std::fs::read_to_string(runs) {
            Ok(lines) => lines.lines().count(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("failed to read the runs file {}: {error}", runs.display()),
        }
    }

    /// One difference between two configs that must give each its own client.
    enum Change {
        /// Another context's cluster, or an operator login's URL.
        Cluster,
        /// Another context's default namespace.
        Namespace,
        /// Another argument to the same exec helper, such as another `--server-id`.
        HelperArgument,
        /// Another exec helper.
        HelperCommand,
        /// `accept_invalid_certificates` set.
        AcceptInvalidCertificates,
        /// A bearer token, as an operator login has, instead of the helper.
        Token,
    }

    impl Change {
        fn apply(&self, config: &mut Config) {
            let exec = config
                .auth_info
                .exec
                .as_mut()
                .expect("the test config has a helper");
            match self {
                Change::Cluster => {
                    config.cluster_url = "http://127.0.0.2:1".parse().expect("a valid test URL")
                }
                Change::Namespace => config.default_namespace = "other".to_owned(),
                Change::HelperArgument => exec
                    .args
                    .get_or_insert_with(Vec::new)
                    .push("--other".to_owned()),
                Change::HelperCommand => exec.command = Some("other-helper".to_owned()),
                Change::AcceptInvalidCertificates => config.accept_invalid_certs = true,
                Change::Token => {
                    config.auth_info.exec = None;
                    config.auth_info.token = Some("login-token".to_owned().into());
                }
            }
        }
    }

    #[rstest]
    #[case::cluster(Change::Cluster)]
    #[case::namespace(Change::Namespace)]
    #[case::helper_argument(Change::HelperArgument)]
    #[case::helper_command(Change::HelperCommand)]
    #[case::accept_invalid_certificates(Change::AcceptInvalidCertificates)]
    #[case::token(Change::Token)]
    fn a_config_that_differs_gets_a_client_of_its_own(#[case] change: Change) {
        let base = config_with_counting_helper(Path::new("runs"));
        let mut changed = base.clone();
        change.apply(&mut changed);

        let base = ClientKey::of(&base).expect("the base config has a key");
        let changed = ClientKey::of(&changed).expect("the changed config has a key");
        assert!(
            base != changed,
            "a client for one cluster or user must never serve another"
        );
    }

    /// The same config, resolved twice (for the operator check, then for the agent), shares one
    /// client, and the helper runs for the first only.
    #[tokio::test]
    async fn one_client_per_key_runs_the_helper_once() {
        let dir = tempfile::tempdir().expect("a temp dir for the runs file");
        let runs = dir.path().join("runs");
        let config = config_with_counting_helper(&runs);

        shared_client_builder(&config).expect("the first client builds");
        shared_client_builder(&config.clone()).expect("the second client comes from the cache");
        assert_eq!(
            helper_runs(&runs),
            1,
            "the second client must reuse the first"
        );

        let mut other_cluster = config.clone();
        Change::Cluster.apply(&mut other_cluster);
        shared_client_builder(&other_cluster).expect("the other cluster's client builds");
        assert_eq!(
            helper_runs(&runs),
            2,
            "another cluster gets a client, and a helper run, of its own"
        );
    }

    /// A header the caller adds, as the operator's certified client adds its certificate.
    const EXTRA_HEADER: HeaderName = HeaderName::from_static("x-extra-header");

    /// A client with an extra header, such as the certified operator client, reuses the plain
    /// client's credential instead of running the helper again.
    #[tokio::test]
    async fn an_extra_header_shares_the_client() {
        let dir = tempfile::tempdir().expect("a temp dir for the runs file");
        let runs = dir.path().join("runs");
        let plain = config_with_counting_helper(&runs);
        let mut with_header = plain.clone();
        with_header
            .headers
            .push((EXTRA_HEADER, HeaderValue::from_static("certificate")));

        shared_client_builder(&plain).expect("the plain client builds");
        shared_client_builder(&with_header).expect("the client with a header builds");

        assert_eq!(
            helper_runs(&runs),
            1,
            "a header is per request, so it must not cost another helper run"
        );
    }

    /// A server that answers every request with `{}` and records each request's
    /// [`EXTRA_HEADER`], or `None` for a request without it.
    async fn header_recording_server() -> (http::Uri, Arc<Mutex<Vec<Option<String>>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().fallback(move |headers: http::HeaderMap| {
            let recorded = recorded.clone();
            async move {
                let value = headers
                    .get(EXTRA_HEADER)
                    .map(|value| value.to_str().expect("an ASCII test header").to_owned());
                recorded.lock().expect("the recorder lock").push(value);
                "{}"
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a local port for the test server");
        let address = listener.local_addr().expect("the test server's address");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let url = format!("http://{address}")
            .parse()
            .expect("a valid test URL");
        (url, seen)
    }

    /// The extra header goes on every request of the client that asked for it, and on none of
    /// the plain client's, though both share one underlying client.
    #[tokio::test]
    async fn an_extra_header_goes_on_every_request_of_its_client_only() {
        let (url, seen) = header_recording_server().await;
        let plain = Config::new(url);
        let mut with_header = plain.clone();
        with_header
            .headers
            .push((EXTRA_HEADER, HeaderValue::from_static("certificate")));
        let with_header = shared_client_builder(&with_header)
            .expect("the client with a header builds")
            .build();
        let plain = shared_client_builder(&plain)
            .expect("the plain client builds")
            .build();

        for path in ["/first", "/second"] {
            let request = http::Request::get(path)
                .body(Vec::new())
                .expect("a valid test request");
            with_header
                .request_text(request)
                .await
                .expect("the server answers");
        }
        let request = http::Request::get("/plain")
            .body(Vec::new())
            .expect("a valid test request");
        plain
            .request_text(request)
            .await
            .expect("the server answers");

        let certificate = Some("certificate".to_owned());
        assert_eq!(
            *seen.lock().expect("the recorder lock"),
            [certificate.clone(), certificate, None],
            "the header goes on each of its client's requests, and never on the plain client's"
        );
    }
}
