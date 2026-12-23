use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    ops::Not,
};

use mirrord_config::{
    LayerConfig,
    feature::{
        network::incoming::ConcurrentSteal,
        split_queues::{QueueKind, QueueMode, SplitQueuesConfig},
    },
    retry::StartupRetryConfig,
    target::{Target, label::LabelTarget},
};
use serde::Serialize;

use crate::{
    crd::{
        db_branching::core::ConnectionSource,
        queue_filter::{MessageFilter, QueueType},
        session::{SessionCiInfo, UpSessionInfo},
    },
    share::LocalShareRequest,
};

/// Query params for the operator connect request.
///
/// You can use the [`fmt::Display`] to get a properly encoded query string.
#[derive(Serialize)]
pub struct ConnectParams<'a> {
    /// Should always be true.
    pub connect: bool,
    /// What a session started with `share` asks the operator to share.
    #[serde(with = "force_json_ser", skip_serializing_if = "Option::is_none")]
    pub local_share: Option<LocalShareRequest>,
    /// Desired behavior on steal subscription conflict.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_concurrent_steal: Option<ConcurrentSteal>,
    /// Selected mirrord profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<&'a str>,

    /// Structured selector data for the virtual `label` target path.
    #[serde(with = "force_json_ser", skip_serializing_if = "Option::is_none")]
    pub label_target: Option<&'a LabelTarget>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub kafka_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub kafka_jq_filters: HashMap<&'a str, &'a str>,

    /// Per-queue protobuf payload decoding for Kafka, keyed by queue id. Carries the descriptor
    /// the CLI compiled from the user's schema, so the operator can decode payloads without
    /// access to the `.proto` files.
    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub kafka_protobuf_decoding: HashMap<&'a str, KafkaProtobufDecoding<'a>>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub sqs_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub rmq_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub rmq_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub gcp_pubsub_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub sqs_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub gcp_pubsub_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub azure_service_bus_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub azure_service_bus_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub redis_pubsub_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub temporal_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub redis_pubsub_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub temporal_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub bullmq_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub bullmq_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(with = "force_json_ser", skip_serializing_if = "HashMap::is_empty")]
    pub nats_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub nats_jq_filters: HashMap<&'a str, &'a str>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub nats_pubsub_splits: HashMap<&'a str, &'a BTreeMap<String, String>>,

    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub nats_pubsub_jq_filters: HashMap<&'a str, &'a str>,

    /// Queues requested with the composable `filter` shape, for every broker, plus queues
    /// requested with no filter at all, which take the filter of their `MirrordSplitConfig`
    /// entry.
    ///
    /// Wire invariant: an operator that predates this param reads only the per-broker
    /// `<broker>_splits` / `<broker>_jq_filters` params, which can carry nothing but the
    /// `message_filter` map. So a legacy entry goes there and nowhere else, a composed entry goes
    /// here and nowhere else, and a composed entry's jq program travels with it, never in the
    /// legacy jq params where an old operator would run it without the attribute filter. The
    /// CLI refuses to send this param to an operator that does not advertise
    /// [`NewOperatorFeature::QueueSplittingWithComposedFilters`], and refuses to send an entry
    /// without a `filter` to one that does not advertise
    /// [`NewOperatorFeature::SplitConfigQueueFilters`].
    ///
    /// [`NewOperatorFeature::QueueSplittingWithComposedFilters`]: crate::crd::NewOperatorFeature::QueueSplittingWithComposedFilters
    /// [`NewOperatorFeature::SplitConfigQueueFilters`]: crate::crd::NewOperatorFeature::SplitConfigQueueFilters
    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub queue_filters: Vec<ComposedQueueFilter<'a>>,

    /// Per-queue split mode, keyed by queue id. Broker-agnostic: only queues whose mode is not the
    /// default `steal` appear here, so an omitted queue means steal.
    #[serde(
        default,
        with = "force_json_ser",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub queue_modes: HashMap<&'a str, QueueMode>,

    /// Run the session's Kafka queues against the key's branch broker.
    #[serde(skip_serializing_if = "Not::not")]
    pub kafka_branch: bool,

    /// Multi-cluster: the key's branch broker runs on another cluster. Without
    /// [`Self::kafka_branch`], that cluster runs the session's Kafka queues too, so this one
    /// splits none of them, and its `split_queues` policy does not ask for a Kafka split;
    /// operators that predate it ignore it. With [`Self::kafka_branch`], the session's Kafka
    /// queues run on the branch from this cluster, which reaches the broker through the primary;
    /// the primary sends both only to an operator that advertises
    /// [`MultiClusterKafkaBranchRelay`].
    ///
    /// [`MultiClusterKafkaBranchRelay`]: crate::crd::NewOperatorFeature::MultiClusterKafkaBranchRelay
    #[serde(skip_serializing_if = "Not::not")]
    pub kafka_branch_elsewhere: bool,

    /// User's current git branch name - may be an empty string if user is in detached head mode or
    /// another error occurred: this case handled by the operator
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,

    /// Per-dialect branch names (kept for backwards compatibility with older operators).
    #[serde(with = "force_json_ser", skip_serializing_if = "Vec::is_empty")]
    pub mysql_branch_names: Vec<String>,
    #[serde(with = "force_json_ser", skip_serializing_if = "Vec::is_empty")]
    pub pg_branch_names: Vec<String>,
    #[serde(with = "force_json_ser", skip_serializing_if = "Vec::is_empty")]
    pub mongodb_branch_names: Vec<String>,

    /// Unified branch database names. Used by internal operator-to-operator communication
    /// (multi-cluster envoy). New operators accept both this and the per-dialect fields above.
    #[serde(with = "force_json_ser", skip_serializing_if = "Vec::is_empty")]
    pub branch_db_names: Vec<String>,

    /// This session's own connection mapping for the branches in `branch_db_names` that it
    /// reuses rather than created, keyed by branch resource name. See
    /// [`BranchDbNames::connection_sources`].
    #[serde(with = "force_json_ser", skip_serializing_if = "BTreeMap::is_empty")]
    pub branch_connection_sources: BTreeMap<String, ConnectionSource>,

    #[serde(with = "force_json_ser", skip_serializing_if = "Option::is_none")]
    pub session_ci_info: Option<SessionCiInfo>,

    /// Information about a session started by `mirrord up`.
    #[serde(with = "force_json_ser", skip_serializing_if = "Option::is_none")]
    pub up_session_info: Option<UpSessionInfo>,

    /// Multi-cluster: whether this is the default cluster for stateful operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default_cluster: Option<bool>,

    /// Multi-cluster: SQS output queue names.
    /// Maps original queue names to their output queue names.
    /// All clusters use the same temp queue names for consistency.
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        with = "output_queues_serde"
    )]
    pub sqs_output_queues: HashMap<String, String>,

    /// Multi-cluster: RMQ output queue names.
    /// Maps original queue names to their output queue names.
    /// All clusters use the same temp queue names for consistency.
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        with = "output_queues_serde"
    )]
    pub rmq_output_queues: HashMap<String, String>,

    /// When set to `false`, forces a single-cluster session on a multi-cluster Primary. With
    /// [`Self::label_target`], `true` asks a Primary to run the session on its workload clusters,
    /// and unset means a single-cluster session. For any other target `true` and unset are the
    /// same on a Primary whose license includes multi-cluster.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi_cluster: Option<bool>,
    /// Multi-cluster: prefilled temporary resource names from the default cluster.
    /// The envoy reads these from the default cluster's Ready status and passes
    /// them to remote clusters so they reuse the same broker resources.
    #[serde(with = "force_json_ser", skip_serializing_if = "Vec::is_empty")]
    pub output_tmp_resources: Vec<OutputTmpResource>,

    /// Key for this session
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_filter: Option<&'a str>,

    /// The client's [`LayerConfig::startup_retry`]. An operator that makes connects of its own
    /// for the session, as a multi-cluster primary connecting to each member, retries a member
    /// that cannot start the session yet as the client would retry it directly.
    ///
    /// Sent only to an operator that advertises
    /// [`NewOperatorFeature::ConnectParamsInHeader`](crate::crd::NewOperatorFeature::ConnectParamsInHeader),
    /// which every operator that reads it does: the connect then carries its params in a header.
    /// In an older operator's query string its percent-encoded JSON would fail the connect behind
    /// proxies that refuse such a query, as GKE Connect Gateway does.
    #[serde(with = "force_json_ser", skip_serializing_if = "Option::is_none")]
    pub startup_retry: Option<&'a StartupRetryConfig>,
}
/// Protobuf payload decoding for one Kafka queue, as sent in the connect params. Field names are
/// the wire contract with the operator's connect param parsing.
#[derive(Clone, Debug, Serialize)]
pub struct KafkaProtobufDecoding<'a> {
    /// Base64-encoded gzipped serialized `FileDescriptorSet`, compiled and compressed by the
    /// CLI during config resolution (the operator also accepts the uncompressed form).
    pub descriptor_base64: &'a str,
    /// Fully-qualified name of the payload's message type.
    pub message_type: &'a str,
}

