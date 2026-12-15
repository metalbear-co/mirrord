//! The sandbox against hostile filters, hostile input and process failures.
//!
//! Several tests count the sandbox's workers among the children of the test's process, which only
//! works with one test per process, as nextest runs them.

use std::{
    fs,
    future::Future,
    num::{NonZeroU32, NonZeroUsize},
    ops::Not,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use mirrord_jaq::sandbox::{
    Config, Error, Filter,
    Limit::{self, CpuTime, Memory, Stack},
    Sandbox,
};
use nix::{
    sys::{
        resource::{Resource, setrlimit},
        signal::{Signal, kill},
    },
    unistd::Pid,
};
use serde_json::{Value, json};

const WORKERS: NonZeroUsize = NonZeroUsize::new(3).unwrap();
const BENIGN: &str = r#".priority == "high""#;
const RUNAWAY: &str = "def f: f; f";

fn config() -> Config {
    Config {
        workers: WORKERS,
        cpu_time: Duration::from_millis(300),
        wall_time: Duration::from_secs(2),
        // Room for the nested filter of `hostile_filters`, which has to reach the compiler.
        max_filter_len: NonZeroU32::new(16 << 10).expect("non-zero constant"),
        ..Config::default()
    }
}

fn new_sandbox() -> Sandbox {
    Sandbox::new(config()).expect("failed to create the sandbox")
}

fn message() -> Value {
    json!({"priority": "high", "tenant": "acme"})
}

/// Compiles, encodes and evaluates in one go, as the tests mostly need.
trait EvaluateOnce {
    fn eval(&self, filter: &str, input: &Value)
    -> impl Future<Output = Result<bool, Error>> + Send;
}

impl EvaluateOnce for Sandbox {
    fn eval(
        &self,
        filter: &str,
        input: &Value,
    ) -> impl Future<Output = Result<bool, Error>> + Send {
        let input = self.input(input);
        async move {
            let filter = self.compile(filter).await?;
            self.evaluate(&filter, &input?).await
        }
    }
}

/// `(pid, state)` of every process whose parent is `parent`, from `/proc`.
fn children_of(parent: Pid) -> Vec<(Pid, char)> {
    let mut children = Vec::new();
    for entry in fs::read_dir("/proc")
        .expect("failed to read /proc")
        .flatten()
    {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        // `pid (command) state ppid ...`, where the command may itself contain parentheses.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next().and_then(|state| state.chars().next());
        let ppid = fields.next().and_then(|ppid| ppid.parse::<i32>().ok());
        if let (Some(state), Some(ppid)) = (state, ppid)
            && ppid == parent.as_raw()
        {
            children.push((Pid::from_raw(pid), state));
        }
    }
    children
}

/// The workers of the test's sandboxes, which are the only children of its process.
fn workers() -> Vec<(Pid, char)> {
    children_of(Pid::this())
}

/// Whether the process is gone, or dead and only waiting to be reaped.
fn is_dead(pid: Pid) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        Err(_) => true,
    }
}

