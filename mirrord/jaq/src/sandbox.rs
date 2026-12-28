//! Evaluates untrusted jq filters on untrusted input, with every evaluation bounded in CPU time,
//! memory and stack, and unable to take the calling service down.
//!
//! The evaluator, [jaq](https://github.com/01mf02/jaq), takes no measures against resource
//! exhaustion: a filter, or the data it is run on, can loop forever, allocate without bound or
//! overflow the stack, and in-process each of those ends with the service stuck or dead. Here
//! filters run in separate worker processes instead, where the kernel enforces the limits and a
//! worker that breaks one is simply killed and replaced.
//!
//! - A **worker** is a process of the worker binary, `mirrord-jq-worker`, started when the pool
//!   needs one. Its standard input is its end of a socket, over which it gets its config and then
//!   one request at a time. The service reaps it to learn which limit, if any, killed it.
//! - The **service** side ([`Sandbox`]) keeps a pool of workers and hands each request to an idle
//!   one.
//!
//! Filters are compiled without [`DENIED_BUILTINS`](crate::DENIED_BUILTINS), so the sandbox
//! accepts the same filters as [`compile_jq`](crate::compile_jq).
//!
//! ```no_run
//! use mirrord_jaq::sandbox::{Config, Sandbox};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let sandbox = Sandbox::new(Config::default())?;
//!
//!     let high = sandbox.compile(r#".priority == "high""#).await?;
//!     let acme = sandbox.compile(r#".tenant | startswith("ac")"#).await?;
//!
//!     let message = sandbox.input_renamed(&serde_json::json!({"priority": "high", "tenant": "acme"}))?;
//!     assert!(sandbox.evaluate(&high, &message).await?);
//!     let verdicts = sandbox.evaluate_many(&[&high, &acme], &message).await;
//!     assert!(verdicts.into_iter().all(|verdict| matches!(verdict, Ok(true))));
//!     Ok(())
//! }
//! ```
//!
//! What the caller has to get right:
//!
//! - **Ship the worker binary** next to the program, see [`Sandbox::new`].
//! - **Leave room for the pool.** A container needs `workers * (memory + stack)` on top of the
//!   service. On cgroup v2 the kubelet kills every process in a container whose cgroup runs out
//!   of memory, so the per-worker limits must trip first.
//! - **Reap only your own children.** Workers are children of the service. Code that calls
//!   `waitpid(-1)` would take their exit statuses. Tokio's `process` module does not.

mod config;
mod error;
mod jq;
mod wire;
mod worker;