/// One queue requested with the composable `filter` shape, or with no filter at all, as sent in
/// [`ConnectParams::queue_filters`].
#[derive(Serialize, Debug)]
pub struct ComposedQueueFilter<'a> {
    pub queue_id: &'a str,
    pub queue_type: QueueType,
    /// Absent together with `jq_filter` when the entry leaves the filter to the
    /// `MirrordSplitConfig` queue entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<MessageFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jq_filter: Option<&'a str>,
}

/// The legacy `message_filter` maps of one broker, keyed by queue id, an empty map included.
/// Entries using the composable shape and entries with no filter at all are left out: they
/// travel in [`ConnectParams::queue_filters`].
fn legacy_filters(
    split_queues: &SplitQueuesConfig,
    kind: QueueKind,
) -> HashMap<&str, &BTreeMap<String, String>> {
    split_queues
        .of_kind(kind)
        .filter_map(|split| Some((split.queue_id.as_str(), split.message_filter.as_ref()?)))
        .collect()
}

/// The jq filters of one broker's legacy entries, keyed by queue id. Composed entries carry
/// their jq filter inside [`ConnectParams::queue_filters`], so an older operator never sees
/// half of such an entry.
fn legacy_jq_filters(split_queues: &SplitQueuesConfig, kind: QueueKind) -> HashMap<&str, &str> {
    split_queues
        .of_kind(kind)
        .filter(|split| !split.has_composed_filter())
        .filter_map(|split| Some((split.queue_id.as_str(), split.jq_filter.as_deref()?)))
        .collect()
}

