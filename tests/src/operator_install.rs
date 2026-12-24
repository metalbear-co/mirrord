//! End-to-end tests of `mirrord operator install` and `mirrord operator uninstall`.
//!
//! The operator that these tests install is cluster-wide, and every mirrord session in the
//! cluster finds and uses it. So only the `operator-install` nextest profile runs these tests, one
//! at a time and without other tests (see `.config/nextest.toml`). Each test first removes what an
//! earlier test could have left in the cluster, and a test that fails removes what it created (see
//! [`ResetOnFailure`]).
//!
//! The operator gets an API key that the MetalBear cloud would reject, so that no test starts a
//! trial. The cluster's DNS has no `metalbear.com`, so the operator can't send that key to the
//! cloud, where each rejection logs a warning in production (see [`assert_cloud_unreachable`]).
//! Without a license, the operator still serves its status.
#![cfg(test)]

use std::{collections::HashMap, ops::Not, process::ExitStatus, time::Duration};

use futures::future::join_all;
use k8s_openapi::api::{
    admissionregistration::v1::{ValidatingAdmissionPolicy, ValidatingAdmissionPolicyBinding},
    apps::v1::Deployment,
    core::v1::Pod,
};
use kube::{
    Api, Client, Config, ResourceExt,
    api::{DeleteParams, DynamicObject, ListParams, LogParams, PostParams},
    discovery::{Discovery, verbs},
    runtime::watcher,
};
use mirrord_command::resolve_tokio_command;
use mirrord_operator::crd::{MirrordOperatorCrd, OPERATOR_STATUS_NAME};
use mirrord_test_utils::run_command::run_mirrord;
use reqwest::StatusCode;
use rstest::rstest;
use tempfile::TempDir;

use crate::utils::{
    client::{KubeClient, kube_client},
    get_test_resource_label_map,
    images::PYTEST_IMAGE,
    random_string,
    resource_guard::ResourceGuard,
    watch::Watcher,
};

const API_KEY: &str = "mirrord-e2e-tests-invalid-api-key";

/// The env var of the operator Deployment that has the API key of the operator.
const API_KEY_ENV: &str = "OPERATOR_CLOUD_API_KEY";

/// The helm release that `mirrord operator install` attributes all objects to.
const RELEASE_NAME: &str = "mirrord-operator";

/// Has [`RELEASE_NAME`] on every object that the installation creates.
const RELEASE_NAME_ANNOTATION: &str = "meta.helm.sh/release-name";

/// The API group that the operator serves itself. Its objects are not stored in the cluster, and
/// the group is not available while the operator is down.
const OPERATOR_API_GROUP: &str = "operator.metalbear.co";

/// The label of the operator Deployment and its pods.
const OPERATOR_LABEL: (&str, &str) = ("app", "mirrord-operator");

/// Name of the admission policy and its binding that stop the operator pods from being created.
const DENY_OPERATOR_PODS: &str = "mirrord-e2e-deny-operator-pods";

/// The message of the admission policy when it denies a pod.
const DENIED_MESSAGE: &str = "denied by the e2e tests";

/// The hosts of the MetalBear cloud that the released operator has compiled in: its key exchange
/// and license, and its telemetry.
const CLOUD_HOSTS: [&str; 2] = ["app.metalbear.com", "analytics.metalbear.com"];

/// Looks up each host after its first three arguments, which are [`LOOKUP_NO_SUCH_NAME`],
/// [`LOOKUP_FAILED`] and [`LOOKUP_RESOLVED`], so the codes have one source. Exits with
/// [`LOOKUP_NO_SUCH_NAME`] when the DNS answers that no host exists, and otherwise prints the first
/// host that doesn't get that answer, then exits with [`LOOKUP_RESOLVED`] when it resolves or with
/// [`LOOKUP_FAILED`] when its lookup fails another way, like a DNS server that doesn't answer. Any
/// other code means the program itself failed, like Python raising another error or the container
/// being killed.
const CLOUD_LOOKUP: &str = r#"
import socket, sys
no_such_name, failed, resolved = map(int, sys.argv[1:4])
for host in sys.argv[4:]:
    try:
        socket.getaddrinfo(host, 443)
    except socket.gaierror as error:
        if error.errno == socket.EAI_NONAME:
            continue
        print(f"{host}: {error}", file=sys.stderr)
        sys.exit(failed)
    print(host, file=sys.stderr)
    sys.exit(resolved)
sys.exit(no_such_name)
"#;

