mod admission;
mod argv;
mod aws_batch;
mod error;
mod handoff;
mod incoming;
pub(crate) mod queue_splits;
mod replica_id;

pub(crate) use admission::{Admission, AdmissionHandle};
pub(crate) use argv::application_argv;
pub(crate) use aws_batch::aws_batch_job;
pub(crate) use error::RemoteIncomingHandoffError;
use mirrord_agent_env::envs;
pub(crate) use replica_id::resolve_replica_id;
use tokio_util::sync::CancellationToken;

use self::{
    handoff::ConnectionHandoffServer,
    incoming::{RemoteLayerIncoming, RemoteLayerPortRedirector},
};
use crate::{
    error::AgentResult,
    incoming::{
        MirrorHandle, RedirectorTask, RedirectorTaskConfig, StealHandle, tls::StealTlsHandlerStore,
    },
    task::{
        BgTaskRuntime,
        status::{BgTaskStatus, IntoStatus},
    },
    util::target_root::TargetRoot,
};

/// Starts and monitors the workload-companion's remote-layer incoming traffic infrastructure.
///
/// The returned handles connect client steal and mirror requests to the shared redirector, while
/// the private status tracks the redirector and connection-handoff server running on the target's
/// network runtime.
#[derive(Debug)]
pub(crate) struct WorkloadCompanionIngress {
    pub(crate) steal_handle: StealHandle,
    pub(crate) mirror_handle: MirrorHandle,
    status: BgTaskStatus,
}

impl WorkloadCompanionIngress {
    pub(crate) fn start(
        runtime: &BgTaskRuntime,
        target_root: TargetRoot,
        cancellation_token: CancellationToken,
    ) -> AgentResult<Self> {
        // IMPORTANT: this makes tokio tasks spawn on `runtime`, and registers the handoff
        // listener with `runtime`'s reactor, which is the one that polls it.
        // Do not remove this.
        let _rt = runtime.handle().enter();

        let tls_steal_config = envs::STEAL_TLS_CONFIG.from_env_or_default();
        let tls_handler_store = StealTlsHandlerStore::new(tls_steal_config, target_root);
        let RemoteLayerIncoming { redirector, sender } = RemoteLayerIncoming::new();
        let (redirector_task, steal_handle, mirror_handle) = RedirectorTask::new(
            redirector,
            tls_handler_store,
            Default::default(),
            // The remote layer hands off every accepted connection, including ones on ports that
            // no client has subscribed to yet.
            RedirectorTaskConfig {
                http_detect_inactive_ports: true,
                ..RedirectorTaskConfig::from_env()
            },
        );
        let handoff_server = ConnectionHandoffServer::bind(sender)?;

        let status = runtime
            .handle()
            .spawn(run_ingress(
                redirector_task,
                handoff_server,
                cancellation_token,
            ))
            .into_status("WorkloadCompanionIngress");

        Ok(Self {
            steal_handle,
            mirror_handle,
            status,
        })
    }

    pub(crate) fn status(&self) -> BgTaskStatus {
        self.status.clone()
    }
}

async fn run_ingress(
    redirector_task: RedirectorTask<RemoteLayerPortRedirector>,
    handoff_server: ConnectionHandoffServer,
    cancellation_token: CancellationToken,
) {
    tokio::select! {
        // The redirector is required for delivering accepted handoffs to steal and mirror clients,
        // so any termination ends the shared ingress background task.
        result = redirector_task.run() => {
            if let Err(error) = result {
                tracing::error!(%error, "remote-layer ingress task failed");
            } else {
                tracing::warn!("remote-layer ingress task stopped unexpectedly");
            }
        }
        // The handoff server is the remote layer's only ingress path, so any failure or unexpected
        // termination also ends the shared ingress background task.
        result = handoff_server.run(cancellation_token.clone()) => {
            if let Err(error) = result {
                tracing::error!(%error, "connection handoff server failed");
            } else if !cancellation_token.is_cancelled() {
                tracing::warn!("connection handoff server stopped unexpectedly");
            }
        }
        // Normal workload-companion shutdown drops both ingress futures and lets their owned
        // resources clean themselves up.
        _ = cancellation_token.cancelled() => {}
    }
}
