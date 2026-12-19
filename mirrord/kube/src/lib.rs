#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

pub use kube;
#[cfg(test)]
use tower_test as _;

pub mod api;
pub mod client_cache;
pub mod error;
pub mod extract;
pub mod resolved;
pub mod retry;
pub mod shared_credentials;