/// The exit codes of [`CLOUD_LOOKUP`]. None is 0, which a program that ends normally gives, 1,
/// which Python gives on an uncaught exception, or 2, which Python gives on a command-line error,
/// so only the lookups themselves can pass the check.
const LOOKUP_NO_SUCH_NAME: i32 = 3;
const LOOKUP_RESOLVED: i32 = 4;
const LOOKUP_FAILED: i32 = 5;

/// How long the pod of [`CLOUD_LOOKUP`] may take to finish, which covers pulling its image on a
/// node that doesn't have it yet, and a resolver that waits for a DNS server that doesn't answer.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(120);

/// The container of the pod that runs [`CLOUD_LOOKUP`]. A sidecar injector can add others next to
/// it, so the check reads only this one.
const LOOKUP_CONTAINER: &str = "main";

/// Lets the install that cannot succeed fail after it checks the operator one time.
const SHORT_READY_TIMEOUT: &str = "0s";

/// The result of a `mirrord operator` command that has finished.
struct Output {
    status: ExitStatus,
    stdout: String,
    /// With all whitespace changed to single spaces, since the error report is wrapped to the
    /// width of a terminal.
    stderr: String,
}

impl Output {
    fn assert_success(&self) {
        assert!(
            self.status.success(),
            "the command failed with {}: {}",
            self.status,
            self.stderr
        );
    }
}

async fn mirrord_operator(args: &[&str]) -> Output {
    let env = HashMap::from([
        ("MIRRORD_TELEMETRY", "false"),
        ("MIRRORD_PROGRESS_MODE", "off"),
        ("MIRRORD_CHECK_VERSION", "false"),
    ]);

    let mut process = run_mirrord([&["operator"], args].concat(), env, None).await;
    let status = process.wait().await;
    let stderr = process.get_stderr().await;

    Output {
        status,
        stdout: process.get_stdout().await,
        stderr: stderr.split_whitespace().collect::<Vec<_>>().join(" "),
    }
}

async fn install(args: &[&str]) -> Output {
    mirrord_operator(&[&["install", "--api-key", API_KEY, "--yes"], args].concat()).await
}

async fn uninstall() -> Output {
    mirrord_operator(&["uninstall", "--yes"]).await
}

/// Describes each object in the cluster that belongs to the [`RELEASE_NAME`] helm release, which
/// are the objects that the installation created.
async fn release_objects(client: &Client) -> Vec<String> {
    let discovery = Discovery::new(client.clone())
        .exclude(&[OPERATOR_API_GROUP])
        .run_aggregated()
        .await
        .unwrap();

    let lists = discovery
        .groups()
        .flat_map(|group| group.recommended_resources())
        .filter(|(_, capabilities)| capabilities.supports_operation(verbs::LIST))
        .map(|(resource, _)| async move {
            let list = match Api::<DynamicObject>::all_with(client.clone(), &resource)
                .list_metadata(&ListParams::default())
                .await
            {
                Ok(list) => list,
                // Discovery can still list the resources of a CRD that was just deleted.
                Err(kube::Error::Api(status)) if status.code == StatusCode::NOT_FOUND => {
                    return Vec::new();
                }
                Err(error) => panic!("failed to list {}: {error}", resource.plural),
            };

            list.items
                .into_iter()
                .filter(|object| {
                    object
                        .annotations()
                        .get(RELEASE_NAME_ANNOTATION)
                        .is_some_and(|release| release == RELEASE_NAME)
                })
                .map(|object| {
                    format!(
                        "{} {}/{}",
                        resource.kind,
                        object.namespace().unwrap_or_default(),
                        object.name_any()
                    )
                })
                .collect::<Vec<_>>()
        });

    join_all(lists).await.concat()
}

async fn operator_status(client: &Client) -> kube::Result<MirrordOperatorCrd> {
    Api::<MirrordOperatorCrd>::all(client.clone())
        .get(OPERATOR_STATUS_NAME)
        .await
}

