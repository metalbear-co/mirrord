//! Splitting the queues of a serverless service between its replicas and developers.
//!
//! Outside Kubernetes nothing can patch a workload, so three parties cooperate, and the
//! sessions-manager only carries their messages:
//!
//! - The agent beside each replica says which queues the service reads ([`AppReplica`]), and gives
//!   the application the address it should read instead ([`AppAddresses`]) before its code starts.
//!   Where the admin allows it, it also starts a running application again for other addresses.
//! - A developer's session asks for the messages that match its filters ([`SplitClientMessage`]),
//!   and hears how far the split is ([`SplitStatus`]).
//! - The resource manager, one per environment, creates the temporary queues, forwards messages,
//!   and restarts the service. It reads the whole state of its environment
//!   ([`EnvironmentSnapshot`]) and answers with everything it decided ([`EnvironmentAnswers`]).
//!
//! Every message but [`SplitClientMessage::End`] carries the sender's full state and replaces the
//! one before it, so a peer that connects again only has to send its state again. All of them are
//! JSON text messages on a WebSocket.

use std::{collections::BTreeMap, fmt, time::Duration};

use serde::{Deserialize, Serialize};
use strum_macros::Display;

use crate::ReplicaId;

/// Environment variable in which an admin declares the queues of a serverless service that
/// developers may split, as a JSON array of [`QueueDeclaration`]s, e.g.
/// `[{"id":"orders","kind":"SQS","env":"ORDERS_QUEUE_URL"}]`.
///
/// It is also the admin's consent to restart the service when a split starts and ends, or only the
/// application in its tasks with [`SPLIT_QUEUES_RESTART_ENV`]. Without it the application starts
/// with no wait, and nothing restarts it. A queue with
/// `"split":"always"` ([`SplitWhen::Always`]) is split without a session, so that an application
/// reads the temporary queue from its start and a session waits for no restart.
/// [`SPLIT_QUEUES_WHEN_ENV`] can say that for every queue at once. A variable that holds more than
/// the address, as a JSON document or a longer string does, takes a
/// [`QueueDeclaration::value_selector`] or a [`QueueDeclaration::value_pattern`]. Its value has to
/// be one line, since a queue whose value has a line break can't be split. The other keys a queue
/// can have are those of [`QueueSettings`].
pub const SPLIT_QUEUES_ENV: &str = "MIRRORD_REMOTE_SPLIT_QUEUES";

/// Environment variable with which an admin has every queue of [`SPLIT_QUEUES_ENV`] split always,
/// by setting it to `always`, the name of [`SplitWhen::Always`]. Each declared queue is then split
/// always, whatever its own `split` key says.
///
/// Without the variable, with an empty one or with `on_session`, each queue follows its own key.
pub const SPLIT_QUEUES_WHEN_ENV: &str = "MIRRORD_REMOTE_SPLIT_QUEUES_WHEN";

/// Environment variable with which an admin says what is restarted when the application has to
/// read other queues.
///
/// With `app`, the bootstrap stays as the container's main process and runs the application as
/// its child, so that it can replace the application inside the running task
/// ([`AppReplica::restarts_in_place`]). It starts a second one next to the first, and stops the
/// first once the second is up, so for a moment the container needs the memory of both. The
/// resource manager still restarts the service when a task can't do that, or takes too long.
/// Without the variable, with an empty one or with any other value than `app`, it always restarts
/// the service, which replaces its tasks.
pub const SPLIT_QUEUES_RESTART_ENV: &str = "MIRRORD_REMOTE_SPLIT_QUEUES_RESTART";

/// How long an application that is started next to a running one may take to be up. Past it, it is
/// stopped, and the running one goes on.
pub const APP_START_LIMIT: Duration = Duration::from_secs(60);

/// How long an application that is restarted in place has between the signal to stop and being
/// killed. It is the time that ECS gives a container by default. The `stopTimeout` of the task
/// definition doesn't change it, since ECS doesn't tell the container that value.
pub const APP_STOP_GRACE: Duration = Duration::from_secs(30);