use std::{
    fmt, io,
    num::NonZeroU32,
    ops::Not,
    os::{fd::OwnedFd, unix::process::ExitStatusExt},
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use nix::sys::signal::Signal;
use serde::Serialize;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

/// The `main` of the worker binary, `mirrord-jq-worker`, which [`Sandbox`] starts for each worker.
#[doc(hidden)]
pub use self::worker::main as worker_main;
pub use self::{
    config::Config,
    error::{Error, Limit},
};
use self::{
    wire::verdict,
    worker::{CPU_TIME_SIGNAL, MEMORY_SIGNAL, STACK_SIGNAL},
};

/// Most bytes of filter source sent to a worker in one request. A larger batch is split.
const MAX_REQUEST_SOURCES: usize = 1 << 20;

/// The file name of the worker binary.
const WORKER_BINARY: &str = "mirrord-jq-worker";

/// Evaluates jq filters in sandboxed worker processes.
///
/// Cheap to clone; all clones share one pool of workers. When the last clone is dropped, the
/// workers are killed.
#[derive(Clone)]
pub struct Sandbox(Arc<Shared>);

/// A filter that compiles, see [`Sandbox::compile`]. Cheap to clone.
#[derive(Clone)]
pub struct Filter(Arc<str>);

/// An input serialized as JSON, see [`Sandbox::input`]. Cheap to clone.
#[derive(Clone)]
pub struct Input(Arc<[u8]>);

struct Shared {
    config: Config,
    /// The worker binary, `mirrord-jq-worker`.
    binary: PathBuf,
    /// Workers that are alive and not evaluating anything.
    idle: Mutex<Vec<Worker>>,
    /// One permit per worker that may exist.
    permits: Arc<Semaphore>,
    workers_spawned: AtomicU64,
}

struct Worker {
    /// Killed when dropped.
    process: Child,
    stream: BufReader<UnixStream>,
}

impl Sandbox {
    /// Creates the sandbox. Starts no worker: workers are started when an operation needs one.
    ///
    /// The worker binary, `mirrord-jq-worker`, must be next to the program, as the images ship
    /// it, or in the program's runfiles, under `bazel test` and `bazel run`. The call fails when
    /// it is in neither.
    ///
    /// Operations must run within a tokio runtime.
    pub fn new(config: Config) -> io::Result<Self> {
        if config.cpu_time.is_zero() || config.wall_time.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "`cpu_time` and `wall_time` must not be zero",
            ));
        }

        let next_to_program = std::env::current_exe()?.with_file_name(WORKER_BINARY);
        let binary = if next_to_program.is_file() {
            next_to_program
        } else {
            mirrord_runfiles::try_runfile_program(&format!("jaq/{WORKER_BINARY}")).ok_or_else(
                || {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "no jq worker binary at {}, nor in the program's runfiles",
                            next_to_program.display()
                        ),
                    )
                },
            )?
        };

        Ok(Self(Arc::new(Shared {
            binary,
            idle: Mutex::default(),
            permits: Arc::new(Semaphore::new(config.workers.get())),
            workers_spawned: AtomicU64::new(0),
            config,
        })))
    }

    /// Checks that `source` compiles, and returns it as a filter to evaluate.
    ///
    /// Compiling runs in a worker, under the same limits as an evaluation: compiling hostile
    /// source can exhaust the stack just like running it.
    pub async fn compile(&self, source: &str) -> Result<Filter, Error> {
        self.check(source).await?;
        Ok(Filter(source.into()))
    }

    /// Checks that `source` compiles.
    pub async fn check(&self, source: &str) -> Result<(), Error> {
        let limit = self.0.config.max_filter_len;
        if exceeds(source.len(), limit) {
            return Err(Error::FilterTooLarge {
                len: source.len(),
                limit: limit.get(),
            });
        }

        let mut lease = Lease::new(&self.0).await?;
        let request = wire::encode_check(source);
        let stream = &mut lease.worker().stream;
        let exchange = async {
            stream.write_all(&request).await?;
            match stream.read_u8().await? {
                wire::VALID => Ok(Ok(())),
                wire::INVALID => Ok(Err(wire::read_message(stream).await?)),
                _ => Err(io::Error::from(io::ErrorKind::InvalidData)),
            }
        };
        match timeout(self.0.config.wall_time, exchange).await {
            Ok(Ok(result)) => {
                lease.release();
                result.map_err(Error::InvalidFilter)
            }
            Ok(Err(_)) => Err(lease.died(Stopped::ExchangeFailed).await),
            Err(_) => Err(lease.died(Stopped::TimedOut).await),
        }
    }

    /// Serializes `value` for evaluation. An input can be passed to any number of evaluations,
    /// concurrent ones included. It is read by filters as its JSON serialization.
    pub fn input_renamed<T: Serialize + ?Sized>(&self, value: &T) -> Result<Input, Error> {
        let limit = self.0.config.max_input_len;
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
    ///
    /// Dropping the returned future kills the worker it runs on.
    pub async fn evaluate(&self, filter: &Filter, input: &Input) -> Result<bool, Error> {
        self.evaluate_many(&[filter], input)
            .await
            .pop()
            .unwrap_or_else(|| {
                Err(Error::Unavailable(Arc::new(
                    io::ErrorKind::InvalidData.into(),
                )))
            })
    }

    /// Runs every filter on `input`, and reports each one's verdict as
    /// [`evaluate`](Self::evaluate) does, in the same order.
    ///
    /// The filters run one after another in one worker, which parses the input once for all of
    /// them. Each has its own CPU-time and wall-clock limits. A filter that kills its worker gets
    /// the error, and the filters after it go on on another worker.
    pub async fn evaluate_many(
        &self,
        filters: &[&Filter],
        input: &Input,
    ) -> Vec<Result<bool, Error>> {
        // An input made by another sandbox, with a larger limit.
        let limit = self.0.config.max_input_len;
        if exceeds(input.0.len(), limit) {
            return filters
                .iter()
                .map(|_| Err(Error::InputTooLarge { limit: limit.get() }))
                .collect();
        }

        // A filter compiled by another sandbox, with a larger limit. A worker of this sandbox
        // fails to read the request it is in, and with it every other filter of that request.
        let max_filter_len = self.0.config.max_filter_len;
        let too_large = |filter: &&Filter| exceeds(filter.0.len(), max_filter_len);

        let mut results = Vec::with_capacity(filters.len());
        while let Some(rest) = filters.get(results.len()..)
            && let Some(first) = rest.first()
        {
            if too_large(first) {
                results.push(Err(Error::FilterTooLarge {
                    len: first.0.len(),
                    limit: max_filter_len.get(),
                }));
                continue;
            }

            // As many filters as fit in one request, and at least one.
            let mut bytes = 0;
            let count = rest
                .iter()
                .take(wire::MAX_FILTERS)
                .take_while(|filter| {
                    bytes += filter.0.len();
                    bytes <= MAX_REQUEST_SOURCES && too_large(filter).not()
                })
                .count()
                .max(1);
            self.evaluate_some(rest.get(..count).unwrap_or_default(), input, &mut results)
                .await;
        }
        results
    }

    /// Runs `filters` on one worker, and pushes the results of the ones it got to, at least the
    /// first one, to `results`.
    async fn evaluate_some(
        &self,
        filters: &[&Filter],
        input: &Input,
        results: &mut Vec<Result<bool, Error>>,
    ) {
        let all = |results: &mut Vec<_>, error: Error| {
            results.extend(filters.iter().map(|_| Err(error.clone())));
        };
        let mut lease = match Lease::new(&self.0).await {
            Ok(lease) => lease,
            Err(error) => return all(results, error),
        };
        let wall_time = self.0.config.wall_time;
        let request = wire::encode_evaluate(&input.0, filters.iter().map(|filter| &*filter.0));
        let stream = &mut lease.worker().stream;

        // The wall clock restarts with every reply byte: each one means the worker made progress.
        let exchange = async {
            stream.write_all(&request).await?;
            stream.read_u8().await
        };
        match timeout(wall_time, exchange).await {
            Ok(Ok(wire::INPUT_OK)) => {}
            Ok(Ok(wire::INPUT_INVALID)) => {
                lease.release();
                return all(
                    results,
                    Error::InvalidInput("the input is not valid JSON".into()),
                );
            }
            // The input killed the worker, so it would kill it for every filter.
            Ok(_) => return all(results, lease.died(Stopped::ExchangeFailed).await),
            Err(_) => return all(results, lease.died(Stopped::TimedOut).await),
        }

        for _ in filters {
            let stream = &mut lease.worker().stream;
            let result = match timeout(wall_time, stream.read_u8()).await {
                Ok(Ok(verdict::TRUE)) => Ok(true),
                Ok(Ok(verdict::FALSE)) => Ok(false),
                Ok(Ok(verdict::INVALID_FILTER)) => Err(Error::InvalidFilter(
                    "the worker could not compile the filter".to_owned(),
                )),
                Ok(_) => return results.push(Err(lease.died(Stopped::ExchangeFailed).await)),
                Err(_) => return results.push(Err(lease.died(Stopped::TimedOut).await)),
            };
            results.push(result);
        }
        lease.release();
    }

    /// How many workers have been started so far. For tests, which tell from it whether a filter
    /// cost a worker: each one beyond the pool size replaced a worker that was killed.
    #[doc(hidden)]
    pub fn workers_spawned(&self) -> u64 {
        self.0.workers_spawned.load(Ordering::Relaxed)
    }
}

