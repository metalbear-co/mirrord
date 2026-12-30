use std::{fmt, num::ParseIntError};

pub use http::Error as HttpError;
use mirrord_auth::error::ApiKeyError;
use mirrord_config::config::ConfigError;
use mirrord_kube::error::KubeApiError;
use thiserror::Error;
use tower::retry::backoff::InvalidBackoff;

use crate::{
    client::access::OperatorAccessError,
    crd::{NewOperatorFeature, kube_target::UnknownTargetType, preview::PreviewSyncConfigError},
    types::PaidFeatureGate,
};

/// Operations performed on the operator via [`kube`] API.
#[derive(Debug)]
pub enum OperatorOperation {
    FindingOperator,
    FindingTarget,
    WebsocketConnection,
    CopyingTarget,
    GettingStatus,
    ReportingFeatureGate,
    SessionManagement,
    ListingTargets,
    DbBranching,
    PgBranching,
    MysqlBranching,
    MongodbBranching,
    PreparingClientCertificate,
    ReadShareLink,
    ReadingSessionStartTimings,
}

impl fmt::Display for OperatorOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let as_str = match self {
            Self::FindingOperator => "finding operator",
            Self::FindingTarget => "finding target",
            Self::WebsocketConnection => "creating a websocket connection",
            Self::CopyingTarget => "copying target",
            Self::GettingStatus => "getting status",
            Self::ReportingFeatureGate => "reporting feature gate hit",
            Self::SessionManagement => "session management",
            Self::ListingTargets => "listing targets",
            Self::DbBranching => "database branching",
            Self::PgBranching => "PostgreSQL branching",
            Self::MysqlBranching => "MySQL branching",
            Self::MongodbBranching => "MongoDB branching",
            Self::PreparingClientCertificate => "preparing client certificate",
            Self::ReadShareLink => "reading the share link",
            Self::ReadingSessionStartTimings => "reading the session's start timings",
        };

        f.write_str(as_str)
    }
}

#[derive(Debug, Error)]
pub enum OperatorApiError {
    #[error("failed to build a websocket connect request: {0}")]
    ConnectRequestBuildError(HttpError),

    #[error("configured baggage is not a valid HTTP header value: {0}")]
    InvalidBaggageHeader(#[from] http::header::InvalidHeaderValue),

    #[error("failed to create Kubernetes client: {0}")]
    CreateKubeClient(KubeApiError),

    /// The saved operator login cannot be used, so no client is built. The message is written for
    /// the developer and names the login to end or renew.
    #[error(transparent)]
    Access(#[from] OperatorAccessError),

    #[error("{operation} failed: {error}")]
    KubeError {
        error: kube::Error,
        operation: OperatorOperation,
    },

    #[error("mirrord operator {operator_version} does not support feature {feature}")]
    UnsupportedFeature {
        feature: NewOperatorFeature,
        operator_version: String,
    },

    /// The operator's version knows about the feature but the current deployment doesn't advertise
    /// it because it is disabled in the operator's configuration. Unlike
    /// [`Self::UnsupportedFeature`] this is not fixed by upgrading; the cluster admin has to
    /// enable it.
    #[error("feature {feature} is not enabled on this mirrord operator")]
    FeatureDisabled { feature: NewOperatorFeature },

    /// Discovery can stop preparation before the gated operation reaches the operator. The
    /// terminal async owner reports this refusal without counting server refusals again.
    #[error("{gate}")]
    LocalFeatureNotLicensed {
        feature: NewOperatorFeature,
        gate: PaidFeatureGate,
    },

    #[error("{gate}")]
    FeatureNotLicensed { gate: PaidFeatureGate },

    #[error("{operation} failed with code {}: {}", status.code, status.reason)]
    StatusFailure {
        operation: OperatorOperation,
        status: Box<kube::core::Status>,
    },

    #[error("mirrord operator license expired")]
    NoLicense,

    #[error("failed to prepare client certificate: {0}")]
    ClientCertError(String),

    #[error("mirrord operator returned a target of unknown type: {}", .0 .0)]
    FetchedUnknownTargetType(#[from] UnknownTargetType),

    #[error("mirrord operator failed KubeApi operation: {0}")]
    KubeApi(#[from] KubeApiError),

    #[error(transparent)]
    ParseInt(#[from] ParseIntError),

    #[error("copied target failed: {}", message.as_deref().unwrap_or("reason unknown"))]
    CopiedTargetFailed { message: Option<String> },

    #[error("operation timed out: {}", operation)]
    OperationTimeout { operation: OperatorOperation },

    #[error("{operation} failed: {message}")]
    BranchCreationFailed {
        operation: OperatorOperation,
        message: String,
    },

    #[error("failed to resolve target: {0}")]
    TargetResolutionFailed(String),

    #[error("unsupported target configuration: {0}")]
    UnsupportedTargetConfig(String),

    /// A session started with `share` can't run against this operator or target. The message is
    /// written for the user, so it is shown as it is.
    #[error("{0}")]
    LocalShare(String),

    #[error(transparent)]
    InvalidBackoff(#[from] InvalidBackoff),

    #[error(transparent)]
    ApiKey(#[from] ApiKeyError),

    #[error(transparent)]
    SerdeJson(#[from] serde_json::Error),

    #[error("failed to create credential secret: {0}")]
    CredentialSecretCreation(String),

    /// The operator could not resolve `feature.db_branches` against the target's
    /// `MirrordSplitConfig`. The message comes from the operator and names the workload, the
    /// namespace, and the configs it looked at.
    #[error("failed to resolve db_branches from the target's MirrordSplitConfig: {0}")]
    SplitConfigDbBranches(String),

    /// The requested copy mode is missing from the `copy.allowedModes` of a resolved entry. The
    /// message comes from the operator and names the entry, the mode and the allowed ones.
    #[error("{0}")]
    SplitConfigCopyModeNotAllowed(String),

    /// A resolved `dbBranches` entry does not parse with this CLI's config version.
    #[error(
        "dbBranches entry `{id}` on MirrordSplitConfig `{split_configs}` uses a setting this \
         mirrord version does not know: {error}"
    )]
    SplitConfigDbBranchEntry {
        id: String,
        split_configs: String,
        error: String,
    },

    /// A key of the requested `migrations` names no resolved entry, or an entry whose engine runs
    /// no migrations. `entries` lists the session's entries: all the workload has for `"*"`, only
    /// the requested ones for a list of ids.
    #[error(
        "`migrations` names the dbBranches entry `{id}`, which {problem}; {entries}; {next_step}"
    )]
    SplitConfigMigrationsEntry {
        id: String,
        problem: &'static str,
        entries: String,
        next_step: &'static str,
    },

    /// The requested `migrations` name an entry whose database has no `name`, which migrations
    /// run against. Only the `MirrordSplitConfig` can set it, so the user can't fix it in their
    /// own config.
    #[error(
        "`migrations` names the dbBranches entry `{id}`, which sets no database `name` on \
         MirrordSplitConfig `{split_configs}`, and migrations need one; ask the \
         MirrordSplitConfig owner to set `name` on the entry, or remove the `migrations` for \
         `{id}`"
    )]
    SplitConfigMigrationsEntryWithoutName { id: String, split_configs: String },

    /// The requested `migrations` of an entry fail the checks an inline entry's migrations get,
    /// or their local `path` can't be uploaded.
    #[error("the `migrations` for the dbBranches entry `{id}` can't be used: {error}")]
    SplitConfigMigrationsInvalid { id: String, error: String },

    /// The requested `migrations` have no entry id, and the session did not get exactly one SQL
    /// entry to apply them to.
    #[error(
        "`migrations` without an entry id applies to the workload's only SQL dbBranches entry, \
         but {sql_entries}; {next_step}"
    )]
    SplitConfigMigrationsNeedEntryId {
        sql_entries: String,
        next_step: &'static str,
    },