/// How often the sessions-manager pings the peer of a queue splitting WebSocket.
pub const QUEUE_SPLITS_PING_INTERVAL: Duration = Duration::from_secs(10);

/// How long either side of a queue splitting WebSocket waits for any frame before it treats the
/// connection as lost: three [`QUEUE_SPLITS_PING_INTERVAL`]s. A laptop that sleeps or loses its
/// network closes nothing, so without it such a session would never end. The sessions-manager
/// looks when it pings, so a silent peer is dropped up to one interval later.
pub const QUEUE_SPLITS_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a session whose WebSocket closed without [`SplitClientMessage::End`] stays in the
/// [`EnvironmentSnapshot`]. It covers a network blip, and the moment between the CLI's connection
/// and that of the proxy, which takes the session over. A session that comes back later is a new
/// one to the resource manager, with another queue.
pub const SPLIT_SESSION_GRACE: Duration = Duration::from_secs(30);

/// The broker a declared queue lives on.
///
/// The names are the ones of `queue_type` in the mirrord config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Display)]
pub enum SplitQueueKind {
    #[serde(rename = "SQS")]
    #[strum(serialize = "SQS")]
    Sqs,
    /// A broker this build doesn't know.
    #[serde(other)]
    #[strum(serialize = "unknown")]
    Unknown,
}

/// When the service reads a temporary queue in the place of a declared one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitWhen {
    /// From a developer's first session until some time after the last one. The service, or with
    /// [`SPLIT_QUEUES_RESTART_ENV`] only its application, is restarted when that starts and when it
    /// ends, and outside that time it reads its own queue.
    #[default]
    OnSession,
    /// From the first connected replica that declares the queue so, with or without a session,
    /// until the replicas declare it in another way or none of them reads the temporary queue. An
    /// application that starts in that time reads the temporary queue, so a session waits for no
    /// restart, and every message that the service gets from the queue passes through the
    /// splitter. One that got no answer in time starts on its own queue, and is restarted.
    Always,
    /// A value this build doesn't know. Such a queue is split on a session.
    #[serde(other)]
    Unknown,
}

impl SplitWhen {
    fn is_on_session(&self) -> bool {
        *self == Self::OnSession
    }
}

/// One queue of [`SPLIT_QUEUES_ENV`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueDeclaration {
    /// What developers call the queue in `feature.split_queues`.
    pub id: String,
    pub kind: SplitQueueKind,
    /// The environment variable the application reads the queue's address from.
    pub env: String,
    /// Where the address is when the value of [`Self::env`] is a JSON document, or a YAML one
    /// written on one line: a selector as `.queues.orders`, of keys that each follow a dot. It has
    /// to select one string. Without it and without [`Self::value_pattern`], the whole value is
    /// the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_selector: Option<String>,
    /// Where the address is when the value of [`Self::env`] is a longer string, as
    /// `sqs://orders?wait=20`: a regex whose capture group named `value`, or else its first
    /// group, is the address. It wins over [`Self::value_selector`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_pattern: Option<String>,
    #[serde(default, skip_serializing_if = "SplitWhen::is_on_session")]
    pub split: SplitWhen,
    #[serde(flatten)]
    pub settings: QueueSettings,
}

