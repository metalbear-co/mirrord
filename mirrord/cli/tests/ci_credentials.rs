#![cfg(unix)]

use std::{
    assert_matches, ffi::OsStr, ops::Not, os::unix::ffi::OsStrExt, process::Output, sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing::any,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use mirrord_auth::{
    certificate::Certificate,
    credentials::{CiApiKey, Credentials},
};
use mirrord_command::resolve_tokio_command;
use mirrord_test_utils::runfile_program;
use rcgen::{CertificateParams, CertificateSigningRequestParams, CertifiedIssuer, KeyPair};
use rstest::rstest;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle, time::timeout};

const OPERATOR_PATH: &str = "/apis/operator.metalbear.co/v1/mirrordoperators/operator";
const CREDENTIAL_PATH: &str =
    "/apis/operator.metalbear.co/v1/mirrordclusteroperatorusercredentials";
const TARGET_PATH: &str = "/apis/operator.metalbear.co/v1/namespaces/default/targets/targetless";
const SESSIONS_PATH: &str = "/apis/operator.metalbear.co/v1/sessions";
const ADMISSION_ERROR: &str = "CiCredentialFixtureAdmission";
/// A word that only the error for a missing key has. It is a single word because miette can wrap the
/// text at any space.
const MISSING_KEY: &str = "required";
/// The version of the fixture's operator, which only the error for an operator that is too old names.
const OPERATOR_TOO_OLD: &str = env!("CARGO_PKG_VERSION");

#[derive(Default)]
struct Requests {
    operator: Value,
    operator_reads: usize,
    credential_kinds: Vec<String>,
    issued_certificate: Option<Vec<u8>>,
    connections: Vec<(Value, Vec<u8>)>,
    session_deletes: Vec<Vec<u8>>,
    unexpected: Vec<String>,
}

async fn operator_request(
    State(requests): State<Arc<Mutex<Requests>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let mut requests = requests.lock().await;
    match (method, uri.path()) {
        (Method::GET, OPERATOR_PATH) => {
            requests.operator_reads += 1;
            (StatusCode::OK, Json(requests.operator.clone()))
        }
        (Method::POST, CREDENTIAL_PATH) => {
            let mut credential: Value = serde_json::from_slice(&body).unwrap();
            requests.credential_kinds.push(
                credential
                    .get("spec")
                    .unwrap()
                    .get("kind")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            let issuer = CertifiedIssuer::self_signed(
                CertificateParams::default(),
                KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap(),
            )
            .unwrap();
            let certificate = CertificateSigningRequestParams::from_pem(
                credential
                    .get("spec")
                    .unwrap()
                    .get("csr")
                    .unwrap()
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
            .signed_by(&issuer)
            .unwrap();
            let certificate: Certificate = certificate.pem().parse().unwrap();
            requests.issued_certificate = Some(certificate.encode_der().unwrap());
            credential.as_object_mut().unwrap().insert(
                "status".to_owned(),
                json!({"certificate": certificate.encode_pem().unwrap()}),
            );
            (StatusCode::CREATED, Json(credential))
        }
        (Method::GET, TARGET_PATH) => {
            let ci_info = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
                .find_map(|(name, value)| {
                    (name == "session_ci_info").then(|| serde_json::from_str(&value).unwrap())
                })
                .unwrap_or(Value::Null);
            requests
                .connections
                .push((ci_info, sent_certificate(&headers)));

            // Admission rejection ends the real connection path before proxies or user processes
            // are started, so these credential tests need neither a cluster nor a container image.
            (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "apiVersion": "v1",
                    "kind": "Status",
                    "status": "Failure",
                    "reason": "Forbidden",
                    "message": ADMISSION_ERROR,
                    "code": 403
                })),
            )
        }
        (Method::DELETE, path) if path == SESSIONS_PATH || path == format!("{SESSIONS_PATH}/1") => {
            requests.session_deletes.push(sent_certificate(&headers));
            (
                StatusCode::OK,
                Json(json!({
                    "apiVersion": "v1",
                    "kind": "Status",
                    "status": "Success",
                    "message": "fixture session stopped",
                    "code": 200
                })),
            )
        }
        (method, path) => {
            requests.unexpected.push(format!("{method} {path}"));
            (
                StatusCode::NOT_FOUND,
                Json(json!({"message": "unexpected fixture request", "code": 404})),
            )
        }
    }
}

fn sent_certificate(headers: &HeaderMap) -> Vec<u8> {
    headers
        .get("x-client-der")
        .map(|value| BASE64_STANDARD.decode(value.as_bytes()).unwrap())
        .unwrap_or_default()
}

