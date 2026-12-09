//! Interactive wizard that generates a skeleton `mirrord-up.yaml`.
//!
//! The wizard prompts for a small, curated subset of the full schema and
//! writes the result as YAML. It picks each service's target from the
//! cluster of the kube context that `mirrord up` falls back on.
//!
//! Keep the prompt set deliberately small: ask only for what has no good
//! default. The `mirrord wizard` GUI asks the same questions with the same
//! wording, so keep the two in sync. Both render with [`render_skeleton`] and
//! take the modes from [`ServiceMode`] (see `modes`).
//!
//! The generated YAML is produced by serializing the assembled [`UpConfig`]
//! with `serde_yaml` and then dropping the entries that are left at their
//! default (see [`remove_defaults`]), so the skeleton contains only the
//! fields the user actually set.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    ops::Not,
    path::{Path, PathBuf},
};

use inquire::{Confirm, MultiSelect, Select, Text, validator::Validation};
use miette::Diagnostic;
use mirrord_config::target::{Target, TargetDisplay};
use mirrord_kube::{
    api::kubernetes::create_kube_config, error::KubeApiError,
    resolved::ResolvedTarget as KubeResolvedTarget,
};
use modes::MODES_DOCS_URL;
pub use skeleton::{
    PickedService, PickedWorkload, SkeletonError, render_skeleton, service_name_for,
};
use thiserror::Error;

use crate::{
    PickedTarget, UpError,
    config::{CommonConfig, ServiceConfig, ServiceMode, UpConfig},
    list_namespaces, list_workloads, pick_workload, prompt,
    workloads::Lister,
};

mod modes;
mod skeleton;

/// Errors produced by the `mirrord up init` wizard.
#[derive(Debug, Error, Diagnostic)]
pub enum InitError {
    /// Querying the cluster or prompting the user failed.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Up(#[from] UpError),

