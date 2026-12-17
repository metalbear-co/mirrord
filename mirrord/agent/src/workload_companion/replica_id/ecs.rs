//! What the ECS task metadata endpoint (v4) says about the agent's task.

use serde::Deserialize;

use super::{ReplicaIdError, get_json};

/// Set by ECS (EC2 and Fargate) in every container. Points at the container's metadata endpoint,
/// e.g. `http://169.254.170.2/v4/<container-id>`.
const METADATA_URI_ENV: &str = "ECS_CONTAINER_METADATA_URI_V4";

/// The part of the task metadata response that the agent uses.
#[derive(Deserialize)]
pub(super) struct TaskMetadata {
    #[serde(rename = "TaskARN")]
    pub(super) task_arn: String,
    /// The cluster's ARN, or its short name on some EC2 container agents. The ECS API takes both.
    #[serde(rename = "Cluster", default)]
    pub(super) cluster: Option<String>,
    /// Set only for a task that an ECS service started, and on EC2 only by container agent 1.63.1
    /// or later.
    #[serde(rename = "ServiceName", default)]
    pub(super) service_name: Option<String>,
}

/// The container metadata endpoint of the ECS task the agent runs in.
#[derive(Debug)]
pub(super) struct Endpoint(String);

impl Endpoint {
    pub(super) fn from_env() -> Option<Self> {
        std::env::var(METADATA_URI_ENV).ok().map(Self)
    }

    pub(super) async fn task(&self) -> Result<TaskMetadata, ReplicaIdError> {
        let uri = format!("{}/task", self.0.trim_end_matches('/'));
        get_json(&uri, &[]).await
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn parses_task_arn() {
        let body =
            r#"{"Cluster":"c","TaskARN":"arn:aws:ecs:eu-west-1:123:task/c/abc","Family":"f"}"#;
        let metadata: TaskMetadata = serde_json::from_str(body).unwrap();
        assert_eq!(metadata.task_arn, "arn:aws:ecs:eu-west-1:123:task/c/abc");
        assert_eq!(metadata.cluster.as_deref(), Some("c"));
        assert_eq!(metadata.service_name, None);
    }

    #[tokio::test]
    async fn rejects_non_http_uri() {
        let endpoint = Endpoint("https://169.254.170.2/v4/x".to_owned());
        assert!(matches!(
            endpoint.task().await,
            Err(ReplicaIdError::InvalidUri(_))
        ));
    }
}