/// A new CI API key as the user sets it, and the DER-encoded certificate in it.
fn ci_api_key() -> (String, Vec<u8>) {
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let certificate = CertificateParams::default().self_signed(&key_pair).unwrap();
    let credentials: Credentials = serde_json::from_value(json!({
        "certificate": certificate.pem(),
        "key_pair": key_pair.serialize_pem()
    }))
    .unwrap();
    let supplied_certificate = credentials.as_ref().encode_der().unwrap();
    let encoded_key = CiApiKey::V1(credentials)
        .encode_as_url_safe_string()
        .unwrap();

    (encoded_key, supplied_certificate)
}

struct Fixture {
    directory: TempDir,
    requests: Arc<Mutex<Requests>>,
    server: JoinHandle<()>,
}

impl Fixture {
    async fn new(feature_fields: Value) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut operator = json!({
            "apiVersion": "operator.metalbear.co/v1",
            "kind": "MirrordOperator",
            "metadata": {"name": "operator"},
            "spec": {
                "operator_version": env!("CARGO_PKG_VERSION"),
                "default_namespace": "default",
                "license": {
                    "name": "Free",
                    "organization": "CI credential fixture",
                    "expire_at": "4096-01-01",
                    "fingerprint": "Y29yLTE3MzE="
                }
            }
        });
        operator
            .get_mut("spec")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .extend(feature_fields.as_object().unwrap().clone());
        let requests = Arc::new(Mutex::new(Requests {
            operator,
            ..Default::default()
        }));
        let app = Router::new()
            .route("/{*path}", any(operator_request))
            .with_state(requests.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // A separate home and temp directory keep credential caching and CI process state local
        // to this CLI invocation without changing the test runner's environment.
        std::fs::create_dir(directory.path().join("tmp")).unwrap();
        std::fs::write(
            directory.path().join("kubeconfig.json"),
            serde_json::to_vec(&json!({
                "apiVersion": "v1",
                "kind": "Config",
                "clusters": [{"name": "fixture", "cluster": {"server": format!("http://{address}")}}],
                "users": [{"name": "fixture", "user": {}}],
                "contexts": [{"name": "fixture", "context": {"cluster": "fixture", "user": "fixture", "namespace": "default"}}],
                "current-context": "fixture"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            directory.path().join("mirrord.toml"),
            "operator = true\ntelemetry = false\nkubeconfig = 'kubeconfig.json'\n\
             [startup_retry]\nmax_retries = 0\n",
        )
        .unwrap();

        Self {
            directory,
            requests,
            server,
        }
    }

    async fn run_ci(&self, subcommand: &str, api_key: Option<&OsStr>) -> Output {
        let mut command = self.base_command(api_key);
        command.args([
            "ci",
            subcommand,
            "--foreground",
            "--environment",
            "staging",
            "--pipeline",
            "credential-regression",
            "--triggered-by",
            "manual",
            "--config-file",
            "mirrord.toml",
            "--no-telemetry",
            "--disable-version-check",
            "--",
        ]);
        if subcommand == "container" {
            command.args(["podman", "run", "unused-fixture-image"]);
        } else {
            command.arg("/bin/true");
        }
        timeout(Duration::from_secs(30), command.output())
            .await
            .expect("CI credential selection should not hang")
            .unwrap()
    }

    /// Runs `mirrord exec` with `env` added to its environment, which otherwise has no variable
    /// that marks a CI runner.
    async fn run_exec(&self, api_key: Option<&str>, env: &[(&str, &str)]) -> Output {
        let mut command = self.base_command(api_key.map(OsStr::new));
        command.envs(env.iter().copied()).args([
            "exec",
            "--config-file",
            "mirrord.toml",
            "--no-telemetry",
            "--disable-version-check",
            "--",
            "/bin/true",
        ]);
        timeout(Duration::from_secs(30), command.output())
            .await
            .expect("exec credential selection should not hang")
            .unwrap()
    }

    /// Adds `config` to the mirrord config that the CLI runs with.
    fn extend_config(&self, config: &str) {
        let path = self.directory.path().join("mirrord.toml");
        let extended = std::fs::read_to_string(&path).unwrap() + config;
        std::fs::write(path, extended).unwrap();
    }

    async fn run_port_forward(&self, api_key: Option<&str>) -> Output {
        let mut command = self.base_command(api_key.map(OsStr::new));
        command.args([
            "port-forward",
            "--config-file",
            "mirrord.toml",
            "--disable-version-check",
            "-L",
            "127.0.0.1:80",
        ]);
        timeout(Duration::from_secs(30), command.output())
            .await
            .expect("port-forward credential selection should not hang")
            .unwrap()
    }

    async fn run_session_stop(&self, stop_args: &[&str], api_key: Option<&str>) -> Output {
        let mut command = self.base_command(api_key.map(OsStr::new));
        command
            .args(["operator", "session", "stop"])
            .args(stop_args)
            .args(["--config-file", "mirrord.toml"]);
        timeout(Duration::from_secs(30), command.output())
            .await
            .expect("session stop credential selection should not hang")
            .unwrap()
    }

    fn base_command(&self, api_key: Option<&OsStr>) -> tokio::process::Command {
        let cli = runfile_program("cli/mirrord");

        let mut command = resolve_tokio_command(cli);
        command
            .current_dir(self.directory.path())
            .env_clear()
            .env("HOME", self.directory.path())
            .env("TMPDIR", self.directory.path().join("tmp"))
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            // The CLI reads its layer from the test's runfiles. Without `RUNFILES_DIR`, it would
            // look next to its own file, where Bazel only lays out the runfiles when it builds
            // `//mirrord/cli:cli` itself.
            .env(
                "RUNFILES_DIR",
                std::env::var_os("RUNFILES_DIR").expect("Bazel sets RUNFILES_DIR"),
            )
            .env("MIRRORD_PROGRESS_MODE", "off")
            .kill_on_drop(true);
        if let Some(api_key) = api_key {
            command.env("MIRRORD_CI_API_KEY", api_key);
        }
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[rstest]
#[case::automatic_credentials(false, false)]
#[case::expired_ordinary_credentials(false, true)]
#[case::provided_ci_key_without_capability(true, false)]
#[tokio::test]
async fn ci_commands_preserve_credentials_and_metadata(
    #[case] with_key: bool,
    #[case] cached_expired: bool,
) {
    let supported_features = if with_key {
        vec!["ExtendableUserCredentials"]
    } else {
        vec!["ExtendableUserCredentials", "KeylessCi"]
    };
    let fixture = Fixture::new(json!({"supported_features": supported_features})).await;
    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut certificate_params = CertificateParams::default();
    if cached_expired {
        certificate_params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        certificate_params.not_after = rcgen::date_time_ymd(2001, 1, 1);
    }
    let certificate = certificate_params.self_signed(&key_pair).unwrap();
    let credentials: Credentials = serde_json::from_value(json!({
        "certificate": certificate.pem(),
        "key_pair": key_pair.serialize_pem()
    }))
    .unwrap();
    if cached_expired {
        let credentials_dir = fixture.directory.path().join(".mirrord");
        std::fs::create_dir(&credentials_dir).unwrap();
        std::fs::write(
            credentials_dir.join("credentials"),
            serde_json::to_vec(&json!({
                "credentials": {"Y29yLTE3MzE=": &credentials},
                "signing_keys": {}
            }))
            .unwrap(),
        )
        .unwrap();
    }
    let supplied_certificate = credentials.as_ref().encode_der().unwrap();
    let encoded_key = CiApiKey::V1(credentials)
        .encode_as_url_safe_string()
        .unwrap();

    // The second command must reuse the ordinary cached credential, or keep using the supplied
    // key, while preserving explicit metadata in both command handlers.
    for subcommand in ["start", "container"] {
        let output = fixture
            .run_ci(subcommand, with_key.then_some(OsStr::new(&encoded_key)))
            .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success().not());
        assert!(stderr.contains(ADMISSION_ERROR), "{subcommand}: {stderr}");
    }

    let requests = fixture.requests.lock().await;
    assert!(requests.unexpected.is_empty(), "{:?}", requests.unexpected);
    assert_eq!(requests.operator_reads, 2);
    assert_eq!(requests.connections.len(), 2);
    let expected_certificate = if with_key {
        assert!(requests.credential_kinds.is_empty());
        assert!(
            fixture
                .directory
                .path()
                .join(".mirrord/credentials")
                .exists()
                .not()
        );
        supplied_certificate.as_slice()
    } else {
        assert_eq!(requests.credential_kinds, ["regular"]);
        requests.issued_certificate.as_deref().unwrap()
    };
    for (ci_info, sent_certificate) in &requests.connections {
        assert_eq!(ci_info["environment"], "staging");
        assert_eq!(ci_info["pipeline"], "credential-regression");
        assert_eq!(ci_info["triggeredBy"], "manual");
        assert_eq!(sent_certificate, expected_certificate);
    }
}

#[rstest]
#[case::capability_gated(Operator::Gated.feature_fields(), MISSING_KEY)]
#[case::capability_absent(
    json!({"supported_features": ["ExtendableUserCredentials"]}),
    OPERATOR_TOO_OLD
)]
#[case::legacy_discovery(
    json!({"features": ["ProxyApi"], "copy_target_enabled": true}),
    OPERATOR_TOO_OLD
)]
#[case::feature_fields_omitted(json!({}), OPERATOR_TOO_OLD)]
#[tokio::test]
async fn missing_ci_key_requires_advertised_capability(
    #[case] feature_fields: Value,
    #[case] error: &str,
) {
    let fixture = Fixture::new(feature_fields).await;
    for subcommand in ["start", "container"] {
        let output = fixture.run_ci(subcommand, None).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success().not());
        assert!(
            stderr.contains("MIRRORD_CI_API_KEY"),
            "{subcommand}: {stderr}"
        );
        for keyword in [MISSING_KEY, OPERATOR_TOO_OLD] {
            assert_eq!(
                stderr.contains(keyword),
                keyword == error,
                "{subcommand}, {keyword}: {stderr}"
            );
        }
    }

    let requests = fixture.requests.lock().await;
    assert_eq!(requests.operator_reads, 2);
    assert!(requests.credential_kinds.is_empty());
    assert!(requests.connections.is_empty());
    assert!(requests.unexpected.is_empty(), "{:?}", requests.unexpected);
    assert!(
        fixture
            .directory
            .path()
            .join(".mirrord/credentials")
            .exists()
            .not()
    );
}

