use std::{sync::Once, time::Duration};

use kube::{
    client::{retry::RetryPolicy, ClientBuilder},
    Client, Config,
};
use rstest::fixture;
use tower::{buffer::BufferLayer, retry::RetryLayer, timeout::TimeoutLayer};

static CRYPTO_PROVIDER_INSTALLED: Once = Once::new();

/// How long one attempt of an API request of a [`KubeClient`] built from a [`Config`] may take to
/// return its response head. The API server ends an ordinary request after a minute of its own, so
/// one still unanswered then means the connection or the server is gone. Past the bound the
/// request fails with an error: a plain call returns it to the test, which fails instead of being
/// held until the runner kills it, while a [`Watcher`](crate::utils::watch::Watcher) wait logs it
/// and retries with backoff, so such a wait is bounded only by a timeout of its own or by the
/// runner.
///
/// The bound covers the response head only, so streams that stay open for the rest of the test
/// (watches, logs with `follow`, exec and port-forward upgrades) are not cut by it. That is also
/// why it is not [`Config::read_timeout`], which would cut them.
///
/// kube's retry of 429, 503 and 504 answers ([`Config::default_retry`]) runs outside the bound, so
/// a call that keeps getting 503 for longer than a minute, such as while the operator restarts,
/// still goes through once the server recovers, within [`CALL_TIMEOUT`]; one that keeps getting
/// 503 past that fails with `request timed out`, not with the 503. An attempt that gets no answer
/// is an error, which that policy does not retry. kube's own retry sits inside any layer a
/// [`ClientBuilder`] adds, so the client is built without it and the same retry is layered outside
/// the bound, over a buffer: the retry clones the service it wraps, and kube's boxed stack is not
/// `Clone`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How long one call of a [`KubeClient`] built from a [`Config`] may take to return its response
/// head, its retries and their backoff included. kube's retry budget runs from about 3 to 8
/// minutes depending on jitter, past nextest's 6-minute kill, so without this bound a server that
/// keeps answering 503 ends the test with no error. Four minutes still covers a 90-second outage
/// that recovers on a late retry (about 3.5 minutes at worst), and leaves the test time to clean
/// up before the kill. Like [`REQUEST_TIMEOUT`], it does not cut streams after their head.
const CALL_TIMEOUT: Duration = Duration::from_secs(240);

/// A kube [`Client`] bundled with the [`Config`] it was created from.
///
/// Carrying the config lets cleanup code (running in a fresh runtime inside [`Drop`]) create a new
/// client pointed at the same cluster without calling [`Config::infer`] again — which would break
/// in multi-cluster setups where the active kubeconfig context may differ at deletion time.
///
/// Derefs to [`Client`] so it can be used where `&Client` is expected without an explicit field
/// access. For owned [`Client`] values (e.g. `Api::all(...)`) use `.get_client()`.
#[derive(Clone)]
pub struct KubeClient {
    client: Client,
    config: Config,
}

impl KubeClient {
    /// Bundles `client` with the `config` it was built from.
    ///
    /// `config` is what [`ResourceGuard`](crate::utils::resource_guard::ResourceGuard) deleters
    /// rebuild their own client from, through [`TryFrom<Config>`], so they get the request
    /// timeout but no other layer added to `client`.
    pub fn new(client: Client, config: Config) -> Self {
        Self { client, config }
    }

    pub fn get_client(&self) -> Client {
        self.client.clone()
    }

    pub fn get_config(&self) -> Config {
        self.config.clone()
    }
}

/// Capacity of the buffer that makes the timed service cloneable for the retry, the one kube's
/// own [`Client::new`] gives its buffer.
const RETRY_BUFFER_CAPACITY: usize = 1024;

/// Builds the client with every attempt of a request bounded by [`REQUEST_TIMEOUT`], kube's retry,
/// when `config` enables it, outside that bound, and the whole call bounded by [`CALL_TIMEOUT`].
/// The call bound is applied with or without the retry, so every client built here has the same
/// stack; without the retry the attempt bound always ends a call first.
///
/// The stored config keeps [`Config::default_retry`] as given, so clients rebuilt from it come out
/// the same. Must run inside a Tokio runtime, which the buffer spawns its worker on.
impl TryFrom<Config> for KubeClient {
    type Error = kube::Error;

    fn try_from(config: Config) -> Result<Self, Self::Error> {
        let mut unretried = config.clone();
        unretried.default_retry = false;
        let client = ClientBuilder::try_from(unretried)?
            .with_layer(&TimeoutLayer::new(REQUEST_TIMEOUT))
            .with_layer(&BufferLayer::new(RETRY_BUFFER_CAPACITY))
            .with_layer(&tower::util::option_layer(
                config
                    .default_retry
                    .then(|| RetryLayer::new(RetryPolicy::server_retry())),
            ))
            .with_layer(&TimeoutLayer::new(CALL_TIMEOUT))
            .build();
        Ok(Self::new(client, config))
    }
}

impl std::ops::Deref for KubeClient {
    type Target = Client;

    fn deref(&self) -> &Client {
        &self.client
    }
}

/// Fixture that returns a [`KubeClient`] — a [`Client`] bundled with the [`Config`] used to
/// create it. Internal tests import this as `kube_client` via the module path:
///
/// ```rust,ignore
/// use crate::utils::kube_client::kube_client;
/// ```
///
/// External consumers that only need a plain [`Client`] can still import the top-level
/// `kube_client` from `crate::utils` (or `mirrord_tests::utils`), which wraps this fixture and
/// returns just the [`Client`].
#[fixture]
pub async fn kube_client() -> KubeClient {
    CRYPTO_PROVIDER_INSTALLED.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });

    // Bazel gives each test a `HOME` of its own, so `Config::infer` can't find `~/.kube/config`,
    // and the tests only find the cluster through the `KUBECONFIG` that their Bazel target sets.
    let mut config = Config::infer().await.unwrap_or_else(|error| {
        panic!(
            "can't find the cluster to test against: {error}. Run the tests with \
             `bazel test --//tests:cluster_runtime=kind //tests:e2e`, which prepares \
             a cluster for them."
        )
    });
    config.accept_invalid_certs = true;
    KubeClient::try_from(config).unwrap()
}
