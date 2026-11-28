#[cfg(not(target_os = "windows"))]
use std::os::unix::process::ExitStatusExt;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    ops::Not,
    path::PathBuf,
    process::Stdio,
};

use clap::ValueEnum;
pub use command_display::CommandDisplay;
use command_display::CommandExt;
use mirrord_analytics::{AnalyticsError, AnalyticsReporter, ExecutionKind, Reporter};
use mirrord_command::resolve_tokio_command;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_SECCOMP_LAYER_ENTRYPOINT,
    config::ConfigContext, external_proxy::MIRRORD_EXTPROXY_TLS_SERVER_NAME,
};
use mirrord_progress::{Progress, ProgressTracker, messages::SESSION_READY_MESSAGE};
use mirrord_tls_util::SecureChannelSetup;
pub use sidecar::IntproxySidecarError;
use tracing::Level;

use crate::{
    CliError, MirrordCi,
    ci::MirrordCiManagedContainer,
    config::{ContainerRuntime, ExecParams, RuntimeArgs},
    container::{command_builder::RuntimeCommandBuilder, sidecar::IntproxySidecar},
    data::UserData,
    ensure_not_nested,
    error::{CliResult, ContainerError},
    execution::{LINUX_INJECTION_ENV_VAR, MirrordExecution},
    logging::pipe_intproxy_sidecar_logs,
    util::MIRRORD_CONSOLE_ADDR_ENV,
    wsl::adjust_container_config_for_wsl,
};

mod command_builder;
mod command_display;
mod runtime_options;
mod sidecar;

/// Retrieves the value of [`MIRRORD_CONSOLE_ADDR_ENV`].
///
/// If the variable is not present, returns [`None`].
///
/// # Panic
///
/// This function panics when the variable value is not a non loopback [`SocketAddr`].
///
/// We require that the address is not a loopback,
/// because it has to be accessible from the spawned docker containers.
///
/// It's ok to panic, because mirrord-console is our debugging tool.
fn get_mirrord_console_addr() -> Option<String> {
    let console_addr = std::env::var(MIRRORD_CONSOLE_ADDR_ENV).ok()?;

    let is_non_loopback = console_addr
        .parse::<SocketAddr>()
        .ok()
        .is_some_and(|addr| addr.ip().is_loopback().not());
    if is_non_loopback {
        Some(console_addr)
    } else {
        panic!(
            "{MIRRORD_CONSOLE_ADDR_ENV} needs to be a non loopback address when used with containers: {console_addr}"
        )
    }
}

/// Returns the path of the layer that the user's container loads. The CLI's image has a layer for
/// each Linux CPU in `/opt/mirrord/lib/<cpu>/`, and the container needs the one for its own CPU.
///
/// Without `container.platform`, the user's container runs on the container runtime's own
/// platform, as the sidecar does, so it loads `/opt/mirrord/lib/libmirrord_layer.so`, which the
/// image links to the layer for its own CPU. A custom `container.cli_image` may only have that
/// path.
fn resolve_library_path(config: &LayerConfig) -> CliResult<String> {
    if let Some(path) = &config.container.cli_image_lib_path {
        return Ok(path.clone());
    }

    let Some(platform) = &config.container.platform else {
        return Ok("/opt/mirrord/lib/libmirrord_layer.so".to_owned());
    };

    // A platform is `<os>/<architecture>[/<variant>]`, like `linux/arm64/v8`, or only an
    // architecture, like `amd64`, which the container runtimes run as Linux's.
    let architecture = platform.split('/').nth(1).unwrap_or(platform);
    let cpu = match architecture {
        "amd64" | "x86_64" => "x86_64",
        "arm64" | "aarch64" => "aarch64",
        _ => Err(ContainerError::UnsupportedPlatform(architecture.to_owned()))?,
    };

    Ok(format!("/opt/mirrord/lib/{cpu}/libmirrord_layer.so"))
}