#[rstest]
#[case::malformed(b"madeup", "format")]
#[case::damaged(b"mci-v1:madeup*madeup", "base64")]
#[case::empty(b"", "format")]
#[case::not_unicode(b"madeup\xffmadeup", "Unicode")]
#[tokio::test]
async fn malformed_ci_key_does_not_fall_back_to_ordinary_credentials(
    #[case] api_key: &[u8],
    #[case] cause: &str,
) {
    let fixture = Fixture::new(json!({
        "supported_features": ["ExtendableUserCredentials", "KeylessCi"]
    }))
    .await;
    for subcommand in ["start", "container"] {
        let output = fixture
            .run_ci(subcommand, Some(OsStr::from_bytes(api_key)))
            .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success().not());
        for keyword in ["MIRRORD_CI_API_KEY", "placeholder", cause] {
            assert!(stderr.contains(keyword), "{subcommand}: {stderr}");
        }
        assert!(
            stderr.contains("madeup").not(),
            "{subcommand} prints the key: {stderr}"
        );
    }

    let requests = fixture.requests.lock().await;
    assert_eq!(requests.operator_reads, 0);
    assert!(requests.credential_kinds.is_empty());
    assert!(requests.connections.is_empty());
    assert!(requests.unexpected.is_empty());
}

/// How the operator treats CI sessions without a key.
enum Operator {
    /// Its plan includes them.
    Keyless,

