#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

/// Silences `deny(unused_crate_dependencies)` for the dependencies that only the console binary
/// uses.
mod binary_deps {
    use humantime as _;
    use mirrord_protocol as _;
    use tokio as _;
    use tracing as _;
    use tracing_subscriber as _;
}

pub mod async_logger;
pub mod error;
pub mod logger;
pub mod protocol;

pub use async_logger::init_async_logger;
pub use logger::{connect_early_logger, init_early_logger, init_logger};