/// Runs `program`, which can run helm, with the helm configuration, cache and data in a temporary
/// directory, so that `helm repo add` does not change the helm repositories of the user.
async fn run_with_helm(program: &str, args: &[&str]) {
    let helm_home = TempDir::new().unwrap();
    let output = resolve_tokio_command(program)
        .args(args)
        .env("HELM_CONFIG_HOME", helm_home.path().join("config"))
        .env("HELM_CACHE_HOME", helm_home.path().join("cache"))
        .env("HELM_DATA_HOME", helm_home.path().join("data"))
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "`{program} {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Removes everything that a test can create in the cluster.
async fn reset(client: &Client) {
    allow_operator_pods(client).await;
    run_with_helm(
        "helm",
        &["uninstall", RELEASE_NAME, "--ignore-not-found", "--wait"],
    )
    .await;
    uninstall().await.assert_success();
}

/// Runs [`reset`] when the test fails, so that the operator and the admission policy do not stay
/// in the cluster, where they make all mirrord sessions fail. Does not keep them for
/// [`PRESERVE_FAILED_ENV_NAME`](crate::utils::PRESERVE_FAILED_ENV_NAME), since the next test,
/// or the next try of this test, removes them when it starts.
///
/// The cluster is reset in a new runtime, since the runtime of the test is blocked while this is
/// dropped.
struct ResetOnFailure(Config);

impl Drop for ResetOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking().not() {
            return;
        }

        let config = self.0.clone();
        let _ = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to create a tokio runtime")
                .block_on(async { reset(&KubeClient::try_from(config).unwrap()).await })
        })
        .join();
    }
}

/// Resets the cluster for a new test.
async fn start_test(kube_client: KubeClient) -> (Client, ResetOnFailure) {
    let client = kube_client.get_client();
    if assert_operators_from_tests(&client).await {
        // The check can panic before `ResetOnFailure` exists, so `reset` goes first: an operator
        // that an earlier run left behind, and that may already call the cloud, is then gone.
        reset(&client).await;
        assert_cloud_unreachable(&kube_client).await;
    } else {
        // With no operator to remove, the check goes first, so a cluster that resolves the cloud
        // loses none of its mirrord policies and profiles to `reset`.
        assert_cloud_unreachable(&kube_client).await;
        reset(&client).await;
    }

    (client, ResetOnFailure(kube_client.get_config()))
}

/// Panics, before anything is deleted, if the cluster has an operator that these tests did not
/// install, since [`reset`] removes the operator with all mirrord policies and profiles of the
/// cluster. Every operator that the tests install has [`API_KEY`], also after helm adopts it.
///
/// Returns whether the cluster has an operator, which is then one that the tests installed.
async fn assert_operators_from_tests(client: &Client) -> bool {
    let (label, value) = OPERATOR_LABEL;
    let deployments = Api::<Deployment>::all(client.clone())
        .list(&ListParams::default().labels(&format!("{label}={value}")))
        .await
        .unwrap();

    for deployment in &deployments.items {
        let api_key = deployment
            .spec
            .iter()
            .flat_map(|spec| spec.template.spec.iter())
            .flat_map(|spec| &spec.containers)
            .flat_map(|container| container.env.iter().flatten())
            .find(|env| env.name == API_KEY_ENV)
            .and_then(|env| env.value.as_deref());
        assert_eq!(
            api_key,
            Some(API_KEY),
            "Deployment {}/{} is an operator that these tests did not install. The tests remove \
            the operator, so run them only in a cluster for tests.",
            deployment.namespace().unwrap_or_default(),
            deployment.name_any(),
        );
    }

    !deployments.items.is_empty()
}

