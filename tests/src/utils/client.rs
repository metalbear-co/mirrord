use std::{sync::Once, time::Duration};

use kube::{client::ClientBuilder, Client, Config};
use rstest::fixture;
use tower::timeout::TimeoutLayer;

static CRYPTO_PROVIDER_INSTALLED: Once = Once::new();

/// How long one API request of a [`KubeClient`] built from a [`Config`] may take to return its
/// response head. The API server ends an ordinary request after a minute of its own, so one still
/// unanswered then means the connection or the server is gone. Past the bound the request fails
/// with an error: a plain call returns it to the test, which fails instead of being held until
/// the runner kills it, while a [`Watcher`](crate::utils::watch::Watcher) wait logs it and
/// retries with backoff, so such a wait is bounded only by a timeout of its own or by the runner.
///
/// The bound covers the response head only, so streams that stay open for the rest of the test
/// (watches, logs with `follow`, exec and port-forward upgrades) are not cut by it. That is also
/// why it is not [`Config::read_timeout`], which would cut them.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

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

/// Builds the client with every request bounded by [`REQUEST_TIMEOUT`].
impl TryFrom<Config> for KubeClient {
    type Error = kube::Error;

    fn try_from(config: Config) -> Result<Self, Self::Error> {
        let client = ClientBuilder::try_from(config.clone())?
            .with_layer(&TimeoutLayer::new(REQUEST_TIMEOUT))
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

    let mut config = Config::infer().await.unwrap();
    config.accept_invalid_certs = true;
    KubeClient::try_from(config).unwrap()
}
