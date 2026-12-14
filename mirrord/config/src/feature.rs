use mirrord_analytics::CollectAnalytics;
use mirrord_config_derive::MirrordConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use self::{
    copy_target::CopyTargetConfig, env::EnvConfig, fs::FsConfig, network::NetworkConfig,
    preview::PreviewConfig,
};
use crate::{
    config::source::MirrordConfigSource,
    feature::{
        database_branches::DatabaseBranchesConfig, magic::MagicConfig,
        split_queues::SplitQueuesConfig,
    },
};

pub mod copy_target;
pub mod database_branches;
pub mod env;
pub mod fs;
pub mod magic;
pub mod network;
pub mod preview;
pub mod split_queues;

/// Controls mirrord features.
///
/// See the
/// [technical reference, Technical Reference](https://metalbear.com/mirrord/docs/reference/architecture)
/// to learn more about what each feature does.
///
/// The [`env`](#feature-env), [`fs`](#feature-fs) and [`network`](#feature-network) options
/// have support for a shortened version, that you can see [here](#root-shortened).
///
/// ```json
/// {
///   "feature": {
///     "env": {
///       "include": "DATABASE_USER;PUBLIC_ENV",
///       "override": {
///         "DATABASE_CONNECTION": "db://localhost:7777/my-db",
///         "LOCAL_BEAR": "panda"
///       }
///     },
///     "fs": {
///       "mode": "write",
///       "read_write": ".+\\.json" ,
///       "read_only": [ ".+\\.yaml", ".+important-file\\.txt" ],
///       "local": [ ".+\\.js", ".+\\.mjs" ],
///       "prefetch": [ "/etc/ssl" ]
///     },
///     "network": {
///       "incoming": {
///         "mode": "steal",
///         "http_filter": {
///           "header_filter": "^baggage: .*mirrord-session={{ key }}.*$"
///         },
///         "port_mapping": [[ 7777, 8888 ]],
///         "ignore_localhost": false,
///         "ignore_ports": [9999, 10000]
///       },
///       "outgoing": {
///         "tcp": true,
///         "udp": true,
///         "filter": {
///           "local": ["tcp://1.1.1.0/24:1337", "1.1.5.0/24", "google.com", ":53"]
///         },
///         "ignore_localhost": false,
///         "unix_streams": "bear.+"
///       },
///       "dns": false
///     },
///     "copy_target": false,
///     "hostname": true
///   }
/// }
/// ```
#[derive(MirrordConfig, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[config(map_to = "FeatureFileConfig", derive = "JsonSchema, Serialize")]
#[cfg_attr(test, config(derive = "PartialEq, Eq"))]
pub struct FeatureConfig {
    /// ### feature.env {#feature-env}
    #[config(nested, toggleable, plan = Oss)]
    pub env: EnvConfig,

    // TODO(alex) [high] 2023-05-18: This links to `FsConfig`, not `FsUserConfig` as I thought
    // before.
    /// ### feature.fs {#feature-fs}
    #[config(nested, toggleable, plan = Oss)]
    pub fs: FsConfig,

    /// ### feature.network {#feature-network}
    #[config(nested, toggleable, plan = Oss)]
    pub network: NetworkConfig,

    /// ### feature.copy_target {#feature-copy_target}
    ///
    /// Creates a new copy of the target. mirrord will use this copy instead of the original target
    /// (e.g. intercept network traffic). This feature requires a [mirrord operator](https://metalbear.com/mirrord/docs/getting-started/what-is-mirrord#mirrord-for-teams).
    ///
    /// This feature is not compatible with rollout targets and running without a target
    /// (`targetless` mode).
    #[config(nested, plan = Team)]
    pub copy_target: CopyTargetConfig,

    /// ### feature.hostname {#feature-hostname}
    ///
    /// Should mirrord return the hostname of the target pod when calling `gethostname`
    #[config(default = true, plan = Oss)]
    pub hostname: bool,

    /// ### feature.split_queues {#feature-split_queues}
    ///
    /// Define filters to split queues by, and make your local application consume only messages
    /// that match those filters.
    /// An entry without a filter of its own receives the messages carrying the session's `key`,
    /// found with the `keyJqFilter` of its `MirrordSplitConfig` queue entry. When there is no
    /// `keyJqFilter`, as with the legacy `MirrordWorkloadQueueRegistry` and
    /// `MirrordKafkaTopicsConsumer`, your local application receives nothing from that queue, and
    /// with mirrord operator 3.246.0 or later, mirrord warns about it at session start.
    #[config(nested, default, unstable, plan = Team)]
    pub split_queues: SplitQueuesConfig,

    /// ### feature.kafka_branch {#feature-kafka_branch}
    ///
    /// Point the target's Kafka clients at an isolated broker shared by every session with the
    /// same key, instead of splitting topics on the cluster's Kafka.
    ///
    /// Covers every Kafka queue in the target's `MirrordSplitConfig`, which must name where the
    /// app reads its bootstrap servers from. Messages produced in the session never leave the
    /// branch, and idle preview environments wake when a message waits on a topic they consume.
    /// Kafka entries in [`feature.split_queues`](#feature-split_queues) are not allowed alongside
    /// it.
    #[config(default = false, unstable, plan = Team)]
    pub kafka_branch: bool,

    /// ### feature.db_branches {#feature-db_branches}
    ///
    /// Configuration for the database branching feature.
    #[config(nested, default, unstable, plan = Team)]
    pub db_branches: DatabaseBranchesConfig,

    /// ### feature.magic {#feature-magic}
    ///
    /// Sensible defaults that improve the experience for most users. Each flag can be disabled
    /// individually if it conflicts with your setup.
    #[config(nested, plan = Oss)]
    pub magic: MagicConfig,

    /// ### feature.preview {#feature-preview}
    ///
    /// Configuration for preview environments.
    #[config(nested, default, plan = Enterprise)]
    pub preview: PreviewConfig,
}

impl CollectAnalytics for &FeatureConfig {
    fn collect_analytics(&self, analytics: &mut mirrord_analytics::Analytics) {
        analytics.add("env", &self.env);
        analytics.add("fs", &self.fs);
        analytics.add("network", &self.network);
        analytics.add("copy_target", &self.copy_target);
        analytics.add("hostname", self.hostname);
        analytics.add("split_queues", &self.split_queues);
        analytics.add("kafka_branch", self.kafka_branch);
        analytics.add("db_branches", &self.db_branches);
        analytics.add("magic", &self.magic);
        analytics.add("preview", &self.preview);
    }
}
