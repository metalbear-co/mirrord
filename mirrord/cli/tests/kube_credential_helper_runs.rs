//! With `experimental.share_kube_credentials`, a `mirrord up` or `mirrord exec` run runs the
//! kubeconfig's exec credential helper once, and its other mirrord processes get the token
//! through mirrord's shim instead of running the helper again.
//!
//! Each test runs the real CLI against a fake API server on a loopback port, with a fake helper
//! that logs which mirrord process ran it (`testdata/kube-credentials/fake_helper.*`). The fake
//! refuses the agents' Jobs once every session has asked for one, so each session fails there,
//! after every process that needs a token has built its kube client.

// The fixtures are JSON the test fills in through `serde_json::Value`'s indexing; a fixture that
// lost a field fails the test where it panics.
#![allow(clippy::indexing_slicing)]

use std::{
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{SecondsFormat, TimeDelta, Utc};
use mirrord_command::resolve_tokio_command;
use mirrord_config::{LayerConfig, config::ConfigContext};
use mirrord_kube::{api::kubernetes::create_kube_config, shared_credentials::config_hash};
use rstest::rstest;
use serde_json::Value;
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    process::Command,
    sync::watch,
    time::{Instant, sleep, timeout},
};

/// The file `name` in `tests/testdata/kube-credentials`, from the test's runfiles.
fn testdata(name: &str) -> PathBuf {
    mirrord_runfiles::runfile(&format!("cli/tests/testdata/kube-credentials/{name}"))
}

/// How far ahead of its expiry the CLI refreshes a shared token.
const REFRESH_AHEAD: TimeDelta = TimeDelta::minutes(10);

/// How long a whole `mirrord` run may take.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// What the fake cluster saw of one request.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    authorization: Option<String>,
}

impl Seen {
    /// An agent's Job, which a session asks for once it has its kube client.
    fn is_agent_job(&self) -> bool {
        self.path.ends_with("/jobs")
    }
}

/// When the fake cluster refuses the sessions' requests for their agents' Jobs.
///
/// `mirrord up` stops every service once one session fails, so the requests are held until all
/// the services have sent theirs: each has then built its kube client.
#[derive(Clone, Copy)]
enum AgentJobs {
    /// Once this many have come in.
    RefusedOnceAllAsked(usize),
    /// Once the test releases them, so the run stays up until then.
    HeldUntilReleased,
}

/// A fake Kubernetes API server: it serves `/version`, refuses everything else, and records
/// every request.
struct FakeCluster {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    release: watch::Sender<bool>,
    server: tokio::task::JoinHandle<()>,
}

impl FakeCluster {
    async fn start(agent_jobs: AgentJobs) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback port for the fake cluster");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("the fake cluster's address")
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (release, released) = watch::channel(false);
        let (asked, asked_so_far) = watch::channel(0_usize);

        let recorded = seen.clone();
        let router = Router::new().fallback(move |request: Request| {
            let recorded = recorded.clone();
            let mut released = released.clone();
            let mut asked_so_far = asked_so_far.clone();
            let asked = asked.clone();
            async move {
                let request = Seen {
                    path: request.uri().path().to_owned(),
                    authorization: request
                        .headers()
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned),
                };
                recorded
                    .lock()
                    .expect("the request log")
                    .push(request.clone());

                if request.path == "/version" {
                    return json_response(StatusCode::OK, "version.json");
                }
                // The senders live as long as the server.
                if request.is_agent_job() {
                    asked.send_modify(|count| *count += 1);
                    match agent_jobs {
                        AgentJobs::RefusedOnceAllAsked(all) => {
                            let _ = asked_so_far.wait_for(|count| *count >= all).await;
                        }
                        AgentJobs::HeldUntilReleased => {
                            let _ = released.wait_for(|released| *released).await;
                        }
                    }
                }
                json_response(StatusCode::NOT_FOUND, "not-found.json")
            }
        });
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("the fake cluster serves")
        });

        Self {
            url,
            seen,
            release,
            server,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the request log").clone()
    }

    /// Lets the held agent Jobs through, to be refused.
    fn release(&self) {
        self.release.send_replace(true);
    }
}

