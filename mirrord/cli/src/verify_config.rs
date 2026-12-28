//! `mirrord verify-config [--ide] {path}` builds a
//! [`VerifyConfig`](crate::Commands::VerifyConfig) enum after checking the config file passed in
//! `path`. It's used by the IDE plugins to display errors/warnings quickly, without having to start
//! mirrord-layer.

use std::ops::Not;

use error::CliResult;
use mirrord_config::{
    LayerConfig,
    config::ConfigContext,
    target::{
        Target, TargetConfig, TargetType, cron_job::CronJobTarget, deployment::DeploymentTarget,
        job::JobTarget, label::LabelTarget, pod::PodTarget, replica_set::ReplicaSetTarget,
        rollout::RolloutTarget, serverless::ServerlessTarget, service::ServiceTarget,
        stateful_set::StatefulSetTarget,
    },
};
use mirrord_operator::sso::LoginExpired;
use mirrord_progress::NullProgress;
use serde::Serialize;
use serde_json::Value;

use crate::{config::VerifyConfigArgs, error, error::CliError};

/// Practically the same as [`Target`], but differs in the way the `targetless` option is
/// serialized. [`Target::Targetless`] serializes as `null`, [`VerifiedTarget::Targetless`]
/// serializes as string `"targetless"`. This difference allows the IDEs to correctly decide whether
/// to show the target selection dialog.
///
/// Changing the way [`Target::Targetless`] serializes would be cumbersome for two reasons:
/// 1. It's used in a lot of places, e.g. CRDs
/// 2. `schemars` crate does not support nested `[serde(untagged)]` tags
#[derive(Serialize, Clone)]
enum VerifiedTarget {
    #[serde(rename = "targetless")]
    Targetless,

    #[serde(untagged)]
    Pod(PodTarget),
    #[serde(untagged)]
    Deployment(DeploymentTarget),
    #[serde(untagged)]
    Rollout(RolloutTarget),

    #[serde(untagged)]
    Job(JobTarget),

    #[serde(untagged)]
    CronJob(CronJobTarget),

    #[serde(untagged)]
    StatefulSet(StatefulSetTarget),

    #[serde(untagged)]
    Service(ServiceTarget),

    #[serde(untagged)]
    ReplicaSet(ReplicaSetTarget),

    #[serde(untagged)]
    Label(LabelTarget),

    #[serde(untagged)]
    Serverless(ServerlessTarget),
}

impl From<Target> for VerifiedTarget {
    fn from(value: Target) -> Self {
        match value {
            Target::Deployment(target) => Self::Deployment(target),
            Target::Pod(target) => Self::Pod(target),
            Target::Rollout(target) => Self::Rollout(target),
            Target::Job(target) => Self::Job(target),
            Target::CronJob(target) => Self::CronJob(target),
            Target::StatefulSet(target) => Self::StatefulSet(target),
            Target::Service(target) => Self::Service(target),
            Target::ReplicaSet(target) => Self::ReplicaSet(target),
            Target::Label(target) => Self::Label(target),
            Target::Serverless(target) => Self::Serverless(target),
            Target::Targetless => Self::Targetless,
        }
    }
}

impl From<VerifiedTarget> for TargetType {
    fn from(value: VerifiedTarget) -> Self {
        match value {
            VerifiedTarget::Targetless => TargetType::Targetless,
            VerifiedTarget::Pod(_) => TargetType::Pod,
            VerifiedTarget::Deployment(_) => TargetType::Deployment,
            VerifiedTarget::Rollout(_) => TargetType::Rollout,
            VerifiedTarget::Job(_) => TargetType::Job,
            VerifiedTarget::CronJob(_) => TargetType::CronJob,
            VerifiedTarget::StatefulSet(_) => TargetType::StatefulSet,
            VerifiedTarget::Service(_) => TargetType::Service,
            VerifiedTarget::ReplicaSet(_) => TargetType::ReplicaSet,
            VerifiedTarget::Label(_) => TargetType::Label,
            VerifiedTarget::Serverless(_) => TargetType::Serverless,
        }
    }
}

#[derive(Serialize, Clone)]
struct VerifiedTargetConfig {
    path: Option<VerifiedTarget>,
    namespace: Option<String>,
}

impl From<TargetConfig> for VerifiedTargetConfig {
    fn from(value: TargetConfig) -> Self {
        Self {
            path: value.path.map(Into::into),
            namespace: value.namespace,
        }
    }
}