/// The entries of [`ConnectParams::queue_filters`]: every composed entry, and every entry with no
/// filter at all. Legacy entries (a `message_filter` map and/or a jq program) travel in the
/// per-broker params instead.
fn queue_filters(split_queues: &SplitQueuesConfig) -> Vec<ComposedQueueFilter<'_>> {
    split_queues
        .splits()
        .iter()
        .filter(|split| split.has_composed_filter() || !split.has_filter())
        .map(|split| ComposedQueueFilter {
            queue_id: split.queue_id.as_str(),
            queue_type: split.queue_type.into(),
            filter: split.filter.as_ref().map(MessageFilter::from),
            jq_filter: split.jq_filter.as_deref(),
        })
        .collect()
}

/// Same as TmpResourceEntry for serialization
/// in connect params. The envoy converts from the CRD type into this when
/// building the connect URL for remote clusters.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputTmpResource {
    pub queue_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub topic: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subscription: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channel: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_queue: BTreeMap<String, String>,
}

/// Per-dialect branch database names, used to keep the connect params
/// backwards-compatible with older operators that expect three separate fields.
#[derive(Debug, Default, Clone)]
pub struct BranchDbNames {
    pub pg: Vec<String>,
    pub mysql: Vec<String>,
    pub mariadb: Vec<String>,
    pub dynamodb: Vec<String>,
    pub mongodb: Vec<String>,
    pub mssql: Vec<String>,
    pub redis: Vec<String>,
    pub spanner: Vec<String>,
    pub clickhouse: Vec<String>,
    pub cockroachdb: Vec<String>,
    pub generic: Vec<String>,
    pub s3: Vec<String>,
    pub turbopuffer: Vec<String>,
    /// This session's connection mapping for the branches above that already existed when the
    /// session started, keyed by branch resource name.
    ///
    /// A reused branch's `spec.connectionSource` names the env vars of the workload that created
    /// it. When this session's config maps the same branch `id` to other vars (`AUDIT_DB_HOST`
    /// where the creator has `DB_HOST`), the operator has to rewrite THIS session's vars, so the
    /// mapping travels with the session. Branches this session created are left out: their spec
    /// already is this mapping.
    pub connection_sources: BTreeMap<String, ConnectionSource>,
}

