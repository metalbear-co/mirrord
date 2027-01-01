//! The WebSockets that split a serverless service's queues, one kind for each party of
//! [`mirrord_sessions_manager_protocol`]'s queue splitting messages.
//!
//! Only a standalone sessions-manager serves them, so they are opened on [`DirectTransport`].

use std::{marker::PhantomData, time::Duration};

use futures::{SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use mirrord_sessions_manager_protocol::{
    AppAddresses, AppReplica, EnvironmentAnswers, EnvironmentSnapshot, QUEUE_SPLITS_IDLE_TIMEOUT,
    ReplicaId, ServiceScope, SplitClientMessage, SplitStatus,
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::{Instant, timeout, timeout_at};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::{
    client::{validate_environment, validate_scope},
    control_plane::api::ControlPlaneEndpoint,
    error::SessionsManagerClientError,
    transport::DirectTransport,
};

/// How long handing one message to the connection may take. The peer reads as messages come, so a
/// longer wait means that the connection is stuck.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// A WebSocket that sends `Tx` and receives `Rx` as JSON text messages.
///
/// It doesn't reconnect. Every message carries the sender's whole state, so after an error the
/// caller opens a new one and sends its state again.
pub struct QueueSplitsSocket<Tx, Rx> {
    stream: WebSocketStream<TokioIo<Upgraded>>,
    /// When the last frame came.
    heard_at: Instant,
    messages: PhantomData<fn(Tx) -> Rx>,
}

/// The agent's connection, for one replica.
pub type AppQueuesSocket = QueueSplitsSocket<AppReplica, AppAddresses>;
/// A developer's connection, for one session.
pub type SplitSessionSocket = QueueSplitsSocket<SplitClientMessage, SplitStatus>;
/// The resource manager's connection, for one environment.
pub type ResourceManagerSocket = QueueSplitsSocket<EnvironmentAnswers, EnvironmentSnapshot>;

impl<Tx: Serialize, Rx: DeserializeOwned> QueueSplitsSocket<Tx, Rx> {
    pub async fn send(&mut self, message: &Tx) -> Result<(), SessionsManagerClientError> {
        let text = serde_json::to_string(message)?;
        timeout(SEND_TIMEOUT, self.stream.send(Message::text(text)))
            .await
            .map_err(|_| SessionsManagerClientError::OperationTimeout)??;
        Ok(())
    }

    /// The next message. Fails once the connection closed, or when the sessions-manager, which
    /// pings it, stayed silent for [`QUEUE_SPLITS_IDLE_TIMEOUT`].
    ///
    /// Cancel safe, but a ping is answered only while this runs.
    pub async fn recv(&mut self) -> Result<Rx, SessionsManagerClientError> {
        loop {
            let frame = timeout_at(
                self.heard_at + QUEUE_SPLITS_IDLE_TIMEOUT,
                self.stream.next(),
            )
            .await
            .map_err(|_| SessionsManagerClientError::OperationTimeout)?;
            self.heard_at = Instant::now();
            match frame {
                Some(Ok(Message::Text(text))) => return Ok(serde_json::from_str(&text)?),
                Some(Ok(Message::Close(_))) | None => {
                    return Err(SessionsManagerClientError::QueueSplitsEnded);
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.into()),
            }
        }
    }

    /// Closes the connection, so that what was sent before is delivered.
    pub async fn close(mut self) -> Result<(), SessionsManagerClientError> {
        timeout(SEND_TIMEOUT, self.stream.close(None))
            .await
            .map_err(|_| SessionsManagerClientError::OperationTimeout)??;
        Ok(())
    }
}

impl DirectTransport {
    /// Opens the connection of the agent beside `replica_id`.
    pub async fn app_queues(
        &self,
        scope: &ServiceScope,
        replica_id: &ReplicaId,
    ) -> Result<AppQueuesSocket, SessionsManagerClientError> {
        let scope = &validate_scope(scope.clone())?;
        self.queue_splits_socket(
            ControlPlaneEndpoint::AppQueues { scope },
            Some(("replica_id", replica_id.as_str())),
        )
        .await
    }

    /// Opens the connection of the developer's session `session_id`, which can connect again
    /// under the same id to hold the same split.
    pub async fn split_session(
        &self,
        scope: &ServiceScope,
        session_id: &str,
    ) -> Result<SplitSessionSocket, SessionsManagerClientError> {
        let scope = &validate_scope(scope.clone())?;
        self.queue_splits_socket(
            ControlPlaneEndpoint::SplitSessions { scope },
            Some(("session_id", session_id)),
        )
        .await
    }

    /// Opens the connection of the resource manager of `environment`. The sessions-manager
    /// refuses it with `409 Conflict` while another one is connected.
    pub async fn resource_manager(
        &self,
        environment: &str,
    ) -> Result<ResourceManagerSocket, SessionsManagerClientError> {
        validate_environment(environment)?;
        self.queue_splits_socket(ControlPlaneEndpoint::ResourceManager { environment }, None)
            .await
    }

    async fn queue_splits_socket<Tx, Rx>(
        &self,
        endpoint: ControlPlaneEndpoint<'_>,
        query: Option<(&str, &str)>,
    ) -> Result<QueueSplitsSocket<Tx, Rx>, SessionsManagerClientError> {
        Ok(QueueSplitsSocket {
            stream: self.connect_control_websocket(endpoint, query).await?,
            heard_at: Instant::now(),
            messages: PhantomData,
        })
    }
}
