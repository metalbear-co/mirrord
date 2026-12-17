//! `mirrord up` under an operator login (`mirrord login --url`), on a machine with no
//! kubeconfig: it looks the services' workloads up through the operator, never through a
//! kubeconfig.

#![expect(clippy::unwrap_used, reason = "integration test")]

use std::{
    ops::Not,
    path::Path,
    process::{Output, Stdio},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{TimeDelta, Utc};
use hyper::service::service_fn;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use mirrord_command::resolve_tokio_command;
use mirrord_config::target::Target;
use mirrord_operator::{
    crd::{TargetCrd, TargetSpec},
    sso::{OperatorLoginStore, OperatorLoginToken, StoredOperatorLogin},
};
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

const TOKEN: &str = "e2e-login-token";

/// The path the operator serves its target listing on for namespace `default`, the namespace a
/// login's client defaults to.
const TARGETS_PATH: &str = "/apis/operator.metalbear.co/v1/namespaces/default/targets";

/// The OpenTelemetry baggage every run sets through the `BAGGAGE` environment variable, which the
/// services' sessions read and the operator login's client must read too.
const BAGGAGE: &str = "mirrord-session=up-login-test";

/// What a fake operator records of one request.
#[derive(Debug)]
struct Recorded {
    path: String,
    authorization: Option<String>,
    baggage: Option<String>,
}

type Requests = Arc<Mutex<Vec<Recorded>>>;

/// How a fake operator answers the target listing.
#[derive(Clone, Copy)]
enum Targets {
    /// No targets in the namespace.
    None,
    /// RBAC refuses the user `list` on targets there.
    Forbidden,
    /// `deployment/api` only.
    Api,
}

/// A fake operator on a loopback port, over plain HTTP, that answers the target listing as
/// `targets` says, and every other request with an empty list, and records every request.
async fn fake_operator(targets: Targets) -> (String, Requests, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let router = operator_router(targets, requests.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, requests, server)
}

/// [`fake_operator`] over HTTPS with a self-signed certificate, as an operator without a
/// certificate from a trusted authority serves it. A client that verifies certificates refuses
/// it, so its requests never reach the router.
async fn fake_https_operator(targets: Targets) -> (String, Requests, tokio::task::JoinHandle<()>) {
    // Several tests of this binary install it; the first one wins, and that is enough.
    let _ = default_provider().install_default();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let router = operator_router(targets, requests.clone());

    let self_signed = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let certificate = CertificateDer::from_pem_slice(self_signed.cert.pem().as_bytes()).unwrap();
    let key =
        PrivateKeyDer::from_pem_slice(self_signed.signing_key.serialize_pem().as_bytes()).unwrap();
    let mut tls = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls));

    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            let router = router.clone();
            tokio::spawn(async move {
                // A client that refuses the certificate ends the handshake here.
                let Ok(stream) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                    router.clone().oneshot(request.map(Body::new))
                });
                let _ = Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (url, requests, server)
}

/// The routes of a fake operator: the target listing as `targets` says, every other request an
/// empty list, each request recorded in `requests`.
fn operator_router(targets: Targets, requests: Requests) -> Router {
    let recorded = requests;
    Router::new().fallback(move |request: Request| {
        let recorded = recorded.clone();
        async move {
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            let path = request.uri().path().to_owned();
            recorded.lock().unwrap().push(Recorded {
                path: path.clone(),
                authorization: header("authorization"),
                baggage: header("baggage"),
            });
            let items = match targets {
                Targets::Forbidden if path == TARGETS_PATH => return forbidden(),
                Targets::Api if path == TARGETS_PATH => vec![target_crd("deployment/api")],
                _ => Vec::new(),
            };
            Json(json!({"apiVersion": "v1", "kind": "List", "metadata": {}, "items": items}))
                .into_response()
        }
    })
}

/// The `Target` the operator lists for `path`, as JSON.
fn target_crd(path: &str) -> Value {
    let target = Target::from_str(path).unwrap();
    serde_json::to_value(TargetCrd::new(
        &TargetCrd::urlfied_name(&target),
        TargetSpec {
            target: target.into(),
            image: None,
        },
    ))
    .unwrap()
}

/// The `403` kube-apiserver answers a forbidden `list`, which the operator passes on.
fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "apiVersion": "v1",
            "kind": "Status",
            "metadata": {},
            "status": "Failure",
            "message": "targets.operator.metalbear.co is forbidden",
            "reason": "Forbidden",
            "code": 403
        })),
    )
        .into_response()
}