impl BranchDbNames {
    /// The dialects that travel in the unified `branch_db_names` param, in one place so a new
    /// dialect cannot reach one call site and miss another.
    pub fn unified(&mut self) -> Vec<String> {
        let Self {
            pg: _,
            mysql: _,
            mongodb: _,
            connection_sources: _,
            mssql,
            mariadb,
            redis,
            dynamodb,
            spanner,
            clickhouse,
            cockroachdb,
            generic,
            s3,
            turbopuffer,
        } = self;

        [
            mssql,
            mariadb,
            redis,
            dynamodb,
            spanner,
            clickhouse,
            cockroachdb,
            generic,
            s3,
            turbopuffer,
        ]
        .into_iter()
        .flat_map(std::mem::take)
        .collect()
    }

    pub fn is_empty(&self) -> bool {
        let Self {
            pg,
            mysql,
            mariadb,
            dynamodb,
            mongodb,
            mssql,
            redis,
            spanner,
            clickhouse,
            cockroachdb,
            generic,
            s3,
            turbopuffer,
            connection_sources: _,
        } = self;

        [
            pg,
            mysql,
            mariadb,
            dynamodb,
            mongodb,
            mssql,
            redis,
            spanner,
            clickhouse,
            cockroachdb,
            generic,
            s3,
            turbopuffer,
        ]
        .iter()
        .all(|names| names.is_empty())
    }
}