    /// Failed to write the generated config file.
    #[error("failed to write config file: {0}")]
    Io(#[from] std::io::Error),

    /// The picks make no valid config.
    #[error(transparent)]
    #[diagnostic(transparent)]
    Skeleton(#[from] SkeletonError),
}

/// Serializing a config to YAML failed.
#[derive(Debug, Error, Diagnostic)]
pub enum RenderError {
    /// Converting to a YAML value failed.
    #[error("failed to render config: {0}")]
    YamlDeser(#[from] serde_yaml::Error),

    /// Writing the YAML value failed.
    #[error("failed to render config: {0}")]
    YamlSer(#[from] serde_saphyr::ser::Error),
}

/// The cluster that the wizard picks targets from.
struct Cluster {
    client: kube::Client,
    namespaces: Vec<String>,
}

impl Cluster {
    /// Connects to `context`, or the kubeconfig's current context. Listing the
    /// namespaces here stops the wizard before it asks anything when the
    /// cluster is unreachable.
    async fn connect(context: Option<String>) -> Result<Self, UpError> {
        let kube_config = create_kube_config(None, None::<&str>, context).await?;
        let client = kube::Client::try_from(kube_config).map_err(KubeApiError::from)?;
        let namespaces = list_namespaces(&client).await?;
        Ok(Self { client, namespaces })
    }
}

/// Run the wizard end-to-end: prompt, render, preview, write.
///
/// Targets come from `context`, or the kubeconfig's current one when `None`.
/// Pass the global `kube_context`, which the file runs against and the GUI
/// lists from.
pub async fn run_wizard(default_output: PathBuf, context: Option<String>) -> Result<(), InitError> {
    println!("Welcome to `mirrord up init`. This wizard generates a skeleton mirrord-up.yaml.\n");

    let cluster = Cluster::connect(context).await?;

    let mut services: Vec<PickedService> = Vec::new();
    loop {
        match prompt_service(&cluster, &services).await {
            Ok(service) => services.push(service),
            // A service can end with nothing to pick, or with Esc. That must
            // not throw away the services that are done, so the user goes on
            // to the next question. Ctrl-C still ends the wizard.
            Err(InitError::Up(error))
                if services.is_empty().not()
                    && matches!(
                        error,
                        UpError::Inquire(inquire::InquireError::OperationInterrupted)
                    )
                    .not() =>
            {
                println!("The service was not added: {error}");
            }
            Err(error) => return Err(error),
        }
        if prompt(|| {
            Confirm::new("Add another service?")
                .with_default(false)
                .prompt()
        })
        .await?
        .not()
        {
            break;
        }
    }

    let rendered = render_skeleton(&services, cluster.client.default_namespace())?;

    println!("\n--- Preview ---\n{rendered}");

    let Some(path) = prompt(move || prompt_output_path(&default_output)).await? else {
        println!("No file written.");
        return Ok(());
    };

    tokio::fs::write(&path, &rendered).await?;
    println!("Wrote {}.", path.display());
    Ok(())
}

/// Asks whether to save the config and where. Returns `None` when the user
/// does not want to save it.
fn prompt_output_path(default_output: &Path) -> Result<Option<PathBuf>, inquire::InquireError> {
    if Confirm::new("Save configuration to a file?")
        .with_default(true)
        .prompt()?
        .not()
    {
        return Ok(None);
    }

    loop {
        let path: PathBuf = Text::new("Enter filename:")
            .with_default(&default_output.to_string_lossy())
            .prompt()?
            .trim()
            .into();

        if path.exists()
            && Confirm::new(&format!("{} exists. Overwrite?", path.display()))
                .with_default(false)
                .prompt()?
                .not()
        {
            continue;
        }

        return Ok(Some(path));
    }
}

async fn prompt_service(
    cluster: &Cluster,
    existing: &[PickedService],
) -> Result<PickedService, InitError> {
    let mode = prompt(prompt_mode).await?;
    let (name, picked) = prompt_target(cluster, mode, existing).await?;
    // A targetless service has no incoming traffic, so it is not asked about
    // filters and ports.
    let (target, header_filter, ignore_ports) = match picked {
        PickedTarget::Targetless => (None, None, BTreeSet::new()),
        PickedTarget::Workload { target, namespace } => {
            let (header_filter, ignore_ports) =
                prompt_traffic(&cluster.client, mode, &target, &namespace).await?;
            let target = PickedWorkload {
                path: target.to_string(),
                namespace,
            };
            (Some(target), header_filter, ignore_ports)
        }
    };
    let (command, directory) = prompt(prompt_run).await?;

    Ok(PickedService {
        name,
        mode,
        target,
        header_filter,
        ignore_ports,
        command,
        directory,
    })
}

/// The workloads the target question lists for `mode`. The `mirrord ui`
/// server serves these to the GUI.
pub async fn list_workloads_for_mode(
    client: &kube::Client,
    namespace: &str,
    mode: ServiceMode,
) -> Result<Vec<String>, UpError> {
    list_workloads(client, namespace, mode.target_kinds()).await
}

/// Picks the target of a service from the cluster, and names the service
/// after it. A targetless service has nothing to be named after, so the user
/// names it.
async fn prompt_target(
    cluster: &Cluster,
    mode: ServiceMode,
    existing: &[PickedService],
) -> Result<(String, PickedTarget), InitError> {
    let picked = pick_workload(
        Lister::Kube(&cluster.client),
        &cluster.namespaces,
        mode.target_kinds(),
        mode.allows_targetless(),
    )
    .await?;

    let name = match &picked {
        PickedTarget::Workload { target, .. } => {
            let name = service_name_for(target.name(), |name| {
                existing.iter().any(|service| service.name == name)
            });
            println!("Service name: {name}");
            name
        }
        PickedTarget::Targetless => {
            let existing: Vec<String> = existing.iter().map(|s| s.name.clone()).collect();
            prompt(move || {
                Text::new("Service name:")
                    .with_validator(move |s: &str| {
                        let t = s.trim();
                        if t.is_empty() {
                            Ok(Validation::Invalid("name cannot be empty".into()))
                        } else if existing.iter().any(|name| name == t) {
                            Ok(Validation::Invalid(
                                "a service with that name already exists".into(),
                            ))
                        } else {
                            Ok(Validation::Valid)
                        }
                    })
                    .prompt()
            })
            .await?
            .trim()
            .to_owned()
        }
    };

    Ok((name, picked))
}

/// A [`ServiceMode`] as an option of the mode prompt, with its label and its
/// description.
///
/// `Select` shows each option with its `Display`, and it has no field for a
/// description, so the description goes on indented lines under the label,
/// like the text under the title of a card in the GUI. A terminal of 80
/// columns would break the long description in the middle of a word, so it is
/// wrapped at 76 columns.
struct ModeChoice(ServiceMode);

impl fmt::Display for ModeChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = self.0;
        let options = textwrap::Options::new(76)
            .initial_indent("    ")
            .subsequent_indent("    ");
        write!(f, "{}", mode.label())?;
        if mode.is_recommended() {
            write!(f, " (recommended)")?;
        }
        write!(f, "\n{}", textwrap::fill(mode.description(), options))
    }
}

fn prompt_mode() -> Result<ServiceMode, inquire::InquireError> {
    let choices = ServiceMode::OFFERED.map(ModeChoice).into();

    let choice = Select::new("How do you want to interact with remote traffic?", choices)
        .with_formatter(&|choice| choice.value.0.to_string())
        .prompt()?;
    Ok(choice.0)
}

/// Asks for the HTTP filter and the ports to ignore, only when the user wants
/// to set them. The defaults fit most services, so the question defaults to
/// no.
async fn prompt_traffic(
    client: &kube::Client,
    mode: ServiceMode,
    target: &Target,
    namespace: &str,
) -> Result<(Option<String>, BTreeSet<u16>), InitError> {
    let message = mode.traffic_question();
    let help = format!("{} See {MODES_DOCS_URL}", mode.traffic_default());
    if prompt(move || {
        Confirm::new(message)
            .with_default(false)
            .with_help_message(&help)
            .prompt()
    })
    .await?
    .not()
    {
        return Ok(Default::default());
    }

    let header_filter = if mode.uses_http_filter() {
        prompt(prompt_http_filter).await?
    } else {
        None
    };

    let detected = match detect_ports(client, target, namespace).await {
        Ok(ports) => {
            if ports.is_empty() {
                println!("No ports were detected on the target.");
            }
            ports
        }
        Err(error) => {
            println!("Could not detect the ports of {target} ({error}).");
            BTreeSet::new()
        }
    };
    let ignore_ports = prompt(move || prompt_ignore_ports(detected)).await?;

    Ok((header_filter, ignore_ports))
}

/// Blank keeps the default session-key filter.
fn prompt_http_filter() -> Result<Option<String>, inquire::InquireError> {
    let s = Text::new("HTTP header filter (regex; blank for auto session-key filter):")
        .with_help_message("Example: `session-id: my-session-identifier`")
        .prompt()?;

    Ok(match s.trim() {
        "" => None,
        hf => Some(hf.to_owned()),
    })
}

/// Parses a comma-separated list of u16 ports. Whitespace and empty entries
/// are ignored. On failure, the error is the user-facing message naming the
/// offending token.
fn parse_ports(s: &str) -> Result<BTreeSet<u16>, String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| p.is_empty().not())
        .map(|p| {
            p.parse::<u16>()
                .map_err(|_| format!("`{p}` is not a valid u16 port"))
        })
        .collect()
}