    /// Its plan doesn't include them, and it says so.
    Gated,
}

impl Operator {
    fn feature_fields(&self) -> Value {
        match self {
            Self::Keyless => {
                json!({"supported_features": ["ExtendableUserCredentials", "KeylessCi"]})
            }
            Self::Gated => json!({
                "supported_features": ["ExtendableUserCredentials"],
                "gated_features": [{"feature": "KeylessCi", "required_plan": "team"}]
            }),
        }
    }
}

/// What `mirrord exec` should do in a case of [`exec_starts_ci_session_on_ci_runner`].
enum ExecOutcome {
    CiSession,

    OrdinarySession,

    /// It fails because the key is missing, before it signs in to the operator, so it takes no
    /// seat.
    Refused,
}

const NO_RUNNER: &[(&str, &str)] = &[];
const RUNNER: &[(&str, &str)] = &[("CI", "true")];
const RUNNER_OPTED_OUT: &[(&str, &str)] = &[("CI", "true"), ("MIRRORD_CI_AUTO_DETECT", "false")];
const CONFIG_OPTED_OUT: &str = "[ci]\nauto_detect = false\n";

/// `mirrord exec` becomes a CI session on a CI runner, so that the runner takes no seat.
#[rstest]
#[case::keyless(Operator::Keyless, RUNNER, "", false, ExecOutcome::CiSession)]
#[case::gated(Operator::Gated, RUNNER, "", false, ExecOutcome::Refused)]
#[case::with_key(Operator::Gated, RUNNER, "", true, ExecOutcome::CiSession)]
#[case::env_opt_out(
    Operator::Keyless,
    RUNNER_OPTED_OUT,
    "",
    false,
    ExecOutcome::OrdinarySession
)]
#[case::config_opt_out(
    Operator::Keyless,
    RUNNER,
    CONFIG_OPTED_OUT,
    false,
    ExecOutcome::OrdinarySession
)]
#[case::no_runner(Operator::Keyless, NO_RUNNER, "", false, ExecOutcome::OrdinarySession)]
#[case::ci_false(Operator::Keyless, &[("CI", "false")], "", false, ExecOutcome::OrdinarySession)]
#[case::ci_zero(Operator::Keyless, &[("CI", "0")], "", false, ExecOutcome::OrdinarySession)]
#[case::ci_empty_with_generic_variable(
    Operator::Keyless,
    &[("CI", ""), ("BUILD_NUMBER", "1")],
    "",
    false,
    ExecOutcome::OrdinarySession
)]
#[case::ci_false_with_provider(
    Operator::Keyless,
    &[("CI", "false"), ("GITHUB_ACTIONS", "true")],
    "",
    false,
    ExecOutcome::CiSession
)]
#[tokio::test]
async fn exec_starts_ci_session_on_ci_runner(
    #[case] operator: Operator,
    #[case] env: &[(&str, &str)],
    #[case] extra_config: &str,
    #[case] with_key: bool,
    #[case] expected: ExecOutcome,
) {
    let fixture = Fixture::new(operator.feature_fields()).await;
    fixture.extend_config(extra_config);
    let api_key = with_key.then(|| ci_api_key().0);

    let output = fixture.run_exec(api_key.as_deref(), env).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not());

    let requests = fixture.requests.lock().await;
    assert!(requests.unexpected.is_empty(), "{:?}", requests.unexpected);

    match expected {
        ExecOutcome::CiSession => {
            assert_matches!(requests.connections.as_slice(), [(Value::Object(_), _)]);
        }
        ExecOutcome::OrdinarySession => {
            assert_matches!(requests.connections.as_slice(), [(Value::Null, _)]);
        }
        ExecOutcome::Refused => {
            assert!(stderr.contains(MISSING_KEY), "{stderr}");
            assert!(requests.credential_kinds.is_empty());
            assert!(requests.connections.is_empty());
        }
    }
}