/// Panics, before the test installs anything, unless a pod in the cluster gets "no such name" for
/// each of [`CLOUD_HOSTS`].
///
/// The tests install the released operator, which exchanges its API key with the MetalBear cloud
/// that it has compiled in. The cloud rejects the tests' key and logs a warning for it in
/// production. The setup of `//tests:e2e_operator_install` blocks the cloud's zone in the
/// cluster's DNS (`tests/scripts/block_metalbear_cloud.py`), but no setup runs with the cluster
/// runtime `none`, so this checks the effect in every cluster.
async fn assert_cloud_unreachable(kube_client: &KubeClient) {
    let name = format!("mirrord-e2e-cloud-lookup-{}", random_string());
    let hosts = CLOUD_HOSTS.join(", ");
    let codes = [LOOKUP_NO_SUCH_NAME, LOOKUP_FAILED, LOOKUP_RESOLVED].map(|code| code.to_string());
    let command = ["python3", "-c", CLOUD_LOOKUP]
        .into_iter()
        .chain(codes.iter().map(String::as_str))
        .chain(CLOUD_HOSTS)
        .collect::<Vec<_>>();
    let pod = serde_json::from_value::<Pod>(serde_json::json!({
        "metadata": {
            "name": name,
            "labels": get_test_resource_label_map(),
            // Keeps Istio's sidecar off the pod, so its DNS proxy, where the mesh turns that on,
            // can't answer the lookup instead of the cluster's DNS.
            "annotations": { "sidecar.istio.io/inject": "false" },
        },
        "spec": {
            "restartPolicy": "Never",
            "containers": [{
                "name": LOOKUP_CONTAINER,
                "image": PYTEST_IMAGE,
                "command": command,
            }],
        },
    }))
    .unwrap();
    let pods = Api::<Pod>::default_namespaced(kube_client.get_client());
    // Deletes the pod when this returns or panics, since `reset` doesn't.
    let (_guard, _) = ResourceGuard::create(pods.clone(), &pod, true, kube_client.get_config())
        .await
        .unwrap();

    let config = watcher::Config {
        field_selector: Some(format!("metadata.name={name}")),
        ..Default::default()
    };
    // Waits for the lookup container rather than for the pod to succeed, which a sidecar keeps
    // from happening. A pod that fails, like one that the node rejects, ends the wait too.
    let mut finished = Watcher::new(pods.clone(), config, |pods| {
        pods.values().any(|pod| {
            let phase = pod
                .status
                .as_ref()
                .and_then(|status| status.phase.as_deref());
            lookup_exit_code(pod).is_some() || phase == Some("Failed")
        })
    });
    if tokio::time::timeout(LOOKUP_TIMEOUT, finished.run())
        .await
        .is_err()
    {
        let status = pods.get(&name).await.ok().and_then(|pod| pod.status);
        panic!("pod {name}, which looks up {hosts}, did not finish in time: {status:?}");
    }

    let pod = pods.get(&name).await.unwrap();
    let Some(exit_code) = lookup_exit_code(&pod) else {
        panic!(
            "Pod {name}, which looks up {hosts}, failed before the lookup ran: {:?}",
            pod.status
        );
    };
    if exit_code == LOOKUP_NO_SUCH_NAME {
        return;
    }
    let log_params = LogParams {
        container: Some(LOOKUP_CONTAINER.to_owned()),
        ..Default::default()
    };
    let logs = pods.logs(&name, &log_params).await.unwrap_or_else(|error| {
        format!("one of {hosts} (the pod's logs could not be read: {error})")
    });
    match exit_code {
        LOOKUP_RESOLVED => panic!(
            "The cluster resolves {}, so the operator that these tests install could send its \
            rejected API key to the MetalBear cloud, which logs a warning for it in production. \
            Run the tests with `bazel test //tests:e2e_operator_install` on kind or minikube, \
            whose setup blocks the zone, or make this cluster's DNS answer that no name under \
            `metalbear.com` exists.",
            logs.trim()
        ),
        LOOKUP_FAILED => {
            panic!("Pod {name} could not check {hosts}, the lookup failed: {logs}")
        }
        other => {
            panic!("Pod {name} could not check {hosts}, its program failed ({other}): {logs}")
        }
    }
}

/// The exit code of [`LOOKUP_CONTAINER`] in `pod`, once it has finished.
fn lookup_exit_code(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .iter()
        .flatten()
        .find(|container| container.name == LOOKUP_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|terminated| terminated.exit_code)
}

/// Makes the cluster reject new operator pods, so that the operator can't become ready.
///
/// Returns when the cluster enforces the policy, which it does not do right after the policy is
/// created.
async fn deny_operator_pods(client: &Client) {
    let (label, value) = OPERATOR_LABEL;
    let policy = serde_json::from_value::<ValidatingAdmissionPolicy>(serde_json::json!({
        "metadata": { "name": DENY_OPERATOR_PODS },
        "spec": {
            "failurePolicy": "Fail",
            "matchConstraints": {
                "objectSelector": { "matchLabels": { label: value } },
                "resourceRules": [{
                    "apiGroups": [""],
                    "apiVersions": ["v1"],
                    "operations": ["CREATE"],
                    "resources": ["pods"],
                }],
            },
            "validations": [{ "expression": "false", "message": DENIED_MESSAGE }],
        },
    }))
    .unwrap();
    let binding = serde_json::from_value::<ValidatingAdmissionPolicyBinding>(serde_json::json!({
        "metadata": { "name": DENY_OPERATOR_PODS },
        "spec": { "policyName": DENY_OPERATOR_PODS, "validationActions": ["Deny"] },
    }))
    .unwrap();
    Api::all(client.clone())
        .create(&PostParams::default(), &policy)
        .await
        .unwrap();
    Api::all(client.clone())
        .create(&PostParams::default(), &binding)
        .await
        .unwrap();

    let pod = serde_json::from_value::<Pod>(serde_json::json!({
        "metadata": { "name": "mirrord-e2e-denied-pod", "labels": { label: value } },
        "spec": { "containers": [{ "name": "main", "image": "busybox" }] },
    }))
    .unwrap();
    let dry_run = PostParams {
        dry_run: true,
        field_manager: None,
    };
    let pods = Api::<Pod>::default_namespaced(client.clone());
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match pods.create(&dry_run, &pod).await {
                Ok(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                Err(kube::Error::Api(status)) if status.message.contains(DENIED_MESSAGE) => {
                    return;
                }
                Err(error) => panic!("failed to check the admission policy: {error}"),
            }
        }
    })
    .await
    .expect("the cluster did not enforce the admission policy in time");
}

