//! End-to-end test suite: runs test apps with the mirrord CLI against a Kubernetes cluster.
//!
//! - Every test always compiles; the nextest profiles in `.config/nextest.toml` select which tests
//!   run in each suite.
//! - Tests that should exercise both job and ephemeral-container agents take
//!   `#[values(AgentMode::Job, AgentMode::Ephemeral)]` ([`utils::AgentMode`]).
//! - Tests run in parallel on a shared cluster, so name created cluster resources with
//!   [`utils::random_string()`].
//! - Do not use `rstest`'s `#[timeout]`: `.config/nextest.toml` already enforces per-test timeouts
//!   and reports them as timeouts rather than panics.
//! - A test that mutates cluster-wide state or needs a different cluster gets its own nextest
//!   profile and Bazel target (for example `operator_install` and `traffic::ipv6`).
//! - Each target in `tests/BUILD.bazel` names its cluster (creating it via
//!   `scripts/e2e_runner.py` if missing), lists the test apps it runs in `data`, and only installs
//!   Argo Rollouts when `argo_rollouts = True`, so tests for a new app or rollout need both in
//!   their target.

#![warn(clippy::indexing_slicing)]

mod agent;
mod argo_rollout;
mod cleanup;
mod cli;
mod env;
mod file_ops;
mod http;
mod ls;
mod operator_install;
mod targetless;
mod traffic;

mod dirty_iptables;
pub mod utils;
