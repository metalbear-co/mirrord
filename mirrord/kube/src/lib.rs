#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

//! # Features
//!
//! ## `incluster`
//!
//! Turn this feature on if you want to connect to agent pods from within the cluster with a plain
//! TCP connection.
//!
//! ## `portforward`
//!
//! Turn this feature on if you want to connect to agent pods from outside the cluster with port
//! forwarding.

pub use kube;
#[cfg(test)]
use tower_test as _;

pub mod api;
pub mod client_cache;
pub mod error;
pub mod extract;
pub mod resolved;
pub mod retry;