/// What an admin can set for the split of a declared queue, each as a key of its own next to `id`.
/// A queue without any of them is split as one was before they existed.
///
/// The agent beside the application reads them, so an agent that predates a key leaves it out, and
/// the queue is split without it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSettings {
    /// The queue gets its messages from an SNS topic without raw message delivery, so the
    /// attributes that a session's attribute filter looks at are in the body. A message that has
    /// attributes of its own is matched by those alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sns: bool,
    /// The queue gets S3 event notifications, so a session's jq filter can ask for the metadata
    /// of the object, as `S3Metadata`. The resource manager then reads that object's metadata,
    /// which its role has to allow.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub s3_event: bool,
    /// Each message that goes to a session's queue gets the session's `key` as the message
    /// attribute `mirrord-key`, unless it has one of that name, has ten attributes already, or
    /// would then be larger than that queue takes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub session_key_attribute: bool,
    /// Tags for the temporary queues, on top of those of the real queue, which they get too. A tag
    /// set here wins over one of the same name there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: BTreeMap<String, String>,
    /// How the temporary queues are named, e.g. `mirrord{{FALLBACK}}{{RANDOM}}-{{ORIGINAL}}`:
    /// `{{RANDOM}}` is ten random letters and has to be there, `{{FALLBACK}}` is `-main-` for the
    /// queue the service reads and `-` for a session's, and `{{ORIGINAL}}` is the real queue's
    /// name without `.fifo`, which ends the name of a FIFO queue's temporary queues either way.
    /// Without it they are named `mirrord[-main]-<ten random letters>-<name>`. The role of
    /// the resource manager has to cover the names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmp_name_template: Option<String>,
    /// The filter of a session that brings none for this queue: a jq program that is run on each
    /// message, e.g. `.MessageAttributes.tenant.StringValue`. The session gets the messages for
    /// which the program returns the session's `key` as a string or a number, so it needs one.
    /// Without this setting, a session that brings no filter for the queue is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_jq_filter: Option<String>,
    /// A session that brings a filter of its own for this queue is refused. Needs
    /// [`Self::key_jq_filter`], which is then the only filter the queue's sessions have.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enforce_filter: bool,
    /// What the attribute filter that a session brings for this queue has to have, as the
    /// `rules` of a queue in the operator's `splitQueues` policy, e.g.
    /// `{"allOf": [{"key": "tenant", "pattern": "^dev-"}]}`. This crate, the agent and the
    /// sessions-manager only pass it on, and the resource manager refuses a session whose filter
    /// doesn't meet it, or that brings only a jq filter, which it can't compare with rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_rules: Option<serde_json::Value>,
}

/// A declared queue with the address the service's own configuration gives it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppQueue {
    #[serde(flatten)]
    pub declaration: QueueDeclaration,
    /// The whole value of [`QueueDeclaration::env`] in the task definition, so never a temporary
    /// queue. The resource manager finds the address in it when the declaration has a
    /// [`QueueDeclaration::value_selector`] or a [`QueueDeclaration::value_pattern`].
    pub address: String,
}

/// Where a replica runs, with what it takes to restart its service there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AppPlatform {
    /// A task of an Amazon ECS service.
    Ecs { cluster: String, service: String },
    /// A platform this build doesn't know, or a replica that no service restarts, such as a
    /// standalone ECS task.
    #[serde(other)]
    Unknown,
}

/// Which queue addresses a replica's application has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReplicaState {
    /// The application waits for [`AppAddresses`] before its code starts.
    Waiting,
    /// The application runs.
    Started {
        /// What it was given, by queue id, as [`AppAddresses::addresses`] had it. A queue that is
        /// missing here is read at its [`AppQueue::address`].
        addresses: BTreeMap<String, String>,
    },
    /// A state this build doesn't know.
    #[serde(other)]
    Unknown,
}

/// What the agent beside a replica says about its application.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppReplica {
    pub platform: AppPlatform,
    pub queues: Vec<AppQueue>,
    pub state: ReplicaState,
    /// The agent can start the running application again with other addresses, see
    /// [`SPLIT_QUEUES_RESTART_ENV`]. It does so when it gets [`AppAddresses`] that differ from
    /// those in [`Self::state`], which stays as it is until only an application with the new ones
    /// runs. An agent that predates it sends none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restarts_in_place: bool,
    /// What the application was given that the bootstrap starts next to the one in
    /// [`Self::state`], by queue id as there. Both run until the first one has stopped, and then
    /// this is [`None`] again and the state has these addresses. So a queue that is named here may
    /// be read already, while those of the state still are. An agent that predates it sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starting: Option<BTreeMap<String, String>>,
}

impl AppReplica {
    /// Whether [`AppAddresses`] that come for the replica reach its application.
    pub fn takes_addresses(&self) -> bool {
        match self.state {
            ReplicaState::Waiting => true,
            ReplicaState::Started { .. } => self.restarts_in_place,
            ReplicaState::Unknown => false,
        }
    }
}