/// A permit, and the worker it lets an operation use.
///
/// An operation either gives the worker back with [`Lease::release`] or reports it dead with
/// [`Lease::died`]. Dropped with the worker still in it, because the caller stopped waiting in
/// the middle of an exchange, it kills the worker.
struct Lease {
    shared: Arc<Shared>,
    worker: Option<Worker>,
    permit: Option<OwnedSemaphorePermit>,
}

impl Lease {
    async fn new(shared: &Arc<Shared>) -> Result<Self, Error> {
        let permit = shared
            .permits
            .clone()
            .acquire_owned()
            .await
            // The semaphore is never closed.
            .expect("the worker semaphore is closed");
        let worker = loop {
            let idle = shared.idle().pop();
            let Some(mut worker) = idle else {
                break shared.spawn().await?;
            };
            // Otherwise killed while idle, by something outside the sandbox such as the kernel's
            // out-of-memory killer, and reaped by the check.
            if let Ok(None) = worker.process.try_wait() {
                break worker;
            }
        };
        Ok(Self {
            shared: shared.clone(),
            worker: Some(worker),
            permit: Some(permit),
        })
    }

    fn worker(&mut self) -> &mut Worker {
        match &mut self.worker {
            Some(worker) => worker,
            None => unreachable!("a lease holds its worker until it is released"),
        }
    }

