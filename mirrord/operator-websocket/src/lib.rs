//! WebSocket connection and upgrade support shared by operator API consumers:
//!
//! - [`connection`]: adapts an upgraded WebSocket to `mirrord-protocol` streams and sinks.
//! - [`upgrade`]: establishes WebSocket connections through the Kubernetes API server or a direct
//!   HTTPS endpoint.
//!
//! Keep this crate limited to transport concerns. It is used by the agent, so it deliberately
//! excludes operator CRDs, credentials, configuration, analytics, progress reporting, and other
//! high-level mirrord client packages.
//!
//! The WebSocket handshake and binary message framing are shared wire behavior: preserve the
//! Kubernetes API-server upgrade contract and the `mirrord-protocol` encoding when making changes.

#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

use k8s_openapi as _;

pub mod connection;
pub mod upgrade;