#[rstest]
#[case::with_key(true)]
#[case::without_key(false)]
#[tokio::test]
async fn port_forward_uses_ci_key_only_when_provided(#[case] with_key: bool) {
    let fixture = Fixture::new(json!({
        "supported_features": ["ExtendableUserCredentials"]
    }))
    .await;
    let (encoded_key, supplied_certificate) = ci_api_key();

    let output = fixture
        .run_port_forward(with_key.then_some(encoded_key.as_str()))
        .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success().not());
    assert!(stderr.contains(ADMISSION_ERROR), "{stderr}");

    let requests = fixture.requests.lock().await;
    assert!(requests.unexpected.is_empty(), "{:?}", requests.unexpected);
    let [(ci_info, sent_certificate)] = requests.connections.as_slice() else {
        panic!("expected one connection: {:?}", requests.connections);
    };
    if with_key {
        assert!(requests.credential_kinds.is_empty());
        assert_eq!(sent_certificate, &supplied_certificate);
    } else {
        assert_eq!(requests.credential_kinds, ["regular"]);
        assert_eq!(Some(sent_certificate), requests.issued_certificate.as_ref());
        assert!(ci_info.is_null(), "{ci_info}");
    }
}

#[rstest]
#[case::with_key(true)]
#[case::without_key(false)]
#[tokio::test]
async fn session_stop_uses_ci_key_only_when_provided(#[case] with_key: bool) {
    let fixture = Fixture::new(json!({
        "supported_features": ["ExtendableUserCredentials"]
    }))
    .await;
    let (encoded_key, supplied_certificate) = ci_api_key();

    for stop_args in [["--id", "1"].as_slice(), ["--all"].as_slice()] {
        let output = fixture
            .run_session_stop(stop_args, with_key.then_some(encoded_key.as_str()))
            .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stop_args:?}: {stderr}");
    }

    let requests = fixture.requests.lock().await;
    assert!(requests.unexpected.is_empty(), "{:?}", requests.unexpected);
    assert_eq!(requests.session_deletes.len(), 2);
    let expected_certificate = if with_key {
        assert!(requests.credential_kinds.is_empty());
        supplied_certificate.as_slice()
    } else {
        assert_eq!(requests.credential_kinds, ["regular"]);
        requests.issued_certificate.as_deref().unwrap()
    };
    for sent_certificate in &requests.session_deletes {
        assert_eq!(sent_certificate, expected_certificate);
    }
}