/// The answer to a replica that takes one, see [`AppReplica::takes_addresses`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppAddresses {
    /// The new value of each queue's [`QueueDeclaration::env`], by queue id: the temporary queue's
    /// address, inside the rest of the value when the declaration says where the address is.
    /// Queues that share a variable get one value, with all of their addresses in it. A queue
    /// that is missing here keeps its own address.
    pub addresses: BTreeMap<String, String>,
}

/// The [`SplitQueueRequest::id`] that stands for every queue of the request's kind that the service
/// declares and the session doesn't name.
pub const ALL_QUEUES: &str = "*";

/// One queue a developer's session splits, or with [`ALL_QUEUES`] as its id the queues that
/// stands for.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitQueueRequest {
    /// The [`QueueDeclaration::id`], or [`ALL_QUEUES`].
    pub id: String,
    pub kind: SplitQueueKind,
    /// Matched messages are copied to the developer, and the service gets them too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mirror: bool,
    /// The attribute filter, a `mirrord_operator::crd::queue_filter::MessageFilter` as JSON. This
    /// crate and the sessions-manager only pass it on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_filter: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jq_filter: Option<String>,
}

/// Leaves the filters out, since they describe the customer's messages.
impl fmt::Debug for SplitQueueRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SplitQueueRequest")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("mirror", &self.mirror)
            .finish_non_exhaustive()
    }
}

/// The queues a developer's session splits, each id at most once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitRequest {
    pub queues: Vec<SplitQueueRequest>,
    /// The `key` of the session's mirrord config, for the queues that are declared with
    /// [`QueueSettings::session_key_attribute`]. A CLI that predates it sends none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// What a developer's session sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SplitClientMessage {
    Start(SplitRequest),
    /// The session is over, so the sessions-manager doesn't wait [`SPLIT_SESSION_GRACE`] for it to
    /// come back.
    End,
    /// A message this build doesn't know, which changes nothing.
    #[serde(other)]
    Unknown,
}

/// How far a session's split is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SplitStatus {
    /// No resource manager is connected for the session's environment. One that restarts comes
    /// back, so a session that heard from it before keeps waiting.
    NoResourceManager,
    /// The temporary queues are being created, and the service moves to them.
    Moving {
        /// Replicas that already read the temporary queue.
        moved: usize,
        total: usize,
        /// What keeps the service from moving, in words for the developer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked: Option<String>,
    },
    /// A replica was seen to read the temporary queue, so the local application can start.
    Ready {
        /// What the local application reads its queues from, by environment variable. A variable
        /// that holds more than an address has its whole value as the task definition has it,
        /// with the address of the session's own queue in the place of each queue it splits.
        env: BTreeMap<String, String>,
    },
    /// The split can't work, and asking again won't change it.
    Failed { message: String },
    /// A status this build doesn't know. The session keeps waiting for one it does.
    #[serde(other)]
    Unknown,
}

/// A connected replica, as the resource manager sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaSnapshot {
    pub service: String,
    pub replica_id: ReplicaId,
    #[serde(flatten)]
    pub replica: AppReplica,
}

/// A developer's session, as the resource manager sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitSessionSnapshot {
    pub service: String,
    pub session_id: String,
    #[serde(flatten)]
    pub request: SplitRequest,
}

/// Everything the sessions-manager knows about the queue splits of one environment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentSnapshot {
    pub replicas: Vec<ReplicaSnapshot>,
    pub sessions: Vec<SplitSessionSnapshot>,
}

/// What the application of a replica starts with, or starts again with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaAnswer {
    pub service: String,
    pub replica_id: ReplicaId,
    #[serde(flatten)]
    pub addresses: AppAddresses,
}

/// The status of one developer's session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitSessionAnswer {
    pub service: String,
    pub session_id: String,
    pub status: SplitStatus,
}