/// The container ports in the pod template of `target`, only of its container
/// when it names one. The `mirrord ui` server serves these to the GUI.
pub async fn detect_ports(
    client: &kube::Client,
    target: &Target,
    namespace: &str,
) -> Result<BTreeSet<u16>, UpError> {
    let resolved = KubeResolvedTarget::new(client, target, Some(namespace)).await?;
    let Some(pod_spec) = resolved.resolve_pod_spec(client).await? else {
        return Ok(BTreeSet::new());
    };

    Ok(pod_spec
        .containers
        .iter()
        .filter(|container| {
            resolved
                .container()
                .is_none_or(|name| container.name == name)
        })
        .flat_map(|container| container.ports.iter().flatten())
        .filter_map(|port| u16::try_from(port.container_port).ok())
        .collect())
}

/// Asks which of the `detected` ports to intercept, and then for other ports
/// to ignore. Returns the detected ports that the user did not select and the
/// other ports, which go to `ignore_ports`.
///
/// `ignore_ports` only names the ports to leave alone: every other port that
/// the local process listens on is intercepted. A port that the target does
/// not declare, like a metrics port, can only be left alone with the second
/// question.
fn prompt_ignore_ports(detected: BTreeSet<u16>) -> Result<BTreeSet<u16>, inquire::InquireError> {
    let mut ignored = BTreeSet::new();

    let message = if detected.is_empty() {
        "Ports to ignore (comma-separated, blank for none):"
    } else {
        let intercepted = MultiSelect::new(
            "Ports to intercept (detected on the target):",
            detected.iter().copied().collect(),
        )
        .with_all_selected_by_default()
        .with_help_message(
            "↑↓ to move, space to select, enter to confirm. The detected ports that you do not select are ignored.",
        )
        .prompt()?;
        ignored.extend(
            detected
                .into_iter()
                .filter(|port| intercepted.contains(port).not()),
        );
        "Other ports to ignore (comma-separated, blank for none):"
    };

    let s = Text::new(message)
        .with_validator(|s: &str| match parse_ports(s) {
            Ok(_) => Ok(Validation::Valid),
            Err(e) => Ok(Validation::Invalid(e.into())),
        })
        .prompt()?;
    ignored.extend(parse_ports(&s).expect("validated above"));

    Ok(ignored)
}

