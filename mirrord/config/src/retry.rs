use mirrord_analytics::CollectAnalytics;
use mirrord_config_derive::MirrordConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::source::MirrordConfigSource;

/// Controls how many times, and how often mirrord retries its initial Kubernetes API requests (e.g.
/// for resolving the target or connecting to the mirrord Operator).
///
/// If you're having cluster connectivity issues when **starting** mirrord, consider increasing
/// [`max_retries`](#startup_retry-max_retries) and changing both
/// [`min_ms`](#startup_retry-min_ms) and [`max_ms`](#startup_retry-max_ms) to have mirrord retry
/// some of its initial Kubernetes API requests.
///
/// With a multi-cluster mirrord Operator, the primary cluster's operator retries the connects it
/// makes for your session to each cluster's operator, its own included, the same way, within
/// limits of its own.
///
/// ```json
/// {
///   "startup_retry": {
///     "min_ms": 500,
///     "max_ms": 5000,
///     "max_retries": 2,
///   }
/// }
/// ```
// Not a doc comment, which would reach the configuration reference: this type's serde shape is
// a wire contract with the mirrord Operator. Its fields are sent to the operator, by these
// names, as the `startup_retry` connect param, which the operator reads into this same type, so
// a field added here must keep older CLIs' JSON readable, as with `#[serde(default)]` on it.
#[derive(MirrordConfig, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[config(map_to = "StartupRetryFileConfig", derive = "JsonSchema, Serialize")]
#[cfg_attr(test, config(derive = "PartialEq, Eq"))]
pub struct StartupRetryConfig {
    /// ### startup_retry.min_ms {#startup_retry-min_ms}
    ///
    /// Sets the min interval (in milliseconds) of retries for Kubernetes API requests made by
    /// mirrord during startup (e.g. for resolving the target or connecting to the mirrord
    /// Operator).
    ///
    /// Defaults to `500` milliseconds.
    #[config(default = 500)]
    pub min_ms: u64,

    /// ### startup_retry.max_ms {#startup_retry-max_ms}
    ///
    /// Sets the max interval (in milliseconds) of retries for Kubernetes API requests made by
    /// mirrord during startup (e.g. for resolving the target or connecting to the mirrord
    /// Operator).
    ///
    /// Defaults to `5000` milliseconds.
    #[config(default = 5000)]
    pub max_ms: u64,

    /// ### startup_retry.max_retries {#startup_retry-max_retries}
    ///
    /// Sets the max amount of retries for Kubernetes API requests made by mirrord during startup
    /// (e.g. for resolving the target or connecting to the mirrord Operator).
    ///
    /// If you want to **disable** request retries, set this value to `0`.
    ///
    /// Defaults to `2`.
    #[config(default = 2)]
    pub max_retries: u32,
}

impl CollectAnalytics for &StartupRetryConfig {
    fn collect_analytics(&self, analytics: &mut mirrord_analytics::Analytics) {
        analytics.add("min_ms", self.min_ms);
        analytics.add("max_ms", self.max_ms);
        analytics.add("max_attempts", self.max_retries);
    }
}