async fn assert_healthy(sandbox: &Sandbox) {
    let verdict = sandbox.eval(BENIGN, &message()).await;
    assert!(
        matches!(verdict, Ok(true)),
        "the sandbox must keep answering, got {verdict:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verdicts() {
    let sandbox = &new_sandbox();
    let input = message();
    for (filter, expected) in [
        (BENIGN, true),
        (r#".priority == "low""#, false),
        (r#".priority == "high" and (.tenant | test("^ac"))"#, true),
        // No boolean output at all.
        (".tenant", false),
        ("empty", false),
        // The first boolean decides, whatever values come before or after it.
        (r#"1, "x", true, false"#, true),
        // An error before the first boolean ends the filter with no match, as in jq, even when a
        // boolean would follow it. `?` on the failing step skips its error.
        (r#"(.tenant | .[0]), true"#, false),
        (r#"(.tenant | .[0]?), true"#, true),
        (r#".tenant | .[0]"#, false),
        // A boolean before the error still decides.
        (r#"true, error("x")"#, true),
        // jaq's `fromjson` raises the same error forever on a string that is not JSON, so this
        // reaches the CPU time limit unless the first error ends the filter.
        (r#".tenant | fromjson | true"#, false),
    ] {
        let verdict = sandbox.eval(filter, &input).await;
        assert!(
            matches!(verdict, Ok(v) if v == expected),
            "`{filter}` should give {expected}, got {verdict:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_filters() {
    let sandbox = &new_sandbox();
    sandbox.check(BENIGN).await.unwrap();
    sandbox.check(".[] | select(.snow > 25)").await.unwrap();

    for filter in ["", "snow", ".a |", "idk | whatever"] {
        let checked = sandbox.check(filter).await;
        assert!(
            matches!(&checked, Err(Error::InvalidFilter(message)) if !message.is_empty()),
            "`{filter}` should not compile, got {checked:?}"
        );
        let evaluated = sandbox.eval(filter, &message()).await;
        assert!(
            matches!(evaluated, Err(Error::InvalidFilter(_))),
            "`{filter}` should not evaluate, got {evaluated:?}"
        );
    }

    let undefined = sandbox.check("no_such_filter").await;
    assert!(
        matches!(&undefined, Err(Error::InvalidFilter(message)) if message.contains("no_such_filter")),
        "the error should name the undefined filter, got {undefined:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn size_limits() {
    let sandbox = &new_sandbox();
    let limits = config();

    let filter = format!(
        r#". == "{}""#,
        "a".repeat(limits.max_filter_len.get() as usize)
    );
    let result = sandbox.eval(&filter, &message()).await;
    assert!(
        matches!(result, Err(Error::FilterTooLarge { .. })),
        "{result:?}"
    );
    let result = sandbox.check(&filter).await;
    assert!(
        matches!(result, Err(Error::FilterTooLarge { .. })),
        "{result:?}"
    );

    let input = json!("a".repeat(limits.max_input_len.get() as usize));
    let result = sandbox.input(&input);
    assert!(
        matches!(result, Err(Error::InputTooLarge { .. })),
        "{result:?}"
    );

    let result = sandbox.input(&std::collections::HashMap::from([((1, 2), 3)]));
    assert!(matches!(result, Err(Error::InvalidInput(_))), "{result:?}");

    let mut deep = json!(1);
    for _ in 0..1000 {
        deep = json!([deep]);
    }
    let verdict = sandbox.eval(".[0][0] | type == \"array\"", &deep).await;
    assert!(matches!(verdict, Ok(true)), "{verdict:?}");
}

/// Several filters on one input, in one round trip, with a runaway one in the middle: the
/// verdicts on both sides of it stand, and only it gets the error.
#[tokio::test(flavor = "multi_thread")]
async fn batches() {
    let sandbox = &new_sandbox();
    let input = sandbox.input(&message()).unwrap();
    let mut filters = Vec::new();
    for source in [
        BENIGN,
        r#".priority == "low""#,
        RUNAWAY,
        r#".tenant | startswith("ac")"#,
        "[range(1e12)] | length > 0",
        ".tenant",
    ] {
        filters.push(sandbox.compile(source).await.unwrap());
    }
    let refs: Vec<&Filter> = filters.iter().collect();

    let spawned = sandbox.workers_spawned();
    let results = sandbox.evaluate_many(&refs, &input).await;
    let shown = format!("{results:?}");
    let Ok([low_true, low_false, runaway, prefix, memory, no_bool]) = <[_; 6]>::try_from(results)
    else {
        panic!("one result per filter: {shown}");
    };
    assert!(matches!(low_true, Ok(true)), "{shown}");
    assert!(matches!(low_false, Ok(false)), "{shown}");
    assert!(
        matches!(runaway, Err(Error::LimitExceeded(Limit::CpuTime))),
        "{shown}"
    );
    assert!(matches!(prefix, Ok(true)), "{shown}");
    assert!(
        matches!(
            memory,
            Err(Error::LimitExceeded(Limit::Memory | Limit::CpuTime))
        ),
        "{shown}"
    );
    assert!(matches!(no_bool, Ok(false)), "{shown}");
    assert!(sandbox.workers_spawned() <= spawned + 2);

    // A large batch, the same filter many times over, and an empty one.
    let benign = sandbox.compile(BENIGN).await.unwrap();
    let many = vec![&benign; 10_000];
    let results = sandbox.evaluate_many(&many, &input).await;
    assert_eq!(results.len(), many.len());
    assert!(results.iter().all(|result| matches!(result, Ok(true))));
    assert!(sandbox.evaluate_many(&[], &input).await.is_empty());
}

/// Inputs straight from Rust types, reused across evaluations and filters.
#[tokio::test(flavor = "multi_thread")]
async fn typed_inputs() {
    #[derive(serde::Serialize)]
    struct Message<'a> {
        priority: &'a str,
        attempts: u32,
        headers: std::collections::BTreeMap<&'a str, &'a str>,
        kind: Kind,
    }
    #[derive(serde::Serialize)]
    enum Kind {
        Order { id: u64 },
    }

    let sandbox = &new_sandbox();

    let message = Message {
        priority: "high",
        attempts: 3,
        headers: [("x-user", "michal")].into(),
        kind: Kind::Order { id: 7 },
    };
    let input = sandbox.input(&message).unwrap();
    for (source, expected) in [
        (BENIGN, true),
        (".attempts > 2", true),
        (r#".headers["x-user"] == "michal""#, true),
        (".kind.Order.id == 7", true),
        (".kind | keys == [\"Order\"]", true),
        (".missing == null", true),
    ] {
        let filter = sandbox.compile(source).await.unwrap();
        let verdict = sandbox.evaluate(&filter, &input).await;
        assert!(
            matches!(verdict, Ok(v) if v == expected),
            "`{source}` gave {verdict:?}"
        );
    }

    // One input, many concurrent evaluations of one filter.
    let filter = sandbox.compile(".attempts == 3").await.unwrap();
    let evaluations = (0..100).map(|_| {
        let (sandbox, filter, input) = (sandbox.clone(), filter.clone(), input.clone());
        tokio::spawn(async move { sandbox.evaluate(&filter, &input).await })
    });
    for evaluation in evaluations.collect::<Vec<_>>() {
        assert!(matches!(evaluation.await.unwrap(), Ok(true)));
    }
}

/// A batch with more source than one request carries: it is split across requests.
#[tokio::test(flavor = "multi_thread")]
async fn batch_split_across_requests() {
    let sandbox = &new_sandbox();
    let input = sandbox.input(&message()).unwrap();
    let filters = futures_join((0..1500).map(|i| {
        let sandbox = sandbox.clone();
        async move {
            let padding = "x".repeat(1000);
            sandbox
                .compile(&format!(r#".priority == "high" and "{padding}" != "{i}""#))
                .await
                .unwrap()
        }
    }))
    .await;
    let refs: Vec<&Filter> = filters.iter().collect();
    for _ in 0..2 {
        let results = sandbox.evaluate_many(&refs, &input).await;
        let wrong: Vec<_> = results
            .iter()
            .enumerate()
            .filter(|(_, result)| !matches!(result, Ok(true)))
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}

/// Runs the futures concurrently, each in a task of its own.
async fn futures_join<T: Send + 'static>(
    futures: impl Iterator<Item = impl Future<Output = T> + Send + 'static>,
) -> Vec<T> {
    let tasks: Vec<_> = futures.map(tokio::spawn).collect();
    let mut outputs = Vec::new();
    for task in tasks {
        outputs.push(task.await.expect("spawned test task panicked"));
    }
    outputs
}

/// Filters and inputs from one sandbox used with another.
#[tokio::test(flavor = "multi_thread")]
async fn foreign_handles() {
    let sandbox = &new_sandbox();
    let other = &new_sandbox();
    let filter = sandbox.compile(BENIGN).await.unwrap();
    let input = sandbox.input(&message()).unwrap();
    assert!(matches!(other.evaluate(&filter, &input).await, Ok(true)));
}

/// Filters that, evaluated in-process, would hang a thread forever, exhaust the process's memory,
/// or abort the process.
#[tokio::test(flavor = "multi_thread")]
async fn hostile_filters() {
    let sandbox = &new_sandbox();
    // 7,000 nested parentheses: overflows the stack in the compiler, before anything runs.
    let nested = format!("{}1{}", "(".repeat(7000), ")".repeat(7000));
    let cases: &[(&str, &[Limit])] = &[
        (RUNAWAY, &[CpuTime]),
        ("last(range(1e18))", &[CpuTime]),
        ("def f: 1 + f; f", &[Stack]),
        (
            r#"reduce range(60) as $i ("aaaaaaaa"; . + .) | length > 0"#,
            &[Memory],
        ),
        (r#""a" * 1000000000 | length > 0"#, &[Memory]),
        // These grow slowly enough that an unoptimized build can run out of CPU time first.
        ("[range(1e12)] | length > 0", &[Memory, CpuTime]),
        (
            r#"[repeat("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")] | length > 0"#,
            &[Memory, CpuTime],
        ),
        // Builds a value nested deeper than the stack can handle. Building it may already run
        // out of something else.
        (
            "reduce range(3000000) as $i (0; [.]) | false",
            &[Memory, Stack, CpuTime],
        ),
        (
            "reduce range(200000) as $i (0; [.]) | tojson | length > 0",
            &[Memory, Stack, CpuTime],
        ),
        (&nested, &[Stack]),
    ];

    for (filter, expected) in cases {
        let shown: String = filter.chars().take(60).collect();
        let started = Instant::now();
        let result = sandbox.eval(filter, &message()).await;
        assert!(
            matches!(&result, Err(Error::LimitExceeded(limit)) if expected.contains(limit)),
            "`{shown}` should exceed one of {expected:?}, got {result:?}"
        );
        println!("    {:>6.0?}  {result:?}  {shown}", started.elapsed());
        assert_healthy(sandbox).await;
    }

    let checked = sandbox.check(&nested).await;
    assert!(
        matches!(checked, Err(Error::LimitExceeded(Stack))),
        "checking a filter is sandboxed like running it, got {checked:?}"
    );
}

/// Builtins that reach outside the evaluation.
#[tokio::test(flavor = "multi_thread")]
async fn ambient_builtins() {
    let sandbox = &new_sandbox();
    assert_healthy(sandbox).await;
    let spawned = sandbox.workers_spawned();

    // Refused like they are outside the sandbox.
    for filter in [
        "env | length == 0",
        "halt, true",
        r#""bye" | halt_error(3)"#,
    ] {
        let verdict = sandbox.eval(filter, &message()).await;
        assert!(
            matches!(verdict, Err(Error::InvalidFilter(_))),
            "`{filter}` should not compile, got {verdict:?}"
        );
    }

    // Time and output builtins keep working as jq defines them.
    for filter in [
        "now > 0",
        "(now | localtime | mktime) > 0",
        r#"("to stderr" | stderr | debug) == "to stderr""#,
        "[inputs] == []",
    ] {
        let verdict = sandbox.eval(filter, &message()).await;
        assert!(matches!(verdict, Ok(true)), "`{filter}` gave {verdict:?}");
    }

    assert_eq!(
        sandbox.workers_spawned(),
        spawned,
        "none of these may cost a worker"
    );
}

/// A harmless filter and a message built to overflow the stack of whoever parses it.
#[tokio::test(flavor = "multi_thread")]
async fn hostile_input() {
    let sandbox = &new_sandbox();
    let payload = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
    let input = json!({ "payload": payload });
    let filter = r#".payload | fromjson | .priority == "high""#;

    let result = sandbox.eval(filter, &input).await;
    assert!(
        matches!(result, Err(Error::LimitExceeded(Limit::Stack))),
        "{result:?}"
    );

    let input = json!({ "payload": r#"{"priority": "high"}"# });
    let verdict = sandbox.eval(filter, &input).await;
    assert!(matches!(verdict, Ok(true)), "{verdict:?}");

    // The same, as the input itself: parsing it kills the worker before any filter runs, so
    // every filter of the batch gets the error.
    let raw = serde_json::value::RawValue::from_string(payload).unwrap();
    let input = sandbox.input(&raw).unwrap();
    let benign = sandbox.compile(BENIGN).await.unwrap();
    let always = sandbox.compile("true").await.unwrap();
    let results = sandbox.evaluate_many(&[&benign, &always], &input).await;
    assert!(
        results
            .iter()
            .all(|result| matches!(result, Err(Error::LimitExceeded(Limit::Stack)))),
        "{results:?}"
    );
    assert_healthy(sandbox).await;
}

/// Hostile and ordinary evaluations side by side: the ordinary ones must all get their verdict,
/// and the pool must never grow past its size.
#[tokio::test(flavor = "multi_thread")]
async fn concurrency() {
    let sandbox = &new_sandbox();
    let evaluations = (0..200).map(|i| {
        let sandbox = sandbox.clone();
        tokio::spawn(async move {
            if i % 20 == 0 {
                let result = sandbox.eval(RUNAWAY, &message()).await;
                assert!(
                    matches!(result, Err(Error::LimitExceeded(Limit::CpuTime))),
                    "{result:?}"
                );
            } else {
                let expected = i % 2 == 0;
                let input = json!({"priority": if expected { "high" } else { "low" }});
                let verdict = sandbox.eval(BENIGN, &input).await;
                assert!(matches!(verdict, Ok(v) if v == expected), "{verdict:?}");
            }
            let workers = workers().len();
            assert!(workers <= WORKERS.get(), "{workers} workers exist at once");
        })
    });
    for evaluation in evaluations.collect::<Vec<_>>() {
        evaluation.await.unwrap();
    }
}

/// A caller that gives up must not cost the pool a worker or leave one in a broken state.
#[tokio::test(flavor = "multi_thread")]
async fn cancellation() {
    let sandbox = &new_sandbox();
    let input = message();
    for _ in 0..WORKERS.get() * 2 {
        let abandoned =
            tokio::time::timeout(Duration::from_millis(20), sandbox.eval(RUNAWAY, &input));
        assert!(abandoned.await.is_err(), "the caller gives up first");
    }

    // More evaluations than workers, started while abandoned ones may still be running.
    let evaluations = (0..WORKERS.get() * 3).map(|_| {
        let sandbox = sandbox.clone();
        tokio::spawn(async move { assert_healthy(&sandbox).await })
    });
    for evaluation in evaluations.collect::<Vec<_>>() {
        evaluation.await.unwrap();
    }
    let workers = workers().len();
    assert!(workers <= WORKERS.get(), "{workers} workers exist at once");
}

/// A worker that does not answer and does not burn CPU either is caught by the wall clock.
#[tokio::test(flavor = "multi_thread")]
async fn wall_clock() {
    let sandbox = &new_sandbox();
    assert_healthy(sandbox).await;
    let workers = workers();
    assert!(!workers.is_empty());
    for (pid, _) in &workers {
        kill(*pid, Signal::SIGSTOP).unwrap();
    }

    let started = Instant::now();
    let result = sandbox.eval(BENIGN, &message()).await;
    assert!(
        matches!(result, Err(Error::LimitExceeded(Limit::WallTime))),
        "{result:?}"
    );
    assert!(started.elapsed() >= config().wall_time);

    for (pid, _) in &workers {
        // One of them has been killed and reaped by now.
        let _ = kill(*pid, Signal::SIGCONT);
    }
    assert_healthy(sandbox).await;
}

/// Workers killed from outside while idle, as the kernel's out-of-memory killer could do, are
/// replaced without failing the evaluation that finds them dead.
#[tokio::test(flavor = "multi_thread")]
async fn idle_workers_killed() {
    let sandbox = &new_sandbox();
    let evaluations = (0..WORKERS.get()).map(|_| {
        let sandbox = sandbox.clone();
        tokio::spawn(async move { assert_healthy(&sandbox).await })
    });
    for evaluation in evaluations.collect::<Vec<_>>() {
        evaluation.await.unwrap();
    }

    let workers = workers();
    assert!(!workers.is_empty());
    for (pid, _) in &workers {
        kill(*pid, Signal::SIGKILL).unwrap();
    }
    while !workers.iter().all(|(pid, _)| is_dead(*pid)) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    for _ in 0..WORKERS.get() * 2 {
        assert_healthy(sandbox).await;
    }
}

/// The CPU-time limit measures the filter, not the host: with every core oversubscribed, ordinary
/// filters still pass (each one compiled from scratch), and a runaway one is still stopped by
/// its CPU time rather than by the wall clock.
#[tokio::test(flavor = "multi_thread")]
async fn starved_host() {
    // A wall clock that never gets in the way.
    let sandbox = &Sandbox::new(Config {
        cpu_time: Duration::from_millis(200),
        wall_time: Duration::from_secs(120),
        ..config()
    })
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let cores = thread::available_parallelism().map_or(4, usize::from);
    let spinners = (0..cores * 4)
        .map(|_| {
            let stop = stop.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            })
        })
        .collect::<Vec<_>>();

    let input = message();
    for i in 0..150 {
        let filter = format!(r#".priority == "high" and {i} == {i}"#);
        let verdict = sandbox.eval(&filter, &input).await;
        assert!(
            matches!(verdict, Ok(true)),
            "evaluation {i} on a starved host gave {verdict:?}"
        );
    }
    let result = sandbox.eval(RUNAWAY, &input).await;
    assert!(
        matches!(result, Err(Error::LimitExceeded(Limit::CpuTime))),
        "{result:?}"
    );

    stop.store(true, Ordering::Relaxed);
    for spinner in spinners {
        spinner.join().unwrap();
    }
}

/// Set for this binary run again by [`workers_die_with_the_service`], to play the service.
const PLAY_DYING_SERVICE: &str = "MIRRORD_JAQ_TEST_PLAY_DYING_SERVICE";

/// A service that dies abruptly, with one worker idle and another deep in a runaway filter.
/// Prints the workers' pids first. Does nothing unless [`workers_die_with_the_service`] runs it.
#[tokio::test(flavor = "multi_thread")]
async fn dying_service() {
    if std::env::var_os(PLAY_DYING_SERVICE).is_none() {
        return;
    }
    let sandbox = new_sandbox();
    futures_join((0..2).map(|_| {
        let sandbox = sandbox.clone();
        async move { assert_healthy(&sandbox).await }
    }))
    .await;
    tokio::spawn(async move { sandbox.eval(RUNAWAY, &message()).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let workers = workers();
    assert!(workers.iter().any(|(_, state)| *state == 'R'));
    let pids = workers.iter().map(|(pid, _)| pid.to_string());
    println!("workers: {}", pids.collect::<Vec<_>>().join(" "));
    // The abort would otherwise leave a core dump of this process wherever the tests run.
    setrlimit(Resource::RLIMIT_CORE, 0, 0).unwrap();
    // No destructors: nothing closes the workers' sockets or kills them but the process's end.
    std::process::abort()
}

/// Workers outlive their service only briefly: an idle one sees its socket close, and a busy one
/// runs into its CPU time.
#[test]
fn workers_die_with_the_service() {
    #[expect(
        clippy::disallowed_methods,
        reason = "absolute path on Linux; Windows bare-name resolution ban does not apply"
    )]
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["linux::dying_service", "--exact", "--nocapture"])
        .env(PLAY_DYING_SERVICE, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let pids = stdout
        .lines()
        .find_map(|line| line.strip_prefix("workers: "))
        .unwrap_or_default()
        .split_whitespace()
        .map(|pid| Pid::from_raw(pid.parse().unwrap()))
        .collect::<Vec<_>>();
    assert!(
        pids.len() >= 2,
        "expected an idle and a busy worker, got {pids:?}; stdout: {stdout}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while pids.iter().all(|pid| is_dead(*pid)).not() {
        assert!(
            Instant::now() < deadline,
            "workers must not outlive the service: {pids:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Dropping the sandbox kills its workers, and tokio reaps them.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_leaves_no_process() {
    let sandbox = new_sandbox();
    futures_join((0..WORKERS.get()).map(|_| {
        let sandbox = sandbox.clone();
        async move { assert_healthy(&sandbox).await }
    }))
    .await;
    assert!(workers().is_empty().not());

    drop(sandbox);
    let deadline = Instant::now() + Duration::from_secs(5);
    while workers().is_empty().not() {
        assert!(
            Instant::now() < deadline,
            "processes left behind: {:?}",
            workers()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