/// The run type is not asked: `exec` fits most services, and the docs tell
/// container users to set `run.type`.
fn prompt_run() -> Result<(String, Option<String>), inquire::InquireError> {
    let command = Text::new("Local command (e.g. `go run ./cmd/api`):")
        .with_validator(|s: &str| {
            if s.split_whitespace().next().is_none() {
                Ok(Validation::Invalid("command cannot be empty".into()))
            } else {
                Ok(Validation::Valid)
            }
        })
        .prompt()?;

    let directory = match Text::new("Working directory (blank for the current directory):")
        .with_help_message(
            "Relative to the directory of mirrord-up.yaml. Set it when the service is in a subdirectory, e.g. in a monorepo.",
        )
        .prompt()?
        .trim()
    {
        "" => None,
        path => Some(path.to_owned()),
    };

    Ok((command, directory))
}

/// Serializes the wizard's [`UpConfig`] to a minimal YAML skeleton.
///
/// `serde_yaml` emits every field, including `null` for the many unset
/// `Option`s in the shared `EnvConfig`/`HttpFilterConfig` types, and fields
/// left at their default, like `skip: false`. [`remove_defaults`] strips those
/// so the output only contains what the user actually set. We can't suppress
/// them at the type level: the `Option`s are in types shared with the rest of
/// `mirrord-config` (config sent to child processes, analytics, schema), and a
/// `skip_serializing_if` on a defaulted field also drops its `default` from
/// the JSON schema.
///
/// The `command` and `ignore_ports` lists are rendered inline (`[a, b]`)
/// rather than as block sequences - see [`inline_lists`].
///
/// Services are sorted by name, since `HashMap` order changes between runs.
fn render_yaml(cfg: &UpConfig) -> Result<String, RenderError> {
    let mut value = serde_yaml::to_value(cfg)?;

    // What serde fills in for the absent fields of the file, and of a service
    // that sets only its required field.
    let defaults = serde_yaml::to_value(UpConfig {
        common: CommonConfig::default(),
        modes: Default::default(),
        services: HashMap::new(),
    })?;
    remove_defaults(&mut value, &defaults);
    let service_defaults =
        serde_yaml::to_value(serde_yaml::from_str::<ServiceConfig>("run: {command: []}")?)?;
    if let Some(serde_yaml::Value::Mapping(services)) = value.get_mut("services") {
        for (_, service) in services.iter_mut() {
            remove_defaults(service, &service_defaults);
        }
        let mut sorted: Vec<_> = std::mem::take(services).into_iter().collect();
        sorted.sort_by(|(a, _), (b, _)| a.as_str().cmp(&b.as_str()));
        *services = sorted.into_iter().collect();
    }

    let mut flows = Vec::new();
    inline_lists(&mut value, &mut flows);

    let mut yaml = serde_saphyr::to_string(&value)?;
    for (placeholder, flow) in flows {
        yaml = yaml.replace(&placeholder, &flow);
    }
    Ok(yaml)
}

