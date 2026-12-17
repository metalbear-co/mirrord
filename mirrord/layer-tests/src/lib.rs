#![expect(clippy::unwrap_used, reason = "test harness crate")]

pub mod fake_intproxy;
mod harness;
pub mod intproxy;

pub use harness::*;
