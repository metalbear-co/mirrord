//! `mirrord kill` on a session that a leftover child process keeps open, on one that the operator
//! refuses to delete, on one with an id that the user set, and on ids that only the operator knows
//! or that nothing knows.
//!
//! The internal proxy and `mirrord kill` are the real binary. The test stands in for the layers,
//! the agent and the operator.

#![cfg(unix)]

use std::{
    net::SocketAddr,
    path::Path,
    process::{Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use actix_codec::Framed;
use axum::{
    Json, Router,
    extract::State,
    http::{Method, StatusCode, Uri},
};
use futures::{SinkExt, StreamExt};
use mirrord_command::resolve_tokio_command;
use mirrord_config::{LayerConfig, config::ConfigContext};
use mirrord_intproxy::agent_conn::AgentConnectInfo;
use mirrord_intproxy_protocol::{
    LayerToProxyMessage, LocalMessage, NewSessionRequest, ProcessInfo, ProxyToLayerMessage,
    codec::{AsyncDecoder, AsyncEncoder, make_async_framed},
};
use mirrord_protocol::{ClientMessage, DaemonCodec, DaemonMessage};
use mirrord_test_utils::runfile_program;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::{Child, Command},
    task::JoinHandle,
    time::{sleep, timeout},
};

/// The session's id as mirrord shows it.
const SESSION_ID: &str = "CD3B7898E3122F0D";
/// The same id in the only form the operator deletes a session by.
const SESSION_ID_DECIMAL: &str = "14788546399441137421";
/// The id of a session that the operator refuses to delete, as mirrord shows it and in decimal.
const REFUSED_ID: &str = "F";
const REFUSED_ID_DECIMAL: &str = "15";
const SESSION_KEY: &str = "leftover-child";
const API_GROUP: &str = "/apis/operator.metalbear.co/v1";

/// How long the internal proxy waits after its last layer disconnects before it exits.
const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

type Deletes = Arc<Mutex<Vec<String>>>;

/// An operator that records the sessions it is asked to delete. It deletes one and refuses one.
async fn operator_request(
    State(deletes): State<Deletes>,
    method: Method,
    uri: Uri,
) -> (StatusCode, Json<Value>) {
    let path = uri.path().strip_prefix(API_GROUP).unwrap_or_default();
    match (method, path) {
        (Method::GET, "/mirrordoperators/operator") => (
            StatusCode::OK,
            Json(json!({
                "apiVersion": "operator.metalbear.co/v1",
                "kind": "MirrordOperator",
                "metadata": {"name": "operator"},
                "spec": {
                    "operator_version": env!("CARGO_PKG_VERSION"),
                    "default_namespace": "default",
                    "license": {
                        "name": "fixture",
                        "organization": "fixture",
                        "expire_at": "4096-01-01",
                        "fingerprint": "Zml4dHVyZQ=="
                    }
                }
            })),
        ),
        (Method::DELETE, path) => {
            let name = path.strip_prefix("/sessions/").unwrap().to_owned();
            let answer = match name.as_str() {
                SESSION_ID_DECIMAL => (
                    StatusCode::OK,
                    Json(json!({
                        "apiVersion": "v1", "kind": "Status", "status": "Success", "code": 200
                    })),
                ),
                REFUSED_ID_DECIMAL => failure(StatusCode::FORBIDDEN, "Forbidden"),
                _ => failure(StatusCode::NOT_FOUND, "NotFound"),
            };
            deletes.lock().unwrap().push(name);
            answer
        }
        _ => failure(StatusCode::NOT_FOUND, "NotFound"),
    }
}

fn failure(status: StatusCode, reason: &str) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({
            "apiVersion": "v1",
            "kind": "Status",
            "status": "Failure",
            "reason": reason,
            "message": reason,
            "code": status.as_u16()
        })),
    )
}

/// Answers the internal proxy's first connection as an agent does, until the proxy closes it.
async fn agent(listener: TcpListener) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut connection = Framed::new(stream, DaemonCodec::default());
    while let Some(Ok(message)) = connection.next().await {
        let answer = match message {
            ClientMessage::Ping => DaemonMessage::Pong,
            ClientMessage::SwitchProtocolVersion(version) => {
                DaemonMessage::SwitchProtocolVersionResponse(version)
            }
            _ => continue,
        };
        if connection.send(answer).await.is_err() {
            break;
        }
    }
}

/// `mirrord` with `directory` as the home directory, where it keeps the running sessions.
fn mirrord(directory: &Path) -> Command {
    let mut command = resolve_tokio_command(runfile_program("cli/mirrord"));
    command
        .current_dir(directory)
        .env_clear()
        .env("HOME", directory)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // The CLI finds its layer and UI in the test's runfiles.
        .env(
            "RUNFILES_DIR",
            std::env::var_os("RUNFILES_DIR").expect("Bazel sets RUNFILES_DIR"),
        )
        .env("MIRRORD_PROGRESS_MODE", "off")
        .kill_on_drop(true);
    command
}