/// Recursively removes the mapping entries of `value` that are equal to the
/// entry at the same place in `defaults`. Deserializing fills the removed
/// entries back in, so the result still round-trips through
/// [`crate::load_up_config`].
fn remove_defaults(value: &mut serde_yaml::Value, defaults: &serde_yaml::Value) {
    let (serde_yaml::Value::Mapping(map), serde_yaml::Value::Mapping(defaults)) = (value, defaults)
    else {
        return;
    };

    map.retain(|key, v| match defaults.get(key) {
        Some(default) if default == v => false,
        Some(default) => {
            remove_defaults(v, default);
            true
        }
        None => true,
    });
}

/// Rewrites the certain fields to inline flow style (`[a, b, c]`)
/// instead of `serde_yaml`'s block style (`- a` per line).
///
/// `serde_yaml` has no native way to force a list inline, so we engage in a bit
/// of tomfoolery: each targeted sequence is swapped for a unique placeholder
/// scalar here, which the caller substitutes for the rendered flow array.
fn inline_lists(value: &mut serde_yaml::Value, flows: &mut Vec<(String, String)>) {
    const INLINE_LIST_KEYS: [&str; 2] = ["command", "ignore_ports"];

    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, v) in map.iter_mut() {
                let targeted = matches!(key, serde_yaml::Value::String(k) if INLINE_LIST_KEYS.contains(&k.as_str()));
                match v {
                    serde_yaml::Value::Sequence(seq) if targeted && seq.iter().all(is_scalar) => {
                        *v = flow_placeholder(seq, flows);
                    }
                    other => inline_lists(other, flows),
                }
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for v in seq.iter_mut() {
                inline_lists(v, flows);
            }
        }
        _ => {}
    }
}

/// Renders a scalar sequence as a flow array and records it against a unique
/// placeholder scalar, which [`render_yaml`] substitutes back in after
/// serialization. The array is rendered as JSON — which is valid YAML flow and
/// quotes each item correctly, so tokens containing `,`/`[`/spaces survive
/// intact (naively joining `serde_yaml`'s block lines would not).
fn flow_placeholder(
    seq: &[serde_yaml::Value],
    flows: &mut Vec<(String, String)>,
) -> serde_yaml::Value {
    let items = seq
        .iter()
        .map(|item| serde_json::to_string(item).expect("scalar to JSON is infallible"));
    let flow = format!("[{}]", items.collect::<Vec<_>>().join(", "));
    let placeholder = format!("__mirrord_up_flow_{}__", flows.len());
    flows.push((placeholder.clone(), flow));
    serde_yaml::Value::String(placeholder)
}