/// Everything the resource manager decided about the peers in the last [`EnvironmentSnapshot`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentAnswers {
    pub replicas: Vec<ReplicaAnswer>,
    pub sessions: Vec<SplitSessionAnswer>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Admins write the declaration by hand, and a broker added later must not make the agent
    /// drop the queues it does know.
    #[test]
    fn declaration_reads_unknown_brokers() {
        let queues: Vec<QueueDeclaration> = serde_json::from_str(
            r#"[{"id":"orders","kind":"SQS","env":"ORDERS_QUEUE_URL"},
                {"id":"events","kind":"Other","env":"EVENTS"}]"#,
        )
        .unwrap();
        assert_eq!(
            queues.iter().map(|queue| queue.kind).collect::<Vec<_>>(),
            [SplitQueueKind::Sqs, SplitQueueKind::Unknown],
        );
    }

    /// A declaration without `split`, as every one was before the key existed, is split when a
    /// session asks. A value added later must not make the agent drop the queue.
    #[test]
    fn declaration_reads_when_to_split() {
        let queues: Vec<QueueDeclaration> = serde_json::from_str(
            r#"[{"id":"orders","kind":"SQS","env":"ORDERS_QUEUE_URL"},
                {"id":"invoices","kind":"SQS","env":"INVOICES","split":"always"},
                {"id":"refunds","kind":"SQS","env":"REFUNDS","split":"on_session"},
                {"id":"events","kind":"SQS","env":"EVENTS","split":"sometimes"}]"#,
        )
        .unwrap();
        assert_eq!(
            queues.iter().map(|queue| queue.split).collect::<Vec<_>>(),
            [
                SplitWhen::OnSession,
                SplitWhen::Always,
                SplitWhen::OnSession,
                SplitWhen::Unknown
            ],
        );
        // What the first one is sent as, to a peer that doesn't know the key.
        assert_eq!(
            serde_json::to_value(queues.first()).unwrap(),
            json!({"id": "orders", "kind": "SQS", "env": "ORDERS_QUEUE_URL"}),
        );
    }

    /// A declaration with the admin's settings for the filters of its sessions carries them to
    /// the resource manager, which applies them, and one without is sent as before.
    #[test]
    fn declaration_reads_the_rules_for_filters() {
        let declared = json!({
            "id": "orders",
            "kind": "SQS",
            "env": "ORDERS",
            "key_jq_filter": ".MessageAttributes.tenant.StringValue",
            "enforce_filter": true,
            "filter_rules": { "allOf": [{ "key": "tenant", "pattern": "^dev-" }] },
        });
        let queue: QueueDeclaration = serde_json::from_value(declared.clone()).unwrap();
        assert_eq!(
            queue.settings.key_jq_filter.as_deref(),
            Some(".MessageAttributes.tenant.StringValue")
        );
        assert!(queue.settings.enforce_filter);
        assert_eq!(
            queue.settings.filter_rules.as_ref(),
            declared.get("filter_rules")
        );
        assert_eq!(serde_json::to_value(&queue).unwrap(), declared);

        let plain: QueueDeclaration =
            serde_json::from_value(json!({ "id": "orders", "kind": "SQS", "env": "ORDERS" }))
                .unwrap();
        assert_eq!(plain.settings, QueueSettings::default());
    }

    /// A declaration without `value_selector` and `value_pattern`, as every one was before they
    /// existed, is sent as before. One with them carries them to the resource manager, which is
    /// the one that reads them.
    #[test]
    fn declaration_reads_where_the_address_is() {
        let queues: Vec<QueueDeclaration> = serde_json::from_str(
            r#"[{"id":"orders","kind":"SQS","env":"APP_CONFIG","value_selector":".queues.orders"},
                {"id":"events","kind":"SQS","env":"EVENTS","value_pattern":"^sqs://([^?]+)"},
                {"id":"plain","kind":"SQS","env":"PLAIN"}]"#,
        )
        .unwrap();
        let [selected, matched, plain] = <[QueueDeclaration; 3]>::try_from(queues).unwrap();
        assert_eq!(selected.value_selector.as_deref(), Some(".queues.orders"));
        assert_eq!(matched.value_pattern.as_deref(), Some("^sqs://([^?]+)"));
        assert_eq!(
            serde_json::to_value(&selected).unwrap(),
            json!({
                "id": "orders",
                "kind": "SQS",
                "env": "APP_CONFIG",
                "value_selector": ".queues.orders",
            }),
        );
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({ "id": "plain", "kind": "SQS", "env": "PLAIN" }),
        );
    }

    /// A declaration without the keys of [`QueueSettings`], as every one was before they existed,
    /// has none set, and is sent as before. One with them carries them to the resource manager
    /// inside the queue, and a session's key travels next to its queues.
    #[test]
    fn declaration_reads_the_settings_of_a_queue() {
        let queues: Vec<QueueDeclaration> = serde_json::from_str(
            r#"[{"id":"orders","kind":"SQS","env":"ORDERS_QUEUE_URL"},
                {"id":"events","kind":"SQS","env":"EVENTS","sns":true,"s3_event":true,
                 "session_key_attribute":true,"tags":{"team":"payments"},
                 "tmp_name_template":"mirrord{{FALLBACK}}{{RANDOM}}-{{ORIGINAL}}"}]"#,
        )
        .unwrap();
        let [plain, set] = <[QueueDeclaration; 2]>::try_from(queues).unwrap();
        assert_eq!(plain.settings, QueueSettings::default());
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({ "id": "orders", "kind": "SQS", "env": "ORDERS_QUEUE_URL" }),
        );
        let settings = QueueSettings {
            sns: true,
            s3_event: true,
            session_key_attribute: true,
            tags: [("team".to_owned(), "payments".to_owned())].into(),
            tmp_name_template: Some("mirrord{{FALLBACK}}{{RANDOM}}-{{ORIGINAL}}".to_owned()),
            ..Default::default()
        };
        assert_eq!(set.settings, settings);
        let queue = AppQueue {
            declaration: set,
            address: "https://sqs/events".to_owned(),
        };
        let sent = serde_json::to_value(&queue).unwrap();
        assert_eq!(sent.get("sns"), Some(&json!(true)));
        assert_eq!(sent.get("tags"), Some(&json!({ "team": "payments" })));
        assert_eq!(serde_json::from_value::<AppQueue>(sent).unwrap(), queue);

        let request = SplitRequest {
            queues: Vec::new(),
            key: Some("anna".to_owned()),
        };
        let sent = serde_json::to_value(&request).unwrap();
        assert_eq!(sent, json!({ "queues": [], "key": "anna" }));
        assert_eq!(
            serde_json::from_value::<SplitRequest>(json!({ "queues": [] })).unwrap(),
            SplitRequest {
                queues: Vec::new(),
                key: None,
            },
        );
    }

    /// The agent, the CLI, the sessions-manager and the resource manager are released on their own
    /// schedules, so the shapes they exchange can't change.
    #[test]
    fn wire_shapes_are_stable() {
        let replica = ReplicaSnapshot {
            service: "payments".to_owned(),
            replica_id: ReplicaId::new("task-a"),
            replica: AppReplica {
                platform: AppPlatform::Ecs {
                    cluster: "demo".to_owned(),
                    service: "payments".to_owned(),
                },
                queues: vec![AppQueue {
                    declaration: QueueDeclaration {
                        id: "orders".to_owned(),
                        kind: SplitQueueKind::Sqs,
                        env: "ORDERS_QUEUE_URL".to_owned(),
                        value_selector: None,
                        value_pattern: None,
                        split: SplitWhen::OnSession,
                        settings: QueueSettings::default(),
                    },
                    address: "https://sqs/orders".to_owned(),
                }],
                state: ReplicaState::Started {
                    addresses: [("orders".to_owned(), "https://sqs/tmp".to_owned())].into(),
                },
                restarts_in_place: false,
                starting: None,
            },
        };
        let expected = json!({
            "service": "payments",
            "replica_id": "task-a",
            "platform": { "type": "ecs", "cluster": "demo", "service": "payments" },
            "queues": [{
                "id": "orders",
                "kind": "SQS",
                "env": "ORDERS_QUEUE_URL",
                "address": "https://sqs/orders",
            }],
            "state": { "type": "started", "addresses": { "orders": "https://sqs/tmp" } },
        });
        assert_eq!(serde_json::to_value(&replica).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<ReplicaSnapshot>(expected).unwrap(),
            replica,
        );

        assert_eq!(
            serde_json::to_value(SplitClientMessage::Start(SplitRequest {
                queues: vec![SplitQueueRequest {
                    id: "orders".to_owned(),
                    kind: SplitQueueKind::Sqs,
                    mirror: false,
                    message_filter: None,
                    jq_filter: Some(".x".to_owned()),
                }],
                key: None,
            }))
            .unwrap(),
            json!({
                "type": "start",
                "queues": [{ "id": "orders", "kind": "SQS", "jq_filter": ".x" }],
            }),
        );
    }

    /// A newer peer can send a message, a status, a state or a platform that this build predates.
    #[test]
    fn unknown_variants_are_read() {
        assert_eq!(
            serde_json::from_value::<SplitStatus>(json!({ "type": "paused", "for": 3 })).unwrap(),
            SplitStatus::Unknown,
        );
        assert_eq!(
            serde_json::from_value::<AppPlatform>(json!({ "type": "cloud_run", "name": "x" }))
                .unwrap(),
            AppPlatform::Unknown,
        );
        assert_eq!(
            serde_json::from_value::<ReplicaState>(json!({ "type": "draining", "since": 1 }))
                .unwrap(),
            ReplicaState::Unknown,
        );
        assert_eq!(
            serde_json::from_value::<SplitClientMessage>(json!({ "type": "pause", "for": 3 }))
                .unwrap(),
            SplitClientMessage::Unknown,
        );
    }

    #[test]
    fn answer_shapes_are_stable() {
        let status = |status| serde_json::to_value::<SplitStatus>(status).unwrap();
        assert_eq!(
            status(SplitStatus::Ready {
                env: [("ORDERS_QUEUE_URL".to_owned(), "https://sqs/tmp".to_owned())].into(),
            }),
            json!({ "type": "ready", "env": { "ORDERS_QUEUE_URL": "https://sqs/tmp" } }),
        );
        assert_eq!(
            status(SplitStatus::Moving {
                moved: 1,
                total: 2,
                blocked: Some("why".to_owned()),
            }),
            json!({ "type": "moving", "moved": 1, "total": 2, "blocked": "why" }),
        );
        assert_eq!(
            status(SplitStatus::Failed {
                message: "why".to_owned(),
            }),
            json!({ "type": "failed", "message": "why" }),
        );
        assert_eq!(
            status(SplitStatus::NoResourceManager),
            json!({ "type": "no_resource_manager" }),
        );
        assert_eq!(
            serde_json::to_value(ReplicaState::Waiting).unwrap(),
            json!({ "type": "waiting" }),
        );
        assert_eq!(
            serde_json::to_value(EnvironmentAnswers {
                replicas: vec![ReplicaAnswer {
                    service: "payments".to_owned(),
                    replica_id: ReplicaId::new("task-a"),
                    addresses: AppAddresses {
                        addresses: [("orders".to_owned(), "https://sqs/tmp".to_owned())].into(),
                    },
                }],
                sessions: vec![SplitSessionAnswer {
                    service: "payments".to_owned(),
                    session_id: "a".to_owned(),
                    status: SplitStatus::NoResourceManager,
                }],
            })
            .unwrap(),
            json!({
                "replicas": [{
                    "service": "payments",
                    "replica_id": "task-a",
                    "addresses": { "orders": "https://sqs/tmp" },
                }],
                "sessions": [{
                    "service": "payments",
                    "session_id": "a",
                    "status": { "type": "no_resource_manager" },
                }],
            }),
        );
    }

    #[test]
    fn debug_leaves_filters_out() {
        let request = SplitQueueRequest {
            id: "orders".to_owned(),
            kind: SplitQueueKind::Sqs,
            mirror: false,
            message_filter: Some(json!({ "type": "metadata", "pattern": "secret" })),
            jq_filter: Some("secret".to_owned()),
        };
        assert!(!format!("{request:?}").contains("secret"));
    }
}