    /// The entries resolved from the target's `MirrordSplitConfig` fail a check an inline
    /// `feature.db_branches` fails at config load, such as a connection variable that
    /// `feature.env.override` also sets.
    #[error(
        "the db_branches resolved from the target's MirrordSplitConfig do not fit this config: {0}"
    )]
    ResolvedDbBranchesInvalid(#[source] ConfigError),

    /// Attaching to a branch another session created under the same key, from an entry whose
    /// copy mode differs from the one the branch was created with.
    #[error(
        "branch `{branch_id}` was created with copy mode \"{existing_mode}\", this session asks \
         for \"{requested_mode}\""
    )]
    BranchCopyModeMismatch {
        branch_id: String,
        existing_mode: String,
        requested_mode: String,
        /// Who created the branch: the `mirrord up` service, or else the session's target.
        created_by: String,
    },

    #[error("failed to create preview secret mounts: {0}")]
    PreviewSecretMountCreation(String),

    #[error("failed to read branch migrations from {path}: {error}")]
    MigrationsRead { path: String, error: String },

    #[error("migrations archive {path} too large: {size}/{limit} bytes")]
    MigrationsTooLarge {
        path: String,
        size: usize,
        limit: usize,
    },

    #[error(
        "the upload of `migrations.path` {path} exceeds the limit of {limit} bytes compressed; \
         leave out what the migrations don't import with `migrations.ignore` (largest, \
         uncompressed: {largest})"
    )]
    MigrationsUploadTooLarge {
        path: String,
        limit: usize,
        /// The largest files and directories of the upload with their sizes.
        largest: String,
    },

    #[error(transparent)]
    MigrationsRemote(#[from] PreviewSyncConfigError),
}

impl OperatorApiError {
    /// Whether the operator refused the operator-hosted sessions-manager because it either does
    /// not support it or has it turned off.
    pub fn is_sessions_manager_not_served(&self) -> bool {
        matches!(
            self,
            Self::FeatureDisabled {
                feature: NewOperatorFeature::ServerlessSessionsManager,
            } | Self::UnsupportedFeature {
                feature: NewOperatorFeature::ServerlessSessionsManager,
                ..
            }
        )
    }
}

pub type OperatorApiResult<T, E = OperatorApiError> = Result<T, E>;
