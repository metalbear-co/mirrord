//! # mirrord-operator
//!
//! Shared types and client API used by both the mirrord CLI and the mirrord Operator:
//!
//! - [`crd`]: Rust definitions for CRD specs and statuses, including `schemars` schema generation.
//! - [`client`]: Operator API client used by the CLI to check operator status, create/connect
//!   sessions, and manage resources through the operator's APIService.
//!
//! ## Compatibility
//!
//! Older released CLIs must keep working against newer operators, and a newer CLI must degrade
//! cleanly against an older operator:
//!
//! - Gate any newly required operator capability in the CLI with
//!   `require_feature(NewOperatorFeature::...)` so an older operator fails with a clear error
//!   instead of silently ignoring or hanging on the request. The exception is a capability that
//!   shipped before the operator started advertising it: rely on the operator's own error instead
//!   (see `required_branching_feature`).
//! - Keep CRD changes backwards-compatible. CRD schemas are generated from these types via
//!   `schemars` and installed into clusters; existing CR objects remain in the cluster across
//!   upgrades, and if the new operator cannot deserialize them, reconciliation loops fail
//!   permanently.
//!
//! ### CRD rules
//!
//! - Prefer additive changes. Use `Option<T>` with
//!   `#[serde(default, skip_serializing_if = "Option::is_none")]` for new optional fields. For
//!   containers (`Vec<T>`, `BTreeMap<K, V>`), avoid wrapping in `Option` and use
//!   `#[serde(default, skip_serializing_if = "Vec::is_empty")]` (or `BTreeMap::is_empty`).
//! - Prefer deterministic containers (`BTreeMap` over `HashMap`, `BTreeSet` over `HashSet`).
//! - Do not remove, rename, or change the serialized type of existing fields without a
//!   compatibility plan.
//! - Make enums forward-compatible with `#[serde(other)]` and an explicit `Unknown` variant.
//! - Never embed `mirrord-config` types directly in CRD specs or statuses, because CRDs have much
//!   stronger backwards-compatibility guarantees than config, so embedding a config type freezes
//!   it.
//!
//! ## Modifying a CRD
//!
//! The operator's Helm chart holds the rendered CRDs generated from this crate at the mirrord
//! commit the operator pins. After merging a CRD change here, bump the operator's pin and run
//! `bazel run //crates/operator-crd:write_crd` in the operator repository. Kubernetes prunes
//! fields missing from the installed CRD schema.
//!
//! If the operator places finalizers on objects of a new CRD that only the operator removes, add
//! the CRD to `FINALIZED_CRDS` in `mirrord/cli/src/operator/install/uninstall.rs` (and to
//! `clean_up` in the operator's `crates/operator-hooks/src/cleanup.rs`) so uninstalling does not
//! leave the CRD stuck behind its objects.

#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

#[cfg(test)]
use rstest as _;
#[cfg(test)]
use serde_saphyr as _;
#[cfg(test)]
use tempfile as _;

pub mod client;

pub mod crd;

pub mod preview_template;

pub mod sync;

pub mod share;

/// Wire format of the operator's single sign-on login.
pub mod sso;

pub mod wake;

/// Types used in the operator that don't require any special dependencies
pub mod types;