/// Resolves the [`LayerConfig`] and creates [`AnalyticsReporter`] whilst reporting any warnings.
///
/// Uses [`ExecutionKind::Container`] to create the [`AnalyticsReporter`].
///
/// Uses the given `progress` to pass warnings from [`LayerConfig`] verification.
async fn create_config_and_analytics(
    progress: &mut ProgressTracker,
    mut cfg_context: ConfigContext,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<(LayerConfig, AnalyticsReporter)> {
    let (_, mut config) = crate::util::resolve_config(&mut cfg_context).await?;
    crate::profile::apply_profile_if_configured(&mut config, progress).await?;

    // Initialize only error analytics, extproxy will be the full AnalyticsReporter.
    let analytics = AnalyticsReporter::only_error(
        config.telemetry,
        ExecutionKind::Container,
        watch,
        user_data.machine_id(),
        Some(config.key.as_str().to_owned()),
    );

    let result = config.verify(&mut cfg_context);
    for warning in cfg_context.into_warnings() {
        progress.warning(&warning);
    }
    result?;

    Ok((config, analytics))
}

/// Helper type for [`prepare_proxies`] return type.
#[derive(Debug)]
struct PreparedProxies {
    /// The command to run the user container.
    runtime_command: RuntimeCommandBuilder,

    /// `mirrord exec` stuff, see [`MirrordExecution`].
    execution_info: MirrordExecution,

    /// TLS setup.
    #[allow(unused)]
    tls_setup: Option<SecureChannelSetup>,

    /// PID of the sidecar container.
    sidecar_pid: Option<u32>,

    /// Id of the sidecar container.
    sidecar_container: MirrordCiManagedContainer,
}

/// Prepares [`LayerConfig`] for the sidecar's connection to the external proxy.
///
/// When `container.host_gateway_detection` is enabled, the sidecar connects to the external proxy
/// through the container runtime's host-gateway mapping (added unconditionally in
/// [`IntproxySidecar::create`]) instead of a detected host IP, so the WSL-specific
/// `container.override_host_ip` auto-adjustment is skipped as it's no longer needed. The
/// external proxy still needs to listen on all interfaces to be reachable through that mapping.
fn adjust_container_config_for_networking(runtime: ContainerRuntime, config: &mut LayerConfig) {
    if config.container.host_gateway_detection {
        if config.external_proxy.host_ip.is_none() {
            config.external_proxy.host_ip = Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
    } else {
        adjust_container_config_for_wsl(runtime, config);
    }
}

/// Makes the agent connection, spawns the native `mirrord-extproxy` process,
/// and starts the `mirrord-intproxy` sidecar container.
///
/// # Returns
///
/// 1. Prepared command to run the user container.
/// 2. Handle to the external proxy.
/// 3. Handle to temporary files containing intproxy-extproxy TLS configs.
///
/// `seccomp_layer` says whether the user's container runs the program under the seccomp layer
/// rather than the `LD_PRELOAD` layer.
async fn prepare_proxies(
    analytics: &mut AnalyticsReporter,
    progress: &ProgressTracker,
    config: &mut LayerConfig,
    runtime: ContainerRuntime,
    seccomp_layer: bool,
    mirrord_for_ci: Option<&MirrordCi>,
) -> CliResult<PreparedProxies> {
    // Under the seccomp layer, the container's entrypoint is a static binary from the sidecar's
    // image, see `SECCOMP_LAYER_ENTRYPOINT` below, built for the CPU of the machine that runs the
    // containers. The program must run on the same CPU, so neither the user's container nor the
    // sidecar, whose `create` command gets `container.cli_extra_args`, may select a platform.
    if seccomp_layer
        && (config.container.platform.is_some()
            || runtime_options::RuntimeOptions::parse(&config.container.cli_extra_args)
                .selects_platform())
    {
        Err(ContainerError::SeccompLayerPlatform)?;
    }

    let tls_setup = config
        .external_proxy
        .tls_enable
        .then(|| SecureChannelSetup::try_new(MIRRORD_EXTPROXY_TLS_SERVER_NAME, "intproxy"))
        .transpose()
        .map_err(ContainerError::from)?;

    let mut sub_progress = progress.subtask("preparing to launch process");
    let (execution_info, extproxy_addr) = MirrordExecution::start_external(
        config,
        seccomp_layer,
        &mut sub_progress,
        analytics,
        tls_setup.as_ref(),
        mirrord_for_ci,
    )
    .await?;
    sub_progress.success(None);

    let extproxy_addr = config
        .container
        .override_host_ip
        .map(|host_ip| SocketAddr::new(host_ip, extproxy_addr.port()))
        .unwrap_or(extproxy_addr);

    let sidecar =
        IntproxySidecar::create(config, runtime, extproxy_addr, tls_setup.as_ref()).await?;

    let mut runtime_command = RuntimeCommandBuilder::new(runtime);
    // Provide remote environment to the user application.
    runtime_command.add_envs(
        execution_info
            .environment
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    // Allow the layer to connect with the internal proxy sidecar.
    runtime_command.add_network(format!("container:{}", sidecar.container_id()));
    // Add the layer file to the user application container.
    runtime_command.add_volumes_from(sidecar.container_id());
    if seccomp_layer {
        /// The path, in the sidecar's volume, of the binary with the seccomp layer's roles, which
        /// becomes the entrypoint of the user's container. The binary is linked statically against
        /// musl, so unlike the CLI, which links glibc dynamically, it runs in images without
        /// glibc, like `scratch` or Alpine. See `src/main.rs` of `mirrord-layer-linux`.
        const SECCOMP_LAYER_ENTRYPOINT: &str = "/opt/mirrord/bin/mirrord-layer-linux";

        // The seccomp layer's roles from the sidecar's image run the command after the image under
        // the layer. Docker's default seccomp profile denies the layer's `pidfd_getfd`,
        // `process_vm_readv` and `process_vm_writev` without `SYS_PTRACE`.
        //
        // `mirrord container` replaces the image's entrypoint, so the command after the image must
        // be the program's whole command. A command made of the image's entrypoint and the
        // arguments after the image would need the image's configuration, which the CLI would have
        // to ask the container runtime for.
        runtime_command.add_entrypoint(SECCOMP_LAYER_ENTRYPOINT);
        runtime_command.add_capability("SYS_PTRACE");
        runtime_command.add_env(MIRRORD_SECCOMP_LAYER_ENTRYPOINT, "1");
    } else {
        // Inject the layer into the user application.
        runtime_command.add_env(LINUX_INJECTION_ENV_VAR, &resolve_library_path(config)?);
    }
    runtime_command.add_env(LayerConfig::RESOLVED_CONFIG_ENV, &config.encode()?);

    // Add platform specification if configured
    if let Some(platform) = &config.container.platform {
        runtime_command.add_platform(platform);
    }

    let sidecar_container = MirrordCiManagedContainer {
        runtime,
        container_id: sidecar.container_id().to_owned(),
    };

    let (sidecar_intproxy_address, sidecar_intproxy_logs) = sidecar.start().await?;
    let sidecar_pid = sidecar_intproxy_logs.pid();
    let intproxy_logs_pipe =
        pipe_intproxy_sidecar_logs(config, sidecar_intproxy_logs.into_merged_lines()).await?;
    tokio::spawn(intproxy_logs_pipe);

    // Provide internal proxy address to the layer.
    runtime_command.add_env(
        MIRRORD_LAYER_INTPROXY_ADDR,
        &sidecar_intproxy_address.to_string(),
    );

    Ok(PreparedProxies {
        runtime_command,
        execution_info,
        tls_setup,
        sidecar_pid,
        sidecar_container,
    })
}

/// Main entry point for the `mirrord container` command.
///
/// 1. Spawns the agent (cluster), mirrord-extproxy (natively), and mirrord-intproxy (sidecar).
/// 2. Adds additional env, volume, and network to the user container command.
/// 3. Executes the user container command.
#[mirrord_macros::boxed_future]
#[cfg_attr(windows, allow(unused))]
#[tracing::instrument(level = Level::DEBUG, skip(watch, progress), ret, err(level = Level::DEBUG, Debug))]
pub(crate) async fn container_command(
    runtime_args: RuntimeArgs,
    exec_params: ExecParams,
    watch: drain::Watch,
    user_data: &UserData,
    progress: &mut ProgressTracker,
    mirrord_for_ci: Option<MirrordCi>,
) -> CliResult<i32> {
    ensure_not_nested()?;

    if runtime_args.command.has_publish() {
        progress.warning(
            "mirrord container may have problems with \"-p\" when used as part of container run command. \
            If you want to publish ports, please add the publish arguments to the
            \"container.cli_extra_args\" list in your mirrord config.",
        );
    }

    progress.warning("mirrord container is currently an unstable feature");

    let cfg_context = ConfigContext::default().override_envs(exec_params.as_env_vars());
    let (mut config, mut analytics) =
        create_config_and_analytics(progress, cfg_context, watch, user_data).await?;

    adjust_container_config_for_networking(runtime_args.runtime, &mut config);

    // The container runs Linux on every OS, so this checks `experimental.seccomp_layer` itself
    // rather than `LayerConfig::runs_under_seccomp_layer`, which is false outside Linux.
    let seccomp_layer = config.experimental.seccomp_layer;

    if seccomp_layer {
        let options = runtime_args.command.options();

        // The seccomp layer replaces the entrypoint, so the user's own would replace it back.
        if options.has("entrypoint") {
            Err(ContainerError::SeccompLayerEntrypoint)?;
        }

        // The program must run on the CPU of the machine that runs the containers, as
        // `prepare_proxies` explains for `container.platform`.
        if options.selects_platform() {
            Err(ContainerError::SeccompLayerPlatform)?;
        }

        // The layer's entrypoint fails without the program's command, but it can tell the user
        // only in the container's output, which they don't see when the container runs in the
        // background (`run -d`).
        if options.image_command().is_some_and(<[String]>::is_empty) {
            Err(ContainerError::SeccompLayerCommand)?;
        }
    }

    let PreparedProxies {
        runtime_command,
        execution_info,
        // tls_setup must be named - if you call it _ it'd drop immediately
        // and cause you pain https://github.com/metalbear-co/mirrord/issues/4126
        tls_setup: _tls_setup,
        sidecar_pid,
        sidecar_container,
    } = prepare_proxies(
        &mut analytics,
        progress,
        &mut config,
        runtime_args.runtime,
        seccomp_layer,
        mirrord_for_ci.as_ref(),
    )
    .await?;

    let (binary, binary_args) = runtime_command
        .with_command(runtime_args.command)
        .into_command_args();
    let binary_args = binary_args.collect::<Vec<_>>();

    let extproxy_pid = execution_info.child_id();

    let exit_code = match mirrord_for_ci {
        #[cfg(not(target_os = "windows"))]
        Some(mirrord_ci) => mirrord_ci
            .prepare_container_command(
                progress,
                &binary,
                &binary_args,
                extproxy_pid,
                sidecar_pid,
                Some(sidecar_container),
                &config.ci,
            )
            .await
            .map_err(CliError::from)?,
        #[cfg(target_os = "windows")]
        Some(_) => {
            progress.failure(Some("Command not supported on windows!"));
            return Err(CliError::UnsupportedOnWindows(
                "BUG: somehow `mirrord ci container` was started on windows! \
                Please report this bug to us!"
                    .to_owned(),
            ));
        }
        None => {
            progress.success(Some(SESSION_READY_MESSAGE));

            let mut runtime_command = resolve_tokio_command(&binary);
            runtime_command
                .args(&binary_args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());

            let status = runtime_command.status().await.map_err(|error| {
                analytics.set_error(AnalyticsError::BinaryExecuteFailed);

                ContainerError::CommandExec {
                    error,
                    command: runtime_command.display(),
                }
            })?;

            #[cfg(not(target_os = "windows"))]
            if let Some(signal) = status.signal() {
                tracing::warn!("Container command was terminated by signal {signal}");
                -1
            } else {
                status.code().unwrap_or_default()
            }

            #[cfg(target_os = "windows")]
            {
                status.code().unwrap_or_default()
            }
        }
    };

    Ok(exit_code)
}

/// Main entry point for the `mirrord container` command.
///
/// 1. Spawns the agent (cluster), mirrord-extproxy (natively), and mirrord-intproxy (sidecar).
/// 2. Adds additional env, volume, and network to the user container command.
/// 3. Outputs the [`ExtensionRuntimeCommand`](command_builder::ExtensionRuntimeCommand) for the
///    extension.
/// 4. Waits for mirrord-extproxy exit.
#[mirrord_macros::boxed_future]
#[tracing::instrument(level = Level::DEBUG, skip(watch, progress), ret, err(level = Level::DEBUG, Debug))]
pub async fn container_ext_command(
    config_file: Option<PathBuf>,
    target: Option<String>,
    watch: drain::Watch,
    user_data: &UserData,
    progress: &mut ProgressTracker,
    mirrord_for_ci: Option<MirrordCi>,
) -> CliResult<()> {
    let cfg_context = ConfigContext::default()
        .override_env_opt(LayerConfig::FILE_PATH_ENV, config_file)
        .override_env_opt("MIRRORD_IMPERSONATED_TARGET", target);
    let (mut config, mut analytics) =
        create_config_and_analytics(progress, cfg_context, watch, user_data).await?;
    config.internal_proxy.wait_indefinitely_by_default();

    let container_runtime = std::env::var("MIRRORD_CONTAINER_USE_RUNTIME")
        .ok()
        .and_then(|value| ContainerRuntime::from_str(&value, true).ok())
        .unwrap_or(ContainerRuntime::Docker);

    adjust_container_config_for_networking(container_runtime, &mut config);

    // The IDE runs the container itself, from the command that this prints, and may rely on the
    // image's entrypoint or command, which the seccomp layer's entrypoint would replace. So the
    // program runs under the `LD_PRELOAD` layer, as with `mirrord ext`.
    if config.experimental.seccomp_layer {
        progress.warning(
            "The IDE extensions don't support `experimental.seccomp_layer`, so the program runs \
             under the `LD_PRELOAD` layer.",
        );
    }

    let PreparedProxies {
        runtime_command,
        execution_info,
        // tls_setup must be named - if you call it _ it'd drop immediately
        // and cause you pain https://github.com/metalbear-co/mirrord/issues/4126
        tls_setup: _tls_setup,
        sidecar_pid: _,
        sidecar_container: _,
    } = prepare_proxies(
        &mut analytics,
        progress,
        &mut config,
        container_runtime,
        false,
        mirrord_for_ci.as_ref(),
    )
    .await?;

    let output = serde_json::to_string(&runtime_command.into_command_extension_params())?;
    progress.success(Some(&output));
    execution_info.wait().await?;

    Ok(())
}
