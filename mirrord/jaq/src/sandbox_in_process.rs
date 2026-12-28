//! [`sandbox`](self) off Linux, where it has no worker processes: the worker binary relies on
//! Linux's limits and only builds there. Filters are compiled and run in the calling process
//! instead, by the same code the workers run, so they give the same results. A service that only
//! runs in production on Linux keeps its filters working when a developer runs it on their own
//! machine, such as the operator run through mirrord on a Mac.
//!
//! Only the length limits and [`Config::wall_time`] hold here, and the CPU-time, memory and stack
//! limits do not. A filter past its wall-clock limit keeps its blocking thread until it finishes,
//! and a tokio runtime that is dropped waits for that thread, so the service should shut its
//! runtime down with `shutdown_background`. A filter that allocates without bound or recurses too
//! deep can take the process down. That is the developer's own process, running their own
//! filters, but nothing that has to be protected from its filters may use this.

#[path = "sandbox/config.rs"]
mod config;
#[path = "sandbox/error.rs"]
mod error;
#[path = "sandbox/jq.rs"]
mod jq;

use std::{fmt, io, num::NonZeroU32, sync::Arc};

use serde::Serialize;
use tokio::{task, time::timeout};

pub use self::{
    config::Config,
    error::{Error, Limit},
};

/// Evaluates jq filters in the calling process, see the [module](self) for what that leaves out.
///
/// Cheap to clone.
#[derive(Clone)]
pub struct Sandbox(Arc<Config>);

/// A filter that compiles, see [`Sandbox::compile`]. Cheap to clone.
#[derive(Clone)]
pub struct Filter(Arc<str>);

/// An input serialized as JSON, see [`Sandbox::input`]. Cheap to clone.
#[derive(Clone)]
pub struct Input(Arc<[u8]>);

impl Sandbox {
    /// Creates the sandbox. Unlike on Linux, it can be created at any time, and does not fail.
    pub fn new(config: Config) -> io::Result<Self> {
        jq::init();
        Ok(Self(Arc::new(config)))
    }

    /// Checks that `source` compiles, see [`Sandbox::check`].
    pub async fn compile(&self, source: &str) -> Result<Filter, Error> {
        self.check(source).await?;
        Ok(Filter(source.into()))
    }

    /// Checks that `source` compiles.
    pub async fn check(&self, source: &str) -> Result<(), Error> {
        let limit = self.0.max_filter_len;
        if exceeds(source.len(), limit) {
            return Err(Error::FilterTooLarge {
                len: source.len(),
                limit: limit.get(),
            });
        }
        let source = source.to_owned();
        self.run(move || jq::compile(&source).map(drop))
            .await?
            .map_err(Error::InvalidFilter)
    }

    /// Serializes `value` for evaluation. An input can be passed to any number of evaluations,
    /// concurrent ones included. It is read by filters as its JSON serialization.
    pub fn input_renamed<T: Serialize + ?Sized>(&self, value: &T) -> Result<Input, Error> {
        let limit = self.0.max_input_len;
        let json =
            serde_json::to_vec(value).map_err(|error| Error::InvalidInput(error.to_string()))?;
        if exceeds(json.len(), limit) {
            return Err(Error::InputTooLarge { limit: limit.get() });
        }
        Ok(Input(json.into()))
    }

    /// Runs `filter` on `input` and reports whether it matched: the filter's first boolean output
    /// decides. A filter that raises an error before that boolean, or outputs no boolean, does not
    /// match.
    pub async fn evaluate(&self, filter: &Filter, input: &Input) -> Result<bool, Error> {
        if exceeds(input.0.len(), self.0.max_input_len) {
            return Err(Error::InputTooLarge {
                limit: self.0.max_input_len.get(),
            });
        }
        let limit = self.0.max_filter_len;
        if exceeds(filter.0.len(), limit) {
            return Err(Error::FilterTooLarge {
                len: filter.0.len(),
                limit: limit.get(),
            });
        }

        let (source, json) = (filter.0.clone(), input.0.clone());
        // jaq's values are not `Send`, so the input is parsed on the thread that runs the filter.
        self.run(move || {
            let input = jaq_json::read::parse_single(&json)
                .map_err(|_| Error::InvalidInput("the input is not valid JSON".to_owned()))?;
            let filter = jq::compile(&source).map_err(Error::InvalidFilter)?;
            Ok(jq::matches(&filter, input))
        })
        .await?
    }

    /// Runs every filter on `input`, and reports each one's verdict as
    /// [`evaluate`](Self::evaluate) does, in the same order.
    pub async fn evaluate_many(
        &self,
        filters: &[&Filter],
        input: &Input,
    ) -> Vec<Result<bool, Error>> {
        let mut results = Vec::with_capacity(filters.len());
        for filter in filters {
            results.push(self.evaluate(filter, input).await);
        }
        results
    }

    /// How many workers have been started so far, which is none: there are no workers here. For
    /// tests, as on Linux.
    #[doc(hidden)]
    pub fn workers_spawned(&self) -> u64 {
        0
    }

    /// Runs `f` on a blocking thread, and gives up on it after the wall-clock limit. The thread
    /// cannot be stopped, so it runs on until `f` returns.
    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Error> {
        match timeout(self.0.wall_time, task::spawn_blocking(f)).await {
            Ok(Ok(value)) => Ok(value),
            // jaq panicked, which on Linux would have killed the worker.
            Ok(Err(error)) => Err(Error::WorkerDied(error.to_string())),
            Err(_) => Err(Error::LimitExceeded(Limit::WallTime)),
        }
    }
}

fn exceeds(len: usize, limit: NonZeroU32) -> bool {
    usize::try_from(limit.get()).is_ok_and(|limit| len > limit)
}

impl fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sandbox")
            .field("config", &self.0)
            .finish_non_exhaustive()
    }
}

impl Filter {
    /// The filter's source.
    pub fn source(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Filter").field(&self.0).finish()
    }
}

impl Input {
    /// The input as JSON text.
    pub fn json(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Input")
            .field(&String::from_utf8_lossy(&self.0))
            .finish()
    }
}
