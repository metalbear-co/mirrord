//! Client-side integration with the mirrord sessions-manager.
//!
//! The sessions-manager coordinates connections between mirrord agents and
//! intproxies. This crate implements the client side of that coordination for
//! both peers.
//!
//! [`AgentClient`] registers an agent replica with the sessions-manager and
//! runs its control plane in the background, receiving connection assignments
//! and establishing the corresponding data-plane connections. [`IntproxyClient`]
//! registers an intproxy connection, waits for its assignment, and connects to
//! the assigned data plane.
//!
//! Communication with the sessions-manager is split into a control plane,
//! responsible for registration and assignment, and a data plane, which carries
//! the connection established for an assignment. Both planes are reached through
//! a [`SessionsManagerTransport`]: [`DirectTransport`] for a standalone
//! sessions-manager, [`OperatorTransport`] for the one hosted by the mirrord
//! operator.
//!
//! The queues of a serverless service are split over separate WebSockets
//! ([`QueueSplitsSocket`]), which only a standalone sessions-manager serves.

mod assignments;
mod client;
mod control_plane;
mod credentials;
mod error;
#[cfg(test)]
mod intproxy_credentials_tests;
mod queue_splits;
mod retry;
mod tls;
mod transport;

pub use client::{
    AgentClient, AgentGate, AssignedConnection, IntproxyClient, SessionsManagerConnectInfo,
    TaskEvent, TaskWatcher, login_tokens,
};
pub use credentials::{
    CloudTokenCredentials, CredentialProvider, LoginToken, LoginTokenCredentials, LoginTokenSource,
    SESSIONS_MANAGER_URL_DEFAULT, SharedSecretCredentials, cloud_url_from_env,
};
pub use error::{Result, SessionsManagerClientError};
pub use mirrord_sessions_manager_protocol::{
    ALL_QUEUES, AdmissionVerdict, AgentSelector, AppAddresses, AppPlatform, AppQueue, AppReplica,
    AwsBatchJob, EnvironmentAnswers, EnvironmentSnapshot, GateState, IntproxyIdentity,
    QueueDeclaration, QueueSettings, ReplicaAnswer, ReplicaId, ReplicaSnapshot, ReplicaState,
    SPLIT_QUEUES_ENV, SPLIT_QUEUES_WHEN_ENV, ServiceScope, SessionList, SessionOwner,
    SessionSummary, SplitClientMessage, SplitQueueKind, SplitQueueRequest, SplitRequest,
    SplitSessionAnswer, SplitSessionSnapshot, SplitStatus, SplitWhen, TaskEnded, TaskMatch,
};
pub use queue_splits::{
    AppQueuesSocket, QueueSplitsSocket, ResourceManagerSocket, SplitSessionSocket,
};
pub use transport::{
    DirectTransport, EndpointSource, OperatorTransport, SESSIONS_MANAGER_URL_ENV,
    SessionsManagerEndpoint, SessionsManagerTransport,
};