impl<'a> ConnectParams<'a> {
    /// The params of a connect with the client's `config`. They carry no
    /// [`Self::startup_retry`], which the caller sets when the operator reads it.
    pub fn new(
        config: &'a LayerConfig,
        branch_name: Option<String>,
        mut branch_db_names: BranchDbNames,
        session_ci_info: Option<SessionCiInfo>,
        up_session_info: Option<UpSessionInfo>,
        key: &'a str,
    ) -> Self {
        let split_queues = &config.feature.split_queues;
        let unified_branch_db_names = branch_db_names.unified();

        Self {
            connect: true,
            local_share: LocalShareRequest::from_config(config),
            on_concurrent_steal: config.feature.network.incoming.on_concurrent_steal.into(),
            profile: config.profile.as_deref(),
            label_target: config.target.path.as_ref().and_then(|target| match target {
                Target::Label(target) => Some(target),
                _ => None,
            }),
            kafka_splits: legacy_filters(split_queues, QueueKind::Kafka),
            kafka_jq_filters: legacy_jq_filters(split_queues, QueueKind::Kafka),
            // The descriptor is embedded during config resolution; an entry without one cannot
            // reach this point through a resolved config, so it is simply skipped.
            kafka_protobuf_decoding: split_queues
                .of_kind(QueueKind::Kafka)
                .filter_map(|split| {
                    let protobuf = split.payload_protobuf.as_ref()?;
                    Some((
                        split.queue_id.as_str(),
                        KafkaProtobufDecoding {
                            descriptor_base64: protobuf.descriptor_base64.as_deref()?,
                            message_type: protobuf.message_type.as_str(),
                        },
                    ))
                })
                .collect(),
            rmq_splits: legacy_filters(split_queues, QueueKind::Rmq),
            rmq_jq_filters: legacy_jq_filters(split_queues, QueueKind::Rmq),
            gcp_pubsub_splits: legacy_filters(split_queues, QueueKind::GcpPubSub),
            sqs_splits: legacy_filters(split_queues, QueueKind::Sqs),
            sqs_jq_filters: legacy_jq_filters(split_queues, QueueKind::Sqs),
            gcp_pubsub_jq_filters: legacy_jq_filters(split_queues, QueueKind::GcpPubSub),
            azure_service_bus_splits: legacy_filters(split_queues, QueueKind::AzureServiceBus),
            azure_service_bus_jq_filters: legacy_jq_filters(
                split_queues,
                QueueKind::AzureServiceBus,
            ),
            redis_pubsub_splits: legacy_filters(split_queues, QueueKind::RedisPubSub),
            redis_pubsub_jq_filters: legacy_jq_filters(split_queues, QueueKind::RedisPubSub),
            temporal_splits: legacy_filters(split_queues, QueueKind::Temporal),
            temporal_jq_filters: legacy_jq_filters(split_queues, QueueKind::Temporal),
            bullmq_splits: legacy_filters(split_queues, QueueKind::BullMq),
            bullmq_jq_filters: legacy_jq_filters(split_queues, QueueKind::BullMq),
            nats_splits: legacy_filters(split_queues, QueueKind::Nats),
            nats_jq_filters: legacy_jq_filters(split_queues, QueueKind::Nats),
            nats_pubsub_splits: legacy_filters(split_queues, QueueKind::NatsPubSub),
            nats_pubsub_jq_filters: legacy_jq_filters(split_queues, QueueKind::NatsPubSub),
            queue_filters: queue_filters(split_queues),
            queue_modes: config.feature.split_queues.queue_modes().collect(),
            kafka_branch: config.feature.kafka_branch,
            kafka_branch_elsewhere: false,
            branch_name,
            pg_branch_names: branch_db_names.pg,
            mysql_branch_names: branch_db_names.mysql,
            mongodb_branch_names: branch_db_names.mongodb,
            branch_db_names: unified_branch_db_names,
            branch_connection_sources: branch_db_names.connection_sources,
            session_ci_info,
            up_session_info,
            is_default_cluster: None,
            sqs_output_queues: HashMap::new(),
            rmq_output_queues: HashMap::new(),
            multi_cluster: config.multi_cluster,
            output_tmp_resources: Vec::new(),
            key: Some(key),
            header_filter: config
                .feature
                .network
                .incoming
                .http_filter
                .header_filter
                .as_deref(),
            startup_retry: None,
        }
    }
}

/// This custom serialization, and the other modules for custom serialization,
/// are needed to override serde_urlencoded’s default query-string encoding so we can send complex
/// values as a single JSON-encoded string (and omit them when empty). Without them, the URL would
/// be encoded as repeated keys or nested key syntax that the operator API doesn’t expect.
///
/// ### Concrete example
///
/// Without the custom serializer, a `Vec<String>` would typically serialize into repeated params
/// like: `pg_branch_names=branch-1&pg_branch_names=branch-2`
///
/// But the operator expects a single JSON value, so the custom module emits:
/// `pg_branch_names = ["branch-1", "branch-2"]`
///
/// Which then gets URL-encoded by serde_urlencoded.
mod force_json_ser {

    use serde::{Serialize, Serializer};

    pub fn serialize<T, S>(queue_splits: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        let as_json =
            serde_json::to_string(queue_splits).expect("serialization to memory should not fail");
        serializer.serialize_str(as_json.as_str())
    }
}

mod output_queues_serde {
    use std::collections::HashMap;

    use serde::Serializer;

    pub fn serialize<S>(
        output_queues: &HashMap<String, String>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if output_queues.is_empty() {
            serializer.serialize_str("")
        } else {
            let as_json = serde_json::to_string(output_queues)
                .expect("serialization to memory should not fail");
            serializer.serialize_str(&as_json)
        }
    }
}

impl fmt::Display for ConnectParams<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let as_string =
            serde_urlencoded::to_string(self).expect("serialization to memory should not fail");

        f.write_str(&as_string)
    }
}

#[cfg(test)]
mod tests {
    use mirrord_config::{
        LayerFileConfig,
        config::{ConfigContext, MirrordConfig},
        feature::split_queues::{
            InnerMessageFilter, MessageFilterConfig, QueueKind, QueueSplit, SplitQueuesConfig,
        },
    };

    use super::*;