/// Whether a [`serde_yaml::Value`] is a leaf scalar (so a sequence of these can be safely
/// rendered inline by [`flow_placeholder`]).
fn is_scalar(value: &serde_yaml::Value) -> bool {
    matches!(
        value,
        serde_yaml::Value::Null
            | serde_yaml::Value::Bool(_)
            | serde_yaml::Value::Number(_)
            | serde_yaml::Value::String(_)
    )
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use std::str::FromStr;

    use mirrord_config::{
        feature::{env::EnvConfig, network::incoming::http_filter::HttpFilterConfig},
        target::Target,
    };

    use super::*;
    use crate::config::{RunConfig, RunType, SpecifiedTarget, TargetConfig};

    fn sample_service() -> ServiceConfig {
        ServiceConfig {
            target: TargetConfig::Specified(SpecifiedTarget {
                path: Some(Target::from_str("deployment/api").unwrap()),
                namespace: Some("staging".into()),
                ..Default::default()
            }),
            env: EnvConfig {
                r#override: Some([("FOO".to_owned(), "bar".to_owned())].into_iter().collect()),
                ..Default::default()
            },
            default_mode: ServiceMode::default().into(),
            http_filter: HttpFilterConfig {
                header_filter: Some("x-session: me".to_owned()),
                ..Default::default()
            },
            ignore_ports: [9090, 15090].into_iter().collect(),
            skip: false,
            run: RunConfig {
                r#type: RunType::Exec,
                directory: Some("services/api".into()),
                command: vec!["go".to_owned(), "run".to_owned(), "./cmd/api".to_owned()],
                pre_command: Vec::new(),
            },
            context: Some("popper-deskpop".into()),
            config_patch: None,
            migrations: None,
            replace_task: false,
            sync: None,
            preview: None,
        }
    }

    #[test]
    fn round_trips_through_loader() {
        let cfg = UpConfig {
            common: CommonConfig {
                operator: Some(false),
                accept_invalid_certificates: Some(true),
                telemetry: None,
                context: None,
                baggage: Some("mirrord-session=abc".into()),
                preview: None,
            },
            modes: Default::default(),
            services: [("api".into(), sample_service())].into_iter().collect(),
        };
        let rendered = render_yaml(&cfg).unwrap();
        // Target renders in its string form, not as a nested `{deployment: api}` map.
        assert!(
            rendered.contains("path: deployment/api"),
            "target path should be a string:\n{rendered}"
        );
        assert!(rendered.contains("directory: services/api"));
        let parsed: UpConfig = serde_saphyr::from_str(&rendered)
            .unwrap_or_else(|e| panic!("output failed to parse: {e}\n---\n{rendered}"));
        assert_eq!(parsed.services.len(), 1);
        assert_eq!(parsed.common.operator, Some(false));
        assert_eq!(parsed.common.accept_invalid_certificates, Some(true));
        assert_eq!(parsed.common.telemetry, None);
        assert_eq!(
            parsed.common.baggage.as_deref(),
            Some("mirrord-session=abc")
        );
        assert_eq!(parsed.services["api"], sample_service());
    }

    #[test]
    fn omits_common_when_all_default() {
        let cfg = UpConfig {
            common: CommonConfig::default(),
            modes: Default::default(),
            services: [("svc".into(), sample_service())].into_iter().collect(),
        };
        let out = render_yaml(&cfg).unwrap();
        assert!(
            !out.contains("common:"),
            "common block should be absent:\n{out}"
        );
    }

    /// A service that sets only a header filter and a command must not leak the
    /// many defaulted `Option`s of the shared config types as `null`s, nor emit
    /// empty `env`/`ignore_ports`/`target` blocks or fields left at their default.
    #[test]
    fn no_nulls_or_empty_blocks() {
        let svc = ServiceConfig {
            target: TargetConfig::UNSPECIFIED,
            env: EnvConfig::default(),
            default_mode: ServiceMode::default().into(),
            http_filter: HttpFilterConfig {
                header_filter: Some("x-session: me".to_owned()),
                ..Default::default()
            },
            ignore_ports: BTreeSet::new(),
            skip: false,
            run: RunConfig {
                r#type: RunType::Exec,
                directory: None,
                command: vec!["echo".to_owned()],
                pre_command: Vec::new(),
            },
            context: None,
            config_patch: None,
            migrations: None,
            replace_task: false,
            sync: None,
            preview: None,
        };
        let cfg = UpConfig {
            common: CommonConfig::default(),
            modes: Default::default(),
            services: [("svc".into(), svc.clone())].into_iter().collect(),
        };
        let out = render_yaml(&cfg).unwrap();

        assert!(!out.contains("null"), "no null entries:\n{out}");
        assert!(
            !out.contains("path_filter"),
            "no unset filter fields:\n{out}"
        );
        assert!(!out.contains("env:"), "no empty env block:\n{out}");
        assert!(
            !out.contains("ignore_ports"),
            "no empty ignore_ports:\n{out}"
        );
        assert!(!out.contains("target:"), "no empty target block:\n{out}");
        assert!(out.contains("header_filter"), "filter retained:\n{out}");
        assert!(!out.contains("context:"), "no empty context:\n{out}");
        assert!(!out.contains("skip:"), "no default skip:\n{out}");
        assert!(
            !out.contains("default_mode:"),
            "no default default_mode:\n{out}"
        );
        assert!(!out.contains("type:"), "no default run type:\n{out}");

        let parsed: UpConfig = serde_saphyr::from_str(&out).unwrap();
        assert_eq!(parsed.services["svc"], svc);
    }

    /// Scalar lists (`command`, `ignore_ports`) render inline (`[a, b]`), not as
    /// block sequences, and tokens with flow-significant chars stay intact.
    #[test]
    fn scalar_lists_render_inline() {
        let svc = ServiceConfig {
            target: TargetConfig::UNSPECIFIED,
            env: EnvConfig::default(),
            default_mode: ServiceMode::default().into(),
            http_filter: HttpFilterConfig::default(),
            ignore_ports: [9090, 9091, 15090].into_iter().collect(),
            skip: false,
            run: RunConfig {
                r#type: RunType::Exec,
                directory: None,
                command: vec!["go".to_owned(), "run".to_owned(), "--opt=a,b".to_owned()],
                pre_command: Vec::new(),
            },
            context: None,
            config_patch: None,
            migrations: None,
            replace_task: false,
            sync: None,
            preview: None,
        };
        let cfg = UpConfig {
            common: CommonConfig::default(),
            modes: Default::default(),
            services: [("svc".into(), svc.clone())].into_iter().collect(),
        };
        let out = render_yaml(&cfg).unwrap();

        // No block-sequence lines for these fields.
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("- ")),
            "no block sequence items:\n{out}"
        );
        assert!(
            out.contains(r#"command: ["go", "run", "--opt=a,b"]"#),
            "command inline with intact comma token:\n{out}"
        );
        assert!(
            out.contains("ignore_ports: [9090, 9091, 15090]"),
            "ignore_ports inline and sorted:\n{out}"
        );

        // The comma token must survive the round-trip as a single argument.
        let parsed: UpConfig = serde_saphyr::from_str(&out).unwrap();
        assert_eq!(parsed.services["svc"], svc);
    }

    /// A namespace-only target prunes `path: null`; the result must still parse
    /// (the `path` field uses a custom deserializer, so it needs `#[serde(default)]`).
    #[test]
    fn namespace_only_target_round_trips() {
        let svc = ServiceConfig {
            target: TargetConfig::Specified(SpecifiedTarget {
                path: None,
                namespace: Some("staging".into()),
                ..Default::default()
            }),
            env: EnvConfig::default(),
            default_mode: ServiceMode::default().into(),
            http_filter: HttpFilterConfig::default(),
            ignore_ports: BTreeSet::new(),
            skip: false,
            run: RunConfig {
                r#type: RunType::Exec,
                directory: None,
                command: vec!["echo".to_owned()],
                pre_command: Vec::new(),
            },
            context: None,
            config_patch: None,
            migrations: None,
            replace_task: false,
            sync: None,
            preview: None,
        };
        let cfg = UpConfig {
            common: CommonConfig::default(),
            modes: Default::default(),
            services: [("svc".into(), svc.clone())].into_iter().collect(),
        };
        let out = render_yaml(&cfg).unwrap();
        assert!(!out.contains("path"), "path: null should be pruned:\n{out}");
        let parsed: UpConfig = serde_saphyr::from_str(&out).unwrap();
        assert_eq!(parsed.services["svc"], svc);
    }
}