impl Drop for FakeCluster {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn json_response(status: StatusCode, file: &str) -> Response {
    let body = std::fs::read_to_string(testdata(file)).expect("the testdata reads");
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

/// The machine a test's runs share: a home folder, where `~/.mirrord` is, and a kubeconfig whose
/// users run the fake helper. Each run is told apart by its tag: the fake helper logs to and
/// answers from files named after it.
struct Machine {
    home: TempDir,
    kubeconfig: PathBuf,
}

impl Machine {
    fn new(cluster: &FakeCluster) -> Self {
        let home = tempfile::tempdir().expect("a temp home folder");
        let kubeconfig = write_kubeconfig(home.path(), cluster, "default");
        Self { home, kubeconfig }
    }

    /// Another kubeconfig of this machine whose contexts default to `namespace`, with the same
    /// cluster and users: the same credential.
    fn kubeconfig_in(&self, cluster: &FakeCluster, namespace: &str) -> PathBuf {
        write_kubeconfig(self.home.path(), cluster, namespace)
    }
}

/// Writes a kubeconfig in `home` for `cluster`, whose users run the fake helper and whose
/// contexts default to `namespace`.
fn write_kubeconfig(home: &Path, cluster: &FakeCluster, namespace: &str) -> PathBuf {
    let mut kubeconfig: Value = serde_json::from_str(
        &std::fs::read_to_string(testdata("kubeconfig.json")).expect("the testdata reads"),
    )
    .expect("valid testdata");
    kubeconfig["clusters"][0]["cluster"]["server"] = cluster.url.clone().into();
    for user in kubeconfig["users"]
        .as_array_mut()
        .expect("the testdata has users")
    {
        let name = user["name"].as_str().expect("a user's name").to_owned();
        let (command, mut args) = if cfg!(windows) {
            (
                testdata("fake_helper.cmd").display().to_string(),
                Vec::new(),
            )
        } else {
            (
                "sh".to_owned(),
                vec![testdata("fake_helper.sh").display().to_string()],
            )
        };
        args.extend([home.display().to_string(), name]);
        user["user"]["exec"]["command"] = command.into();
        user["user"]["exec"]["args"] = args.into();
    }
    for context in kubeconfig["contexts"]
        .as_array_mut()
        .expect("the testdata has contexts")
    {
        context["context"]["namespace"] = namespace.into();
    }
    let path = home.join(format!("kubeconfig-{namespace}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&kubeconfig).expect("the kubeconfig serializes"),
    )
    .expect("the kubeconfig is written");
    path
}

impl Machine {
    /// Makes the fake helper of run `tag` answer `token`, which lasts `lasts`.
    fn answer(&self, tag: &str, token: &str, lasts: TimeDelta) {
        self.write_credential(&format!("credential-{tag}.json"), token, lasts);
    }

    /// Makes the fake helper of run `tag` answer `token` from its second run on.
    fn answer_next(&self, tag: &str, token: &str, lasts: TimeDelta) {
        self.write_credential(&format!("next-credential-{tag}.json"), token, lasts);
    }

    fn write_credential(&self, name: &str, token: &str, lasts: TimeDelta) {
        let expires_at = (Utc::now() + lasts).to_rfc3339_opts(SecondsFormat::Secs, true);
        let credential = std::fs::read_to_string(testdata("exec-credential.json"))
            .expect("the testdata reads")
            .replace("TOKEN", token)
            .replace("EXPIRES_AT", &expires_at);
        std::fs::write(self.home.path().join(name), credential)
            .expect("the helper's answer is written");
    }

    /// The fake helper's runs in run `tag`, as `<process> <kubeconfig user>`, sorted.
    fn helper_runs(&self, tag: &str) -> Vec<String> {
        let mut runs = match std::fs::read_to_string(self.home.path().join(format!("runs-{tag}"))) {
            Ok(runs) => runs.lines().map(|line| line.trim().to_owned()).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("failed to read the helper's runs: {error}"),
        };
        runs.sort();
        runs
    }

    /// The tokens in the credential files of the runs that are still up.
    fn shared_tokens(&self) -> Vec<String> {
        let runs = self.home.path().join(".mirrord").join("kube-credentials");
        let Ok(folders) = std::fs::read_dir(runs) else {
            return Vec::new();
        };
        folders
            .filter_map(Result::ok)
            .filter_map(|folder| std::fs::read(folder.path().join("credentials.json")).ok())
            .filter_map(|contents| serde_json::from_slice::<Value>(&contents).ok())
            .flat_map(|document| {
                document["credentials"]
                    .as_object()
                    .into_iter()
                    .flat_map(|credentials| credentials.values())
                    .filter_map(|credential| credential["token"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Whether any run left its credential folder behind.
    fn credential_folders(&self) -> usize {
        std::fs::read_dir(self.home.path().join(".mirrord").join("kube-credentials"))
            .map(|folders| folders.count())
            .unwrap_or(0)
    }

    /// `mirrord` as run `tag` runs it, without a terminal.
    fn mirrord(&self, tag: &str) -> Command {
        let mut command = resolve_tokio_command(mirrord_runfiles::runfile_program("cli/mirrord"));
        command
            .current_dir(self.home.path())
            // `~/.mirrord`: `HOME` on Unix, `USERPROFILE` on Windows.
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("KUBECONFIG", &self.kubeconfig)
            .env("TEST_RUN_TAG", tag)
            .env("MIRRORD_PROGRESS_MODE", "off")
            .env("MIRRORD_CHECK_VERSION", "false")
            .env_remove("MIRRORD_KUBECONFIG")
            .env_remove("MIRRORD_CI_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Writes a run's credential file, as `mirrord exec` would have, holding `token` for the
    /// kubeconfig's current context.
    async fn share(&self, token: &str, lasts: TimeDelta) -> PathBuf {
        let config = create_kube_config(None, Some(&self.kubeconfig), None)
            .await
            .expect("the kubeconfig resolves");
        let hash = config_hash(&config).expect("the config hashes");
        let expires_at = (Utc::now() + lasts).to_rfc3339_opts(SecondsFormat::Secs, true);
        let document = std::fs::read_to_string(testdata("shared-credentials.json"))
            .expect("the testdata reads")
            .replace("HASH", &hash)
            .replace("TOKEN", token)
            .replace("EXPIRES_AT", &expires_at);
        let folder = self.home.path().join("exec-run");
        std::fs::create_dir(&folder).expect("the run's folder");
        let file = folder.join("credentials.json");
        std::fs::write(&file, document).expect("the credential file is written");
        file
    }

    /// The internal proxy alone, reading `file`, with the environment `mirrord exec` gives it for
    /// a session through an operator, which the fake cluster plays.
    fn intproxy(&self, tag: &str, file: &Path) -> Command {
        let mut context = ConfigContext::default()
            .override_env(LayerConfig::FILE_PATH_ENV, testdata("intproxy.json"));
        let config = LayerConfig::resolve(&mut context)
            .expect("the config resolves")
            .encode()
            .expect("the config encodes");
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()])
            .expect("a client certificate")
            .cert
            .pem();
        let mut connect_info: Value = serde_json::from_str(
            &std::fs::read_to_string(testdata("intproxy-connect-info.json"))
                .expect("the testdata reads"),
        )
        .expect("valid testdata");
        connect_info["Operator"]["client_cert"] = certificate.into();

        let mut command = self.mirrord(tag);
        command
            .arg("intproxy")
            .arg("--kube-credentials")
            .arg(file)
            .env(LayerConfig::RESOLVED_CONFIG_ENV, config)
            .env("MIRRORD_AGENT_CONNECT_INFO", connect_info.to_string());
        command
    }

    fn up(&self, tag: &str, up_file: &str) -> Command {
        let mut command = self.mirrord(tag);
        command
            .arg("up")
            .arg("-f")
            .arg(testdata(up_file))
            .arg("--no-ui");
        command
    }

    fn exec(&self, tag: &str) -> Command {
        let mut command = self.mirrord(tag);
        command
            .arg("exec")
            .arg("-f")
            .arg(testdata("exec.json"))
            .args(["--", "unused"]);
        command
    }
}

async fn finish(command: &mut Command) -> Output {
    timeout(RUN_TIMEOUT, command.output())
        .await
        .expect("the run must finish")
        .expect("mirrord starts")
}

/// stdout and stderr of a run, for assertion messages.
fn printed(output: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The agent Jobs the sessions asked for, with the token each sent.
fn agent_jobs(cluster: &FakeCluster) -> Vec<Seen> {
    cluster
        .seen()
        .into_iter()
        .filter(Seen::is_agent_job)
        .collect()
}

/// `mirrord up` runs the helper once, in its own process, and every service's `mirrord exec`
/// sends that token without running the helper. The run removes the file when it ends.
#[rstest]
#[case::one_service("up-one-service.yaml", 1)]
#[case::three_services("up-three-services.yaml", 3)]
#[tokio::test]
async fn up_runs_the_helper_once_for_all_its_services(
    #[case] up_file: &str,
    #[case] services: usize,
) {
    let cluster = FakeCluster::start(AgentJobs::RefusedOnceAllAsked(services)).await;
    let machine = Machine::new(&cluster);
    machine.answer("run", "the-token", TimeDelta::hours(1));

    let output = finish(&mut machine.up("run", up_file)).await;

    assert_eq!(
        machine.helper_runs("run"),
        ["cli one"],
        "only `mirrord up` may run the helper; {}",
        printed(&output)
    );
    let jobs = agent_jobs(&cluster);
    assert_eq!(
        jobs.len(),
        services,
        "every service must have built its kube client and asked for its agent: {jobs:?}"
    );
    assert!(
        jobs.iter()
            .all(|job| job.authorization.as_deref() == Some("Bearer the-token")),
        "every service must send the token `mirrord up` got: {jobs:?}"
    );
    assert_eq!(
        machine.credential_folders(),
        0,
        "the run must remove its credential file when it ends"
    );
}

/// A token belongs to one cluster and login: services on two contexts with different users get
/// one helper run each, both in `mirrord up`.
#[tokio::test]
async fn up_runs_the_helper_once_per_context() {
    let cluster = FakeCluster::start(AgentJobs::RefusedOnceAllAsked(2)).await;
    let machine = Machine::new(&cluster);
    machine.answer("run", "the-token", TimeDelta::hours(1));

    let output = finish(&mut machine.up("run", "up-two-contexts.yaml")).await;

    assert_eq!(
        machine.helper_runs("run"),
        ["cli one", "cli two"],
        "`mirrord up` runs each context's helper once, and no service runs one; {}",
        printed(&output)
    );
    assert_eq!(
        agent_jobs(&cluster).len(),
        2,
        "both services asked for an agent"
    );
}

/// `mirrord exec` runs the helper once, as the process the user started.
#[tokio::test]
async fn exec_runs_the_helper_once() {
    let cluster = FakeCluster::start(AgentJobs::RefusedOnceAllAsked(1)).await;
    let machine = Machine::new(&cluster);
    machine.answer("run", "the-token", TimeDelta::hours(1));

    let output = finish(&mut machine.exec("run")).await;

    assert_eq!(
        machine.helper_runs("run"),
        ["cli one"],
        "{}",
        printed(&output)
    );
    assert_eq!(
        agent_jobs(&cluster).len(),
        1,
        "the session asked for an agent"
    );
    assert_eq!(
        machine.credential_folders(),
        0,
        "a run that fails before its internal proxy starts removes its file"
    );
}

/// Two runs at once, on the same kubeconfig and the same home folder, each create a file of
/// their own, and each run's services send only their own run's token.
#[tokio::test]
async fn parallel_runs_never_read_each_others_file() {
    let cluster = FakeCluster::start(AgentJobs::RefusedOnceAllAsked(6)).await;
    let machine = Machine::new(&cluster);
    machine.answer("a", "token-a", TimeDelta::hours(1));
    machine.answer("b", "token-b", TimeDelta::hours(1));
    // Each run's agents go to a namespace of its own, so the fake tells their requests apart.
    // The namespace isn't part of the credential: both runs want the same token.
    let mut run_a = machine.up("a", "up-three-services.yaml");
    run_a.env("KUBECONFIG", machine.kubeconfig_in(&cluster, "run-a"));
    let mut run_b = machine.up("b", "up-three-services.yaml");
    run_b.env("KUBECONFIG", machine.kubeconfig_in(&cluster, "run-b"));

    let (output_a, output_b) = tokio::join!(finish(&mut run_a), finish(&mut run_b));

    assert_eq!(
        machine.helper_runs("a"),
        ["cli one"],
        "{}",
        printed(&output_a)
    );
    assert_eq!(
        machine.helper_runs("b"),
        ["cli one"],
        "{}",
        printed(&output_b)
    );
    let jobs = agent_jobs(&cluster);
    for (namespace, token) in [("run-a", "Bearer token-a"), ("run-b", "Bearer token-b")] {
        let run_jobs = jobs
            .iter()
            .filter(|job| job.path.contains(&format!("/namespaces/{namespace}/")))
            .collect::<Vec<_>>();
        assert_eq!(
            run_jobs.len(),
            3,
            "each of the run's services asked: {jobs:?}"
        );
        assert!(
            run_jobs
                .iter()
                .all(|job| job.authorization.as_deref() == Some(token)),
            "a run's services must send their own run's token only: {jobs:?}"
        );
    }
}

/// A token that would expire mid-session is refreshed by `mirrord up`, with one more helper run
/// in its own process, before it gets too old to hand down.
#[tokio::test]
async fn up_refreshes_a_token_before_it_expires() {
    let cluster = FakeCluster::start(AgentJobs::HeldUntilReleased).await;
    let machine = Machine::new(&cluster);
    // Due for its refresh a few seconds after the run starts.
    machine.answer("run", "first", REFRESH_AHEAD + TimeDelta::seconds(5));
    machine.answer_next("run", "second", TimeDelta::hours(1));

    let run = machine
        .up("run", "up-one-service.yaml")
        .spawn()
        .expect("mirrord starts");
    let deadline = Instant::now() + RUN_TIMEOUT;
    while machine.shared_tokens() != ["second"] {
        assert!(
            Instant::now() < deadline,
            "the run never refreshed its token; helper runs: {:?}",
            machine.helper_runs("run")
        );
        sleep(Duration::from_millis(100)).await;
    }
    cluster.release();
    let output = timeout(RUN_TIMEOUT, run.wait_with_output())
        .await
        .expect("the run must finish")
        .expect("the run's output");

    assert_eq!(
        machine.helper_runs("run"),
        ["cli one", "cli one"],
        "the first run and the refresh, both in `mirrord up`; {}",
        printed(&output)
    );
}

/// The internal proxy of a run gets the run's token through the shim, and never runs the helper,
/// where a login prompt couldn't be seen.
#[tokio::test]
async fn the_internal_proxy_reads_the_runs_token_through_the_shim() {
    let cluster = FakeCluster::start(AgentJobs::RefusedOnceAllAsked(0)).await;
    let machine = Machine::new(&cluster);
    machine.answer("run", "helper-token", TimeDelta::hours(1));
    let file = machine.share("shared-token", TimeDelta::hours(1)).await;

    let mut intproxy = machine
        .intproxy("run", &file)
        .spawn()
        .expect("the internal proxy starts");
    let deadline = Instant::now() + RUN_TIMEOUT;
    let authorization = loop {
        if let Some(authorization) = cluster
            .seen()
            .into_iter()
            .find_map(|request| request.authorization)
        {
            break authorization;
        }
        assert!(
            Instant::now() < deadline,
            "the internal proxy never reached the operator; helper runs: {:?}",
            machine.helper_runs("run")
        );
        sleep(Duration::from_millis(100)).await;
    };
    intproxy.kill().await.expect("the internal proxy stops");

    assert_eq!(
        authorization, "Bearer shared-token",
        "the internal proxy must send the run's token"
    );
    assert_eq!(
        machine.helper_runs("run"),
        Vec::<String>::new(),
        "the internal proxy must not run the helper"
    );
}