/// The words of `text`, with the line breaks and the border the error report wraps long lines
/// behind taken out, so a message can be found whatever the terminal width.
fn unwrapped(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| *word != "\u{2502}")
        .collect::<Vec<_>>()
        .join(" ")
}

/// Saves a login to the operator at `url` in `home`'s `~/.mirrord/auth.json`, the way
/// `mirrord login --url` does, expiring at `expires_in` from now.
fn save_login(home: &Path, url: &str, expires_in: TimeDelta) {
    let store = OperatorLoginStore {
        operators: [(
            url.to_owned(),
            StoredOperatorLogin {
                token: OperatorLoginToken::from(TOKEN.to_owned()),
                username: "dev@corp.example.com".to_owned(),
                account: "dev@corp.example.com".to_owned(),
                expires_at: Utc::now() + expires_in,
                logged_in_at: Utc::now(),
            },
        )]
        .into(),
        active_operator: Some(url.to_owned()),
    };
    let mirrord_dir = home.join(".mirrord");
    std::fs::create_dir_all(&mirrord_dir).unwrap();
    std::fs::write(
        mirrord_dir.join("auth.json"),
        serde_json::to_vec_pretty(&store).unwrap(),
    )
    .unwrap();
}

/// Runs `mirrord up` on the missing-target up file with `home` as the home directory and a
/// kubeconfig that does not exist, without a terminal, as an IDE runs it, with [`BAGGAGE`] in its
/// environment. The local UI is left on, so a run under a login shows that it skips it.
async fn up_without_a_kubeconfig(home: &Path) -> Output {
    // One service with no `target.path`, so `mirrord up` has to look its workload up.
    let missing_target = mirrord_runfiles::runfile("cli/tests/testdata/up-missing-target.yaml");
    up_file_without_a_kubeconfig(home, &missing_target, &[]).await
}

/// [`up_without_a_kubeconfig`] on the up file at `up_file`, with `envs` added.
async fn up_file_without_a_kubeconfig(
    home: &Path,
    up_file: &Path,
    envs: &[(&str, &str)],
) -> Output {
    let mut command = resolve_tokio_command(mirrord_runfiles::runfile_program("cli/mirrord"));
    command
        .current_dir(home)
        // The home directory the CLI reads `~/.mirrord/auth.json` from: `HOME` on Unix,
        // `USERPROFILE` on Windows.
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("KUBECONFIG", home.join("no-such-kubeconfig"))
        .env("MIRRORD_PROGRESS_MODE", "off")
        .env("BAGGAGE", BAGGAGE)
        .env_remove("MIRRORD_KUBECONFIG")
        .env_remove("MIRRORD_CI_API_KEY")
        .envs(envs.iter().copied())
        .arg("up")
        .arg("-f")
        .arg(up_file)
        .stdin(Stdio::null())
        .kill_on_drop(true);

    timeout(Duration::from_secs(30), command.output())
        .await
        .expect("`mirrord up` must finish")
        .unwrap()
}

/// Under a login, `mirrord up` asks the login's operator for the targets the user may list, with
/// the login's token and the settings it takes from the environment as the services do (here the
/// `BAGGAGE` header), and never opens a kubeconfig: with none on the machine it reports the
/// missing workload as it would through a kubeconfig, not `failed to query the cluster`.
#[tokio::test]
async fn up_under_a_login_looks_workloads_up_through_the_operator() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = fake_operator(Targets::None).await;
    save_login(home.path(), &url, TimeDelta::hours(1));

    let output = up_without_a_kubeconfig(home.path()).await;
    server.abort();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success().not(),
        "the operator lists no `api`, so `up` must fail; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("The local UI is not started while logged in to"),
        "the local UI reads the kubeconfig, so a run under a login skips it; stdout:\n{stdout}"
    );
    assert!(
        stderr.contains("no workload named `api` found in namespace `default`"),
        "`up` must report the missing workload, not a kubeconfig failure; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("failed to query the cluster").not(),
        "nothing may go through a kubeconfig; stderr:\n{stderr}"
    );

    let requests = requests.lock().unwrap();
    assert!(
        requests.iter().any(|request| request.path == TARGETS_PATH
            && request.authorization.as_deref() == Some(&format!("Bearer {TOKEN}"))
            && request.baggage.as_deref() == Some(BAGGAGE)),
        "the targets must be listed through the operator with the login's token and the \
         environment's baggage: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|request| request.path.starts_with("/apis/operator.metalbear.co/")),
        "only the operator's API group answers a login: {requests:?}"
    );
}