async fn allow_operator_pods(client: &Client) {
    for result in [
        Api::<ValidatingAdmissionPolicyBinding>::all(client.clone())
            .delete(DENY_OPERATOR_PODS, &DeleteParams::default())
            .await
            .map(drop),
        Api::<ValidatingAdmissionPolicy>::all(client.clone())
            .delete(DENY_OPERATOR_PODS, &DeleteParams::default())
            .await
            .map(drop),
    ] {
        match result {
            Ok(()) => {}
            Err(kube::Error::Api(status)) if status.code == StatusCode::NOT_FOUND => {}
            Err(error) => panic!("failed to delete the admission policy: {error}"),
        }
    }
}

#[rstest]
#[tokio::test]
async fn uninstall_removes_installation(#[future] kube_client: KubeClient) {
    let (client, _reset) = start_test(kube_client.await).await;

    install(&[]).await.assert_success();
    operator_status(&client).await.unwrap();
    assert!(release_objects(&client).await.is_empty().not());

    uninstall().await.assert_success();
    let leftovers = release_objects(&client).await;
    assert!(leftovers.is_empty(), "{leftovers:?}");

    install(&[]).await.assert_success();
    operator_status(&client).await.unwrap();

    uninstall().await.assert_success();
}

#[rstest]
#[tokio::test]
async fn uninstall_removes_failed_installation(#[future] kube_client: KubeClient) {
    let (client, _reset) = start_test(kube_client.await).await;
    deny_operator_pods(&client).await;

    let output = install(&["--ready-timeout", SHORT_READY_TIMEOUT]).await;
    assert!(output.status.success().not());
    let error = format!("the operator did not become ready within {SHORT_READY_TIMEOUT}");
    assert!(output.stderr.contains(&error), "{}", output.stderr);
    assert!(release_objects(&client).await.is_empty().not());

    uninstall().await.assert_success();
    let leftovers = release_objects(&client).await;
    assert!(leftovers.is_empty(), "{leftovers:?}");

    allow_operator_pods(&client).await;
    install(&[]).await.assert_success();
    operator_status(&client).await.unwrap();

    uninstall().await.assert_success();
}

#[rstest]
#[tokio::test]
async fn install_refuses_registered_operator(#[future] kube_client: KubeClient) {
    let (client, _reset) = start_test(kube_client.await).await;

    install(&[]).await.assert_success();
    let version = operator_status(&client)
        .await
        .unwrap()
        .spec
        .operator_version;

    let output = install(&[]).await;
    assert!(output.status.success().not());
    let error = format!("mirrord operator {version} is already installed in namespace `mirrord`");
    assert!(output.stderr.contains(&error), "{}", output.stderr);

    uninstall().await.assert_success();
}

#[rstest]
#[tokio::test]
async fn helm_adopts_installation(#[future] kube_client: KubeClient) {
    let (client, _reset) = start_test(kube_client.await).await;

    let output = install(&[]).await;
    output.assert_success();
    assert!(output.stdout.contains("helm").not(), "{}", output.stdout);
    let deployments = Api::<Deployment>::namespaced(client.clone(), "mirrord")
        .list(&ListParams::default().labels(&format!("{}={}", OPERATOR_LABEL.0, OPERATOR_LABEL.1)))
        .await
        .unwrap();
    let chart = deployments
        .items
        .first()
        .and_then(|deployment| deployment.labels().get("helm.sh/chart"))
        .expect("the operator Deployment has a chart label")
        .clone();
    let chart_version = chart.strip_prefix("mirrord-operator-").unwrap();
    let commands = format!(
        "helm repo add metalbear https://metalbear-co.github.io/charts\n\
        helm install {RELEASE_NAME} metalbear/mirrord-operator --version {chart_version} \
        --set cloud.apiKey.key={API_KEY}"
    );

    run_with_helm("sh", &["-ec", &commands]).await;
    operator_status(&client).await.unwrap();

    // helm only removes the objects of its release, so nothing is left if it adopted them all.
    run_with_helm("helm", &["uninstall", RELEASE_NAME, "--wait"]).await;
    let leftovers = release_objects(&client).await;
    assert!(leftovers.is_empty(), "{leftovers:?}");
}