/// Produced by calling `verify_config`.
///
/// It's consumed by the IDEs to check if a config is valid, or missing something, without starting
/// mirrord fully.
#[derive(Serialize)]
#[serde(tag = "type")]
enum VerifiedConfig {
    /// mirrord is able to run with this config, but it might have some issues or weird behavior
    /// depending on the `warnings`.
    Success {
        /// A valid, verified config for the `target` part of mirrord.
        config: VerifiedTargetConfig,
        /// Improper combination of features was requested, but mirrord can still run.
        warnings: Vec<String>,
        /// Target types compatible with the source config.
        /// Meant to be used by IDE plugins for customizing target selection.
        compatible_target_types: Vec<TargetType>,
        /// An optional fully resolved config with user's config and all default values being
        /// used.
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved_config: Option<Value>,
    },
    /// Invalid config was detected, mirrord cannot run.
    ///
    /// May be triggered by extra/lacking `,`, or invalid fields, etc.
    Fail {
        errors: Vec<String>,
        /// Set when the failure is the expired operator login, so the IDEs can offer a Log in
        /// action for it without matching the error text. Left out otherwise, which is also what
        /// older CLIs print.
        #[serde(rename = "loginExpired", skip_serializing_if = "Option::is_none")]
        login_expired: Option<ExpiredLogin>,
    },
}

/// The operator login whose expiry failed the config check.
#[derive(Serialize, Debug, PartialEq, Eq)]
struct ExpiredLogin {
    /// How the error message names the operator.
    host: String,
    /// What `mirrord login --url` takes to log in again.
    url: String,
}

impl From<&LoginExpired> for ExpiredLogin {
    fn from(expired: &LoginExpired) -> Self {
        Self {
            host: expired.host.clone(),
            url: expired.url.clone(),
        }
    }
}

impl From<&CliError> for VerifiedConfig {
    /// The failure as the IDEs read it: the message, and the login to renew when it is an expiry.
    fn from(fail: &CliError) -> Self {
        let login_expired = match fail {
            CliError::OperatorLoginExpired(expired) => Some(expired.into()),
            _ => None,
        };
        Self::Fail {
            errors: vec![fail.to_string()],
            login_expired,
        }
    }
}

/// Verifies a config file specified by `path`.
///
/// ## Usage
///
/// ```sh
/// mirrord verify-config [path]
/// ```
///
/// - Example:
///
/// ```sh
/// mirrord verify-config ./valid-config.json
///
///
/// {
///   "type": "Success",
///   "config": {
///     "path": {
///       "deployment": "sample-deployment",
///     },
///     "namespace": null
///   },
///   "warnings": [],
///   "compatible_target_types": ["targetless", "deployment", "rollout", "pod"]
/// }
/// ```
///
/// ```sh
/// mirrord verify-config ./broken-config.json
///
///
/// {
///   "type": "Fail",
///   "errors": ["Failed to verify mirrord config: failed to read config from file `./broken-config.json`: No such file or directory (os error 2)"]
/// }
/// ```
#[mirrord_macros::boxed_future]
pub(super) async fn verify_config(
    VerifyConfigArgs {
        ide,
        path,
        resolved,
    }: VerifyConfigArgs,
) -> CliResult<()> {
    let mut config_context = ConfigContext::default()
        .empty_target_final(ide.not())
        .override_env(LayerConfig::FILE_PATH_ENV, path);

    let layer_config: CliResult<LayerConfig> = async {
        let mut config = crate::util::resolve_layer_config(&mut config_context).await?;
        crate::profile::apply_profile_if_configured(&mut config, &NullProgress).await?;
        config.verify(&mut config_context)?;
        Ok(config)
    }
    .await;

    let verified = match layer_config {
        Ok(config) => VerifiedConfig::Success {
            config: config.target.clone().into(),
            warnings: config_context.into_warnings(),
            compatible_target_types: TargetType::all()
                .filter(|tt| tt.compatible_with(&config.feature))
                .collect(),
            resolved_config: resolved.then(|| config.as_file_config()).transpose()?,
        },
        Err(fail) => VerifiedConfig::from(&fail),
    };

    println!("{}", serde_json::to_string_pretty(&verified)?);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a config file, the IDEs run `verify-config` before anything else, so an expired login
    /// shows up here first: the failure names the login to renew, next to the sentence the
    /// developer reads.
    #[test]
    fn failure_names_the_expired_login() {
        let fail = CliError::OperatorLoginExpired(LoginExpired {
            host: "mirrord.corp.example.com".to_owned(),
            url: "https://mirrord.corp.example.com".to_owned(),
        });

        let json = serde_json::to_value(VerifiedConfig::from(&fail)).unwrap();

        assert_eq!(
            json,
            serde_json::json!({
                "type": "Fail",
                "errors": [
                    "Your login to mirrord.corp.example.com expired. Run mirrord login --url \
                     https://mirrord.corp.example.com."
                ],
                "loginExpired": {
                    "host": "mirrord.corp.example.com",
                    "url": "https://mirrord.corp.example.com",
                },
            })
        );
    }

    /// Any other failure prints the shape older CLIs print, which the released IDEs parse.
    #[test]
    fn other_failures_keep_the_old_shape() {
        let json = serde_json::to_value(VerifiedConfig::from(&CliError::NestedExec)).unwrap();

        assert_eq!(json.get("type").and_then(Value::as_str), Some("Fail"));
        assert!(json.get("loginExpired").is_none(), "{json}");
    }
}