    /// Composed entries travel only in `queue_filters`; legacy ones only in the per-broker params.
    /// An older operator ignores the param it does not know, so a composed entry must never leak
    /// half of itself (its jq program) into the legacy params.
    #[test]
    fn composed_entries_ride_only_in_queue_filters() {
        let split_queues = SplitQueuesConfig::from_splits([
            QueueSplit {
                message_filter: Some([("client".to_owned(), "^a$".to_owned())].into()),
                jq_filter: Some(".x".to_owned()),
                ..QueueSplit::new("legacy", QueueKind::Sqs)
            },
            QueueSplit {
                filter: Some(MessageFilterConfig::AnyOf {
                    any_of: vec![InnerMessageFilter::Metadata {
                        metadata: "^client: b$".to_owned(),
                    }],
                }),
                jq_filter: Some(".y".to_owned()),
                ..QueueSplit::new("composed", QueueKind::Sqs)
            },
        ]);

        assert_eq!(
            legacy_filters(&split_queues, QueueKind::Sqs)
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            ["legacy"]
        );
        assert_eq!(
            legacy_jq_filters(&split_queues, QueueKind::Sqs),
            [("legacy", ".x")].into()
        );

        assert_eq!(
            serde_json::to_value(queue_filters(&split_queues)).unwrap(),
            serde_json::json!([{
                "queue_id": "composed",
                "queue_type": "SQS",
                "filter": { "type": "anyOf", "filters": [
                    { "type": "metadata", "pattern": "^client: b$" }
                ] },
                "jq_filter": ".y",
            }])
        );
    }

    /// An entry with no filter of its own still has to reach the operator, which gives it the
    /// `MirrordSplitConfig` filter: dropping it would make the queue look unrequested, and an
    /// unrequested queue delivers nothing. It rides in `queue_filters` with no `filter` and no
    /// `jq_filter`, and never in the legacy params, which have nothing to say about it. An
    /// empty `message_filter` map is a filter of the entry's own ("deliver nothing"), so it
    /// stays in the legacy params exactly as every operator has always read it.
    #[test]
    fn filterless_entries_ride_in_queue_filters_without_a_filter() {
        let empty_map = BTreeMap::new();
        let split_queues = SplitQueuesConfig::from_splits([
            QueueSplit::new("from-split-config", QueueKind::Sqs),
            QueueSplit {
                message_filter: Some(empty_map.clone()),
                ..QueueSplit::new("empty-map", QueueKind::Sqs)
            },
            QueueSplit {
                jq_filter: Some(".x".to_owned()),
                ..QueueSplit::new("jq-only", QueueKind::Sqs)
            },
        ]);

        assert_eq!(
            legacy_filters(&split_queues, QueueKind::Sqs),
            [("empty-map", &empty_map)].into()
        );
        assert_eq!(
            legacy_jq_filters(&split_queues, QueueKind::Sqs),
            [("jq-only", ".x")].into()
        );
        assert_eq!(
            serde_json::to_value(queue_filters(&split_queues)).unwrap(),
            serde_json::json!([{
                "queue_id": "from-split-config",
                "queue_type": "SQS",
            }])
        );
    }

    /// The connect carries the client's `startup_retry` as one JSON param, under the field names
    /// an operator reads it by, so a multi-cluster primary retries its connects to the members
    /// as the client would.
    #[test]
    fn connect_carries_the_startup_retry() {
        let mut config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("default config generates");
        config.startup_retry = StartupRetryConfig {
            min_ms: 100,
            max_ms: 800,
            max_retries: 4,
        };

        let mut params =
            ConnectParams::new(&config, None, BranchDbNames::default(), None, None, "key");
        params.startup_retry = Some(&config.startup_retry);
        let params = params.to_string();

        let params: HashMap<String, String> =
            serde_urlencoded::from_str(&params).expect("the params are a query string");
        let startup_retry: serde_json::Value = serde_json::from_str(
            params
                .get("startup_retry")
                .expect("the connect sends startup_retry"),
        )
        .expect("startup_retry is JSON");
        assert_eq!(
            startup_retry,
            serde_json::json!({"min_ms": 100, "max_ms": 800, "max_retries": 4})
        );
    }
}