    /// Gives the worker back to the pool.
    fn release(mut self) {
        if let Some(worker) = self.worker.take() {
            self.shared.idle().push(worker);
        }
    }

    /// Kills the worker if it is still running, reaps it, and turns the way it ended into the
    /// error of the operation that was running on it.
    async fn died(mut self, stopped: Stopped) -> Error {
        let Some(mut worker) = self.worker.take() else {
            unreachable!("a lease holds its worker until it is released");
        };
        if let Err(error) = worker.process.start_kill() {
            return Error::Unavailable(error.into());
        }
        match worker.process.wait().await {
            Ok(status) => error_for(status, stopped),
            Err(error) => Error::Unavailable(error.into()),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            return;
        };
        let _ = worker.process.start_kill();
        let permit = self.permit.take();
        match Handle::try_current() {
            // The permit is held until the worker is reaped, so that the pool never has more
            // processes than its size.
            Ok(runtime) => {
                runtime.spawn(async move {
                    let _ = worker.process.wait().await;
                    drop(permit);
                });
            }
            // Tokio reaps a dropped child in the background.
            Err(_) => drop(worker),
        }
    }
}

/// Why the service stopped waiting on a worker, which [`Lease::died`] then kills.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopped {
    /// The worker took longer than the wall-clock limit.
    TimedOut,
    /// Writing to the worker or reading from it failed, or the worker answered something the
    /// service does not expect.
    ExchangeFailed,
}

/// What a worker's end says about the operation that was running on it.
fn error_for(status: ExitStatus, stopped: Stopped) -> Error {
    if let Some(code) = status.code() {
        return Error::WorkerDied(format!("exited with code {code}"));
    }
    match status.signal().map(Signal::try_from) {
        Some(Ok(CPU_TIME_SIGNAL)) => Error::LimitExceeded(Limit::CpuTime),
        Some(Ok(MEMORY_SIGNAL)) => Error::LimitExceeded(Limit::Memory),
        Some(Ok(STACK_SIGNAL)) => Error::LimitExceeded(Limit::Stack),
        // The worker was still running when it was killed for taking too long.
        Some(Ok(Signal::SIGKILL)) if stopped == Stopped::TimedOut => {
            Error::LimitExceeded(Limit::WallTime)
        }
        // Includes a `SIGKILL` nobody here sent, such as the kernel's out-of-memory killer.
        Some(Ok(signal)) => Error::WorkerDied(format!("killed by {signal}")),
        _ => Error::WorkerDied(format!("ended with {status}")),
    }
}

impl Shared {
    fn idle(&self) -> MutexGuard<'_, Vec<Worker>> {
        // Nothing that can panic runs while these locks are held, and what they guard stays
        // valid regardless.
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a worker and sends it its config.
    ///
    /// The worker's end of its socket is its standard input. Its output streams are discarded, so
    /// nothing a worker prints reaches the service's logs, and it gets none of the service's
    /// environment.
    async fn spawn(&self) -> Result<Worker, Error> {
        let unavailable = |error| Error::Unavailable(Arc::new(error));
        let (stream, worker_end) = std::os::unix::net::UnixStream::pair().map_err(unavailable)?;
        // The command, and with it the service's copy of the worker's end, is dropped at the end
        // of the statement. Otherwise neither side would see the other one close.
        #[expect(
            clippy::disallowed_methods,
            reason = "Linux-only, the Windows lookup in `mirrord_command` never applies"
        )]
        let process = Command::new(&self.binary)
            .env_clear()
            .stdin(OwnedFd::from(worker_end))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(unavailable)?;

        self.workers_spawned.fetch_add(1, Ordering::Relaxed);

        // On failure, dropping `process` kills the worker.
        let mut stream = stream
            .set_nonblocking(true)
            .and_then(|()| UnixStream::from_std(stream))
            .map_err(unavailable)?;

        stream
            .write_all(&wire::encode_config(&self.config))
            .await
            .map_err(unavailable)?;

        Ok(Worker {
            process,
            stream: BufReader::new(stream),
        })
    }
}

/// Whether `len` is over `limit`.
fn exceeds(len: usize, limit: NonZeroU32) -> bool {
    usize::try_from(limit.get()).is_ok_and(|limit| len > limit)
}

impl fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sandbox")
            .field("config", &self.0.config)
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