/// An expired login stops the run once, before anything is looked up or started, with the
/// command that renews it.
#[tokio::test]
async fn up_under_an_expired_login_stops_before_any_request() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = fake_operator(Targets::None).await;
    save_login(home.path(), &url, TimeDelta::hours(-1));

    let output = up_without_a_kubeconfig(home.path()).await;
    server.abort();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not(), "stderr:\n{stderr}");
    let words = unwrapped(&stderr);
    assert!(
        words.contains("expired") && words.contains(&format!("mirrord login --url {url}")),
        "`up` must say the login expired and how to renew it; stderr:\n{stderr}"
    );
    let requests: Vec<Value> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|request| Value::String(request.path.clone()))
        .collect();
    assert!(
        requests.is_empty(),
        "nothing is asked of the operator: {requests:?}"
    );
}

/// A service the user may not list targets for stops the run with what to ask the admin for,
/// instead of reading as a missing workload.
#[tokio::test]
async fn up_under_a_login_names_the_permission_a_forbidden_listing_lacks() {
    let home = tempfile::tempdir().unwrap();
    let (url, _requests, server) = fake_operator(Targets::Forbidden).await;
    save_login(home.path(), &url, TimeDelta::hours(1));

    let output = up_without_a_kubeconfig(home.path()).await;
    server.abort();

    let host = url.trim_start_matches("http://");
    let words = unwrapped(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success().not(), "{words}");
    assert!(
        words.contains(&format!(
            "your login to {host} may not list targets in namespace \"default\""
        )) && words.contains("`list` on `targets` in the `operator.metalbear.co` API group"),
        "`up` must name the missing permission; stderr: {words}"
    );
}

/// The up file of the certificate tests: `api` has no `target.path`, so its workload is looked
/// up through the operator, and `config_patch` is its whole patch, if any.
fn up_file_for_api(home: &Path, config_patch: Option<Value>) -> std::path::PathBuf {
    let api = match config_patch {
        Some(config_patch) => {
            json!({ "run": { "command": ["unused"] }, "config_patch": config_patch })
        }
        None => json!({ "run": { "command": ["unused"] } }),
    };
    let up = json!({ "common": { "telemetry": false }, "services": { "api": api } });
    let path = home.join("mirrord-up.yaml");
    std::fs::write(&path, serde_json::to_vec(&up).unwrap()).unwrap();
    path
}

/// A service whose `config_patch` accepts invalid certificates has its workload looked up over a
/// connection that accepts the operator's self-signed certificate, as its session would reach the
/// operator, so the lookup that has to succeed before the session starts does.
#[tokio::test]
async fn up_looks_a_workload_up_with_the_services_own_certificate_setting() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = fake_https_operator(Targets::Api).await;
    save_login(home.path(), &url, TimeDelta::hours(1));
    let up_file = up_file_for_api(
        home.path(),
        Some(json!({ "accept_invalid_certificates": true })),
    );

    let output = up_file_without_a_kubeconfig(home.path(), &up_file, &[]).await;
    server.abort();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("api: using deployment/api"),
        "the inferred target must be found through the self-signed operator; \
         stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let requests = requests.lock().unwrap();
    assert!(
        requests.iter().any(|request| request.path == TARGETS_PATH),
        "the targets must have been listed over TLS: {requests:?}"
    );
}

/// The service's `config_patch` wins over the environment, as in its session: with
/// `MIRRORD_ACCEPT_INVALID_CERTIFICATES=true` but the patch turning it off, the same operator's
/// self-signed certificate is refused, and the lookup fails naming the listing, before anything
/// reaches the operator.
#[tokio::test]
async fn up_verifies_the_certificate_when_the_services_patch_turns_accepting_off() {
    let home = tempfile::tempdir().unwrap();
    let (url, requests, server) = fake_https_operator(Targets::Api).await;
    save_login(home.path(), &url, TimeDelta::hours(1));
    let up_file = up_file_for_api(
        home.path(),
        Some(json!({ "accept_invalid_certificates": false })),
    );

    let output = up_file_without_a_kubeconfig(
        home.path(),
        &up_file,
        &[("MIRRORD_ACCEPT_INVALID_CERTIFICATES", "true")],
    )
    .await;
    server.abort();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let words = unwrapped(&String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success().not(), "{words}");
    assert!(
        stdout.contains("api: using").not(),
        "nothing can be listed through a refused certificate; stdout:\n{stdout}"
    );
    assert!(
        words.contains(&format!(
            "failed to list targets in namespace \"default\" through your login to {}",
            url.trim_start_matches("https://")
        )),
        "`up` must say the listing failed; stderr: {words}"
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "a verifying client sends nothing past the handshake"
    );
}
