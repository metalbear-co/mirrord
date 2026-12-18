#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

pub use kube;
#[cfg(test)]
use {http as _, tower_test as _};

pub mod api;
pub mod error;
pub mod extract;
pub mod resolved;
pub mod retry;