/// Stands in for a process that runs with mirrord, with the connection its layer opens to the
/// internal proxy.
struct LayerProcess {
    process: Child,
    decoder: AsyncDecoder<LocalMessage<ProxyToLayerMessage>, OwnedReadHalf>,
    _encoder: AsyncEncoder<LocalMessage<LayerToProxyMessage>, OwnedWriteHalf>,
}

impl LayerProcess {
    async fn start(proxy: SocketAddr) -> Self {
        let process = resolve_tokio_command("sleep")
            .arg("600")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut encoder, mut decoder) =
            make_async_framed(TcpStream::connect(proxy).await.unwrap());
        encoder
            .send(LocalMessage {
                message_id: 0,
                inner: LayerToProxyMessage::NewSession(NewSessionRequest {
                    parent_layer: None,
                    process_info: ProcessInfo {
                        pid: process.id().unwrap().try_into().unwrap(),
                        parent_pid: std::process::id().try_into().unwrap(),
                        name: "sleep".to_owned(),
                        cmdline: vec!["sleep".to_owned(), "600".to_owned()],
                        loaded: true,
                    },
                }),
            })
            .await
            .unwrap();
        let answer: LocalMessage<ProxyToLayerMessage> = decoder.next().await.unwrap().unwrap();
        assert!(matches!(answer.inner, ProxyToLayerMessage::NewSession(_)));

        Self {
            process,
            decoder,
            _encoder: encoder,
        }
    }
}

/// The operator, and a home directory with the config that leads `mirrord` to it.
struct Fixture {
    directory: tempfile::TempDir,
    deletes: Deletes,
}

/// A running internal proxy, connected to the agent.
struct Session {
    intproxy: Child,
    address: SocketAddr,
    agent: JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();

        let deletes = Deletes::default();
        let operator = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let operator_address = operator.local_addr().unwrap();
        let router = Router::new()
            .fallback(operator_request)
            .with_state(deletes.clone());
        tokio::spawn(async move { axum::serve(operator, router).await.unwrap() });

        let kubeconfig = directory.path().join("kubeconfig.json");
        tokio::fs::write(
            &kubeconfig,
            serde_json::to_vec(&json!({
                "apiVersion": "v1",
                "kind": "Config",
                "clusters": [{
                    "name": "fixture",
                    "cluster": {"server": format!("http://{operator_address}")}
                }],
                "users": [{"name": "fixture", "user": {}}],
                "contexts": [{
                    "name": "fixture",
                    "context": {"cluster": "fixture", "user": "fixture", "namespace": "default"}
                }],
                "current-context": "fixture"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        tokio::fs::write(
            directory.path().join("mirrord.json"),
            serde_json::to_vec(&json!({
                "key": SESSION_KEY,
                "telemetry": false,
                "kubeconfig": kubeconfig,
                "target": {"path": "deployment/fixture", "namespace": "default"},
                "container": {"host_gateway_detection": false},
                "internal_proxy": {
                    "idle_timeout": IDLE_TIMEOUT.as_secs(),
                    "log_destination": directory.path().join("intproxy.log")
                }
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        Self { directory, deletes }
    }

    async fn start_session(&self, id: &str) -> Session {
        let agent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connect_info = AgentConnectInfo::ExternalProxy {
            proxy_addr: agent_listener.local_addr().unwrap(),
            tls_pem: None,
            sidecar_protocol: false,
        };
        let agent = tokio::spawn(agent(agent_listener));

        let config = LayerConfig::resolve(&mut ConfigContext::default().override_env(
            LayerConfig::FILE_PATH_ENV,
            self.directory.path().join("mirrord.json"),
        ))
        .unwrap();
        let mut intproxy = mirrord(self.directory.path())
            .arg("intproxy")
            .env(LayerConfig::RESOLVED_CONFIG_ENV, config.encode().unwrap())
            .env(
                "MIRRORD_AGENT_CONNECT_INFO",
                serde_json::to_string(&connect_info).unwrap(),
            )
            .env("MIRRORD_SESSION_ID", id)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(intproxy.stdout.take().unwrap())
            .read_line(&mut address)
            .await
            .unwrap();

        Session {
            address: address.trim().parse().unwrap(),
            intproxy,
            agent,
        }
    }

    async fn kill(&self, selector: &[&str]) -> Output {
        timeout(
            Duration::from_secs(30),
            mirrord(self.directory.path())
                .arg("kill")
                .args(selector)
                .args(["-f", "mirrord.json"])
                .output(),
        )
        .await
        .expect("`mirrord kill` did not finish")
        .unwrap()
    }
}

fn assert_killed(output: &Output, id: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), format!("Killed session {id}."));
}

/// A child process that outlives the process mirrord started keeps its session, since it can be a
/// server that is still in use. `mirrord kill` then ends the child, the internal proxy and its
/// connection to the cluster, and deletes the session from the operator.
#[rstest]
#[case::by_key(&["--key", SESSION_KEY], SESSION_ID)]
#[case::by_id(&["mc-cd3b7898e3122f0d"], "mc-cd3b7898e3122f0d")]
#[tokio::test]
async fn kill_ends_a_session_that_a_leftover_child_keeps_open(
    #[case] selector: &[&str],
    #[case] killed_id: &str,
) {
    let fixture = Fixture::start().await;
    let mut session = fixture.start_session(SESSION_ID).await;
    let started = LayerProcess::start(session.address).await;
    let mut child = LayerProcess::start(session.address).await;

    drop(started);
    sleep(IDLE_TIMEOUT * 3).await;
    assert!(child.process.try_wait().unwrap().is_none());
    assert!(session.intproxy.try_wait().unwrap().is_none());
    assert!(!session.agent.is_finished());

    let output = fixture.kill(selector).await;
    assert_killed(&output, killed_id);

    timeout(Duration::from_secs(10), async {
        child.process.wait().await.unwrap();
        assert!(child.decoder.next().await.is_none());
        session.intproxy.wait().await.unwrap();
        (&mut session.agent).await.unwrap();
    })
    .await
    .expect("the session outlived `mirrord kill`");
    assert_eq!(*fixture.deletes.lock().unwrap(), [SESSION_ID_DECIMAL]);
}

/// When the operator refuses to delete the session, the local half still ends it and the user reads
/// that the operator did not.
#[tokio::test]
async fn kill_warns_when_the_operator_refuses() {
    let fixture = Fixture::start().await;
    let mut session = fixture.start_session(REFUSED_ID).await;
    let _layer = LayerProcess::start(session.address).await;

    let output = fixture.kill(&[REFUSED_ID]).await;

    assert_killed(&output, REFUSED_ID);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("the operator did not confirm"), "{stderr}");
    assert!(stderr.contains("Forbidden"), "{stderr}");
    timeout(Duration::from_secs(10), session.intproxy.wait())
        .await
        .expect("the session outlived `mirrord kill`")
        .unwrap();
    assert_eq!(*fixture.deletes.lock().unwrap(), [REFUSED_ID_DECIMAL]);
}

/// A session that runs without the operator can have any id, because the user can set it. One that
/// reads as the hex id of an operator session ends without that session being deleted.
#[tokio::test]
async fn kill_of_a_custom_id_leaves_the_operator_session_with_that_number() {
    let fixture = Fixture::start().await;
    let id = SESSION_ID.to_lowercase();
    let mut session = fixture.start_session(&id).await;
    let _layer = LayerProcess::start(session.address).await;

    let output = fixture.kill(&[&id]).await;

    assert_killed(&output, &id);
    timeout(Duration::from_secs(10), session.intproxy.wait())
        .await
        .expect("the session outlived `mirrord kill`")
        .unwrap();
    assert!(fixture.deletes.lock().unwrap().is_empty());
}

/// The operator's half works without a session on this machine, in every form of the id that
/// the operator has listed sessions under, and in lowercase.
#[rstest]
#[case::as_shown(SESSION_ID)]
#[case::lowercase("cd3b7898e3122f0d")]
#[case::multi_cluster("mc-cd3b7898e3122f0d")]
#[case::multi_cluster_copy("mc-copy-cd3b7898e3122f0d")]
#[tokio::test]
async fn kill_by_id_ends_a_session_that_only_the_operator_knows(#[case] id: &str) {
    let fixture = Fixture::start().await;

    let output = fixture.kill(&[id]).await;

    assert_killed(&output, id);
    assert_eq!(*fixture.deletes.lock().unwrap(), [SESSION_ID_DECIMAL]);
}

/// An id that nothing knows is an error. The operator cannot delete a session by a UUID, so it is
/// not asked for one.
#[rstest]
#[case::unknown_to_the_operator("1", &["1"])]
#[case::uuid("8d3b0a52-6a0e-4b57-9c5c-0f3f6f5b8f11", &[])]
#[tokio::test]
async fn kill_by_an_unknown_id_fails(#[case] id: &str, #[case] deletes: &[&str]) {
    let fixture = Fixture::start().await;

    let output = fixture.kill(&[id]).await;

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("no local or remote session found"),
        "{stderr}"
    );
    assert_eq!(*fixture.deletes.lock().unwrap(), deletes);
}
