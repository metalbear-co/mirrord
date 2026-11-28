//! # mirrord-cli
//!
//! CLI tool for everything mirrord!
//!
//! Most of the users interact with it through the mirrord IDE plugins (which mostly just runs
//! `mirrord` commands behind the scenes).
//!
//! ## Features overview
//!
//! The main command to be aware of is `mirrord exec`, and a couple of notable ones
//! are `mirrord operator`, and `mirrord container`.
//!
//! ### `mirrord exec [OPTIONS] <BINARY> [BINARY_ARGS]`
//!
//! - [`exec`]
//!
//! > The bread and butter of mirrord.
//!
//! The `exec` command runs the user application with mirrord. You can pass pretty much any
//! binary to it that you want to run in the target context (or just in the cluster context
//! when running targetless) and it should work.
//!
//! - **Notice**: The IDEs use the `mirrord ext` command, which is very similar to `mirrord exec`,
//!   but it's fine tuned to deal with the idiosyncrasies of running mirrord from an IDE.
//!
//! - Tip: `mirrord exec -- sh` is a quick way of trying out changes.
//!
//! - Tip: You might want to use a `--` when invoking the command (e.g.`-- <BINARY> [BINARY_ARGS]`),
//!   for some binaries the command will fail to get the proper args without it.
//!
//! An `exec` run starts the [`Progress`] logging and the [`AnalyticsReporter`], prepares
//! the [`LayerConfig`], and checks it with [`LayerConfig::verify`] (which is similar to what's done
//! in the `mirrord verify-config` command).
//!
//! - Tip: [`Progress`] logging might be inconvenient sometimes when you want to see normal Rust
//!   logs, you can disable it with the `MIRRORD_PROGRESS_MODE=off` env var.
//!
//! Next, we start the target resolution, and how the target is resolved depends if the
//! mirrord-operator is available and enabled (see the section below). After [`create_and_connect`],
//! we now have the mirrord-agent information that the mirrord-internal-proxy needs. We then run
//! `mirrord intproxy` to start it, patch the user binary (macos only, see `sip_patch`),
//! and finally run the user binary with the mirrord lib loaded, but this time we use `execve`,
//! instead of [`tokio::process::Command`].
//!
//! - When the env var `MIRRORD_CI_API_KEY` is set, `exec` actually becomes `mirrord ci start
//!   --foreground`.
//!
//! #### operator vs no operator `exec`
//!
//! Target resolution is performed the same, regardless of operator usage, but
//! `exec` starts an agent when there is **no** operator, or the operator was explicitly
//! **disabled** in [`LayerConfig::operator`]. Otherwise, the agent creation is handled by the
//! operator, so in this case the `AgentConnectInfo` we get comes from the
//! `OperatorSessionConnection` that was assigned for this run.
//!
//! Some mirrord features and targets are only supported when the operator is being used. `exec`
//! usually stops when one of these is detected, logging an error to the user, be it in the terminal
//! or in the IDE. [`Progress`] will take care of logging using the appropriate mechanism (stderr
//! or IDE notification box with nice little buttons). For targets that might have multiple pods
//! (`deployment` and `rollout`), the user is just warned that mirrord won't impersonate all the
//! pods without the operator.
//!
//! ### `mirrord ext [OPTIONS]`
//!
//! - [`extension_exec`]
//!
//! > IDE friendly version of `mirrord exec`.
//!
//! Does pretty much the same things as `mirrord exec`, with only a few differences. [`Progress`]
//! defaults to `JsonProgress`, and it uses the `extension::mirrord_exec`, instead of [`exec`].
//!
//! You're not supposed to use this command directly from a terminal, as it might end up lacking
//! some environment variables that are set by the IDE plugins.
//!
//! ### `mirrord intproxy [OPTIONS]`
//!
//! - [`internal_proxy::proxy`]
//!
//! > Communication between mirrord-layer and mirrord-agent.
//!
//! The mirrord-intproxy is a separate process that's spawned to handle the message exchange
//! between a mirrord-layer and a mirrord-agent. The command is hidden from users, since we're the
//! ones starting the intproxy from `mirrord exec`. See the `mirrord-intproxy` crate documentation
//! for more details on the `intproxy` itself.
//!
//! It reads a previously resolved [`LayerConfig`] that has already been verified as valid, then
//! intializes logging, either to a file in `/tmp`, or to stderr when it's being started from
//! `mirrord container`.
//!
//! ### `mirrord container [OPTIONS] [EXEC]`
//!
//! - [`container_command`]
//!
//! > Runs the equivalent of `mirrord exec -- docker run {image}`.
//!
//! Running mirrord inside of a container (multiple runtimes are supported, not only docker, see
//! [`ContainerRuntime`]) requires some extra preparation than simply running `mirrord exec`.
//!
//! As with the other `mirrord exec` style commands, it starts a [`Progress`] tracker, resolves
//! [`LayerConfig`], performs target resolution and at the end starts mirrord. The big differential
//! here is that we start more than just the mirrord-intproxy and the mirrord-agent, since we now
//! also have the mirrord-extproxy.
//!
//! The mirrord-extproxy is used by the mirrord-intproxy to talk to the mirrord-agent, since the
//! internal proxy won't be able to reach the agent from within the container runtime. What it does
//! is a simplified version of the intproxy, see [`external_proxy::proxy`].
//!
//! With the external proxy running, we can get its address from stdout. We need this address when
//! starting the mirrord sidecar, which runs the `mirrord intproxy` instance that our `mirrord exec`
//! inside the user's container will connect to, something like
//! `agent<->extproxy<->intproxy<->layer` (excluding the operator from here to simplify).
//!
//! Now that we have a sidecar with intproxy (it's not running yet though), we configure the
//! `{runtime} container run` command to take into account the sidecar network, volumes, and a bunch
//! of env vars (including the `LD_PRELOAD` used to hook libmirrord). After all this is done, we
//! finally start the intproxy sidecar.
//!
//! Only then we can actually run the user's container command with mirrord, and have it working as
//! expected.
//!
//! There are actually 2 subcommands that make the whole mirrord-container experience:
//! [`ContainerRuntimeCommand::create`] that is used to prepare the sidecar, and
//! [`ContainerRuntimeCommand::Run`].
//!
//! ### `mirrord container-ext [OPTIONS]`
//!
//! - [`container_ext_command`]
//!
//! > It's to `mirrord container` what `mirrord ext` is to `mirrord exec`.
//!
//! Just as we have a special IDE favoured command in `mirrord ext`, we have an equivalent for
//! `mirrord container`, so you can run something like `mirrord exec -- docker run {image}` from an
//! IDE plugin.
//!
//! ### `mirrord ci container [OPTIONS] [EXEC]`
//!
//! - [`ci::ci_command`], [`ci::container`]
//!
//! > Runs the equivalent of `mirrord container ...`, but with using mirrord for CI.
//!
//! Pretty much the same thing as the regular `mirrord container` command, but this one uses
//! the mirrord for CI handling of the various backend things. It also has to store pids and
//! container ids so it can be stopped with `mirrord ci stop`.
//!
//! ### `mirrord extract <PATH>`
//!
//! - [`extract_library`]
//!
//! > Makes a neat `libmirrord_layer.so` file.
//!
//! The command itself is not really used anywhere. Other commands that are related to starting a
//! mirrord instance use the [`extract_library`] function directly
//!
//! ### `mirrord verify-config [OPTIONS] <PATH>`
//!
//! - [`verify_config()`]
//!
//! > Config validation.
//!
//! Performs a [`LayerConfig`] validation for the config file the user has passed, printing the
//! validated config as json (if it succeeded).
//!
//! Can be used directly from the terminal, or from an IDE plugin, but in this case we have a
//! special handling that allows the omission of a target, since in the IDE, a pop-up is shown
//! for target selection if it was missing from the [`LayerConfig`].
//!
//! ### `mirrord operator <COMMAND>`
//!
//! - [`operator_command`]
//!
//! > Setup and management of the mirrord-operator, which forms mirrord's paid offering.
//!
//! A family of commands that help managing the mirrord-operator.
//!
//! #### `mirrord operator status [OPTIONS]`
//!
//! - `StatusCommandHandler`
//!
//! Uses the `OperatorApi` to access the `/status` route in the mirrord-operator and report it to
//! the user.
//!
//! Prints a bunch of information about the mirrord operator `Session`s that are retrieved via the
//! kubernetes API in the form of the `MirrordOperatorStatus` CRD(-ish, since most of this
//! information is actually stored in the mirrord-operator itself, and not as a kubernetes
//! resource).
//!
//! Does not interact with the IDE plugins, it's a terminal only command that pretty prints this
//! information to stdout.
//!
//! #### `mirrord operator session <COMMAND>`
//!
//! - `SessionCommandHandler`
//!
//! Uses the `OperatorApi` to manage (kill) mirrord-operator sessions (`SessionSpec` CRD). It makes
//! either an `Api::delete` or an `Api::delete_collection` request through the kubernetes API.
//!
//! - Tip: to kill a particular session when you don't have its `session_id`, you can run the
//!   `mirrord operator status` command to see all the sessions.
//!
//! ### `mirrord diagnose <COMMAND>`
//!
//! - [`diagnose_command`]
//!
//! > Diagnostics for the operator.
//!
//! Currently only a network latency diagnostics check is supported.
//!
//! ### `mirrord ls [OPTIONS]`
//!
//! - [`list::print_targets`]
//!
//! > Like `ls`, but for mirrord kubernetes' targets.
//!
//! Fetches the list of supported targets from the cluster, using the `OperatorApi` if the
//! mirrord-operator is available (and has **not** been disabled in the [`LayerConfig`]), and prints
//! it back to the user. The output is used by the IDE plugins to show a nice selection box to the
//! user, when they started mirrord and have not set a target in their [`LayerConfig`].
//!
//! The types of target fetched depend on the [`ListTargetArgs::RICH_OUTPUT_ENV`].
//!
//! ### `mirrord completions <SHELL>`
//!
//! - [`generate`]
//!
//! > Completions for your shell.
//!
//! Uses [`clap`] to generate completions for the mirrord CLI.
//!
//! ### `mirrord teams`
//!
//! - [`teams::navigate_to_intro`]
//!
//! > For users interested in getting mirrord for teams, which is a paid feature.
//!
//! Opens a browser window to our mirrord for teams intro page. If we fail to open it, then it
//! prints a nice little message to stdout.
//!
//! ### `mirrord wizard [OPTIONS]`
//!
//! - `wizard::wizard_command`
//!
//! > Opens the onboarding wizard, for generating a `mirrord-up.yaml` via a UI.
//!
//! Opens a browser window for the wizard. The wizard is served on `localhost` and has various
//! endpoints that are accessed by the frontend. `--tui` runs `mirrord up init` instead.
//!
//! ### `mirrord fix [COMMAND]`
//!
//! Detect and fix issues related to mirrord.
//! - [`fix::fix_command`]
//!
//! > Contains fixes for commonly occuring issues that prevent mirrord from working optimally.
//!
//! ### `mirrord up`
//!
//! Spawns and manage multiple child mirrord sessions, based on a single `mirrord-up.yaml`
//! configuration file.
//! - [`up::up_command`]
//!
//! > Think docker compose but for mirrord.

#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

use std::{collections::HashMap, net::SocketAddr, time::Duration};
#[cfg(not(target_os = "windows"))]
use std::{
    ffi::{CString, OsString},
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use clap::Parser;
use clap_complete::generate;
use config::*;
use connection::create_and_connect;
use container::{container_command, container_ext_command};
use db_branches::db_branches_command;
use debug_hold::ExecHold;
use diagnose::diagnose_command;
use dump::dump_command;
use execution::{CrashReporting, MirrordExecution, report_share_link};
use extension::extension_exec;
use extract::extract_library;
use mirrord_analytics::{
    AnalyticsError, AnalyticsReporter, CollectAnalytics, ExecutionKind, Reporter,
    read_correlation_id_from_env,
};
#[cfg(not(target_os = "windows"))]
use mirrord_config::MIRRORD_LAYER_READY;
use mirrord_config::{
    LayerConfig, LayerFileConfig,
    config::ConfigContext,
    feature::{
        database_branches::{DatabaseBranchConfig, RedisBranchConfig},
        fs::FsModeConfig,
        network::{
            dns::{DnsConfig, DnsFilterConfig},
            incoming::IncomingMode,
        },
    },
    util::GIT_BRANCH,
};
use mirrord_operator::client::database_branches::resolve_branch_id;
use mirrord_progress::{
    JsonProgress, Progress, ProgressTracker,
    messages::{EXEC_CONTAINER_BINARY, SESSION_READY_MESSAGE},
};
#[cfg(not(target_os = "windows"))]
use mirrord_progress::{LineMode, messages::EXEC_RUNNING_TASK};
use mirrord_protocol_api::client::ProtocolConnector;
use mirrord_protocol_io::Connection;
use mirrord_up::SESSION_OUTPUT_ENV;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use nix::errno::Errno;
#[cfg(not(target_os = "windows"))]
use nix::sys::signal::{SigHandler, Signal, signal};
#[cfg(not(target_os = "windows"))]
use no_layer::NoLayer;
use operator::operator_command;
use port_forward::{PortForwardError, PortForwarder, ReversePortForwarder};
// Only the integration tests use this dev-dependency, but Cargo and Bazel pass it to the unit tests
// too, where `unused_crate_dependencies` would reject it.
#[cfg(test)]
use mirrord_test_utils as _;
use regex::Regex;
// Only `standalone` builds embed files, so `unused_crate_dependencies` would reject these crates in
// the others.
#[cfg(not(feature = "standalone"))]
use rust_embed as _;
// `standalone` builds don't read runfiles. The dependency can't be optional behind the feature,
// because rules_rs gives a crate all of its dependencies whatever its features.
#[cfg(feature = "standalone")]
use mirrord_runfiles as _;
use semver::Version;
use tracing::{error, info, trace, warn};
use which::which;
// Suppressor for the `unused-extern-crate` lint: the Windows dev-dependency `winapi` is only
// used by the integration test `tests/up_without_terminal.rs`.
#[cfg(all(test, windows))]
use winapi as _;

#[cfg(windows)]
mod attach;
mod browser;
mod ci;
mod config;
mod connection;
mod connector;
mod container;
#[cfg(windows)]
mod crash_monitor;
mod data;
mod db_branches;
mod debug_hold;
mod diagnose;
mod dump;
mod error;
mod execution;
mod extension;
mod external_proxy;
mod extract;
mod fix;
mod internal_proxy;
#[cfg(target_os = "linux")]
mod is_static;
mod kube;
#[cfg(target_os = "linux")]
mod layer_linux;
mod list;
mod local_redis;
mod logging;
mod login;
mod mcp;
mod newsletter;
#[cfg(not(target_os = "windows"))]
mod no_layer;
mod operator;
mod operator_tip;
#[cfg(windows)]
mod pitm;
mod port_forward;
mod process_env;
#[cfg(windows)]
mod process_handoff;
// Prefetched files exist for the layer to serve in place of remote ones, and the layer is unix
// only, so copying them anywhere else would be work nothing can use.
#[cfg(unix)]
mod prefetch;
mod preview;
mod profile;
mod queue_splitting;
mod queues;
mod replay;
mod session;
mod subscribe;
mod teams;
mod tui;
mod ui;
mod up;
mod util;
mod verify_config;
mod vpn;
mod wsl;

use error::LocalShareError;
pub(crate) use error::{CliError, CliResult};
#[cfg(target_os = "windows")]
use mirrord_debug_hold::Trigger;
#[cfg(target_os = "windows")]
use mirrord_layer_lib::process::windows::{
    command_line::build_command_line, console, execution::LayerManagedProcess,
    injection::InjectionMethod,
};
use verify_config::verify_config;

#[cfg(target_os = "macos")]
use crate::diagnose::sip::prompt_sip_report;
#[cfg(target_os = "windows")]
use crate::process_handoff::ProcessHandoffProgress;
use crate::{
    ci::{MirrordCi, ci_api_key_available},
    config::ci::{CiArgs, CiCommand, CiCommonArgs, CiStartArgs},
    data::{UserData, global_config_command},
    newsletter::suggest_newsletter_signup,
    operator_tip::suggest_operator_install,
    queue_splitting::suggest_queue_splitting,
    util::apply_test_env_overrides,
};

async fn exec_process(
    mut config: LayerConfig,
    config_file_path: Option<&str>,
    args: &ExecArgs,
    progress: &mut ProgressTracker,
    analytics: &mut AnalyticsReporter,
    user_data: &mut UserData,
    mirrord_for_ci: Option<MirrordCi>,
) -> CliResult<()> {
    let mut sub_progress = progress.subtask("preparing to launch process");

    // Resolved the way `execve` below will find it, so a bare name on `PATH` is checked too.
    #[cfg(not(target_os = "windows"))]
    let binary_path = process_which(&args.binary).unwrap_or_else(|_| args.binary.clone().into());

    // The seccomp layer runs the program under a supervisor instead of loading a library into the
    // program, so static binaries work under it, and no program fails to load the layer.
    let seccomp_layer = config.runs_under_seccomp_layer();
    #[cfg(target_os = "linux")]
    if seccomp_layer {
        layer_linux::probe(&sub_progress)?;
    }

    #[cfg(target_os = "linux")]
    let binary_is_static = !seccomp_layer && {
        let mut sub_progress =
            sub_progress.subtask("checking if target binary is dynamically linked");
        let is_static = is_static::is_binary_static(&binary_path);
        if is_static {
            sub_progress.failure(Some(
                "target binary might not be dynamically linked, mirrord might not work! \
                 `experimental.seccomp_layer` supports static binaries.",
            ));
        } else {
            sub_progress.success(Some("target binary is dynamically linked"));
        }
        is_static
    };

    // Why the program won't load the layer, if it won't. On Unix the layer says `Ready!` and holds
    // the program, so without it `exec` says `Ready!` itself, and a hold is refused.
    #[cfg(target_os = "linux")]
    let no_layer = binary_is_static.then_some(NoLayer::Static);
    #[cfg(target_os = "macos")]
    let no_layer = None;
    #[cfg(not(target_os = "windows"))]
    let no_layer = no_layer
        .or_else(|| no_layer::changes_identity(&binary_path).then_some(NoLayer::ChangesIdentity));
    // Under the seccomp layer, a setuid or setgid program runs as the user, because the program
    // gets `no_new_privs`, which its filter needs.
    #[cfg(not(target_os = "windows"))]
    let no_layer = no_layer.filter(|_| !seccomp_layer);

    // `mirrord up --debug` asks this on the `mirrord exec` of each service it names.
    let debug_hold = ExecHold::from_env();
    #[cfg(not(target_os = "windows"))]
    if debug_hold.is_requested()
        && let Some(reason) = no_layer
    {
        return Err(CliError::DebugHoldWithoutLayer {
            binary: args.binary.clone(),
            reason,
        });
    }
    #[cfg(target_os = "linux")]
    if debug_hold.is_requested() && seccomp_layer {
        return Err(layer_linux::SeccompLayerError::DebugHold(args.binary.clone()).into());
    }
    // The hold is bound to this pid, which only an `execve`d program keeps.
    #[cfg(not(target_os = "windows"))]
    if debug_hold.is_requested()
        && mirrord_for_ci
            .as_ref()
            .is_some_and(|ci| ci.spawns_the_program(&config.ci))
    {
        return Err(CliError::DebugHoldSpawnedByCi(args.binary.clone()));
    }

    #[cfg(target_os = "macos")]
    crate::util::maybe_enable_santa_mode();

    #[cfg(target_os = "macos")]
    let binary_args = args
        .binary_args
        .iter()
        .map(|string| {
            let bytes = string.as_bytes().to_vec();
            OsString::from_vec(bytes)
        })
        .collect::<Vec<_>>();

    let execution_info = MirrordExecution::start_internal(
        &mut config,
        seccomp_layer,
        #[cfg(target_os = "macos")]
        Some(&args.binary),
        #[cfg(target_os = "macos")]
        Some(binary_args.as_slice()),
        &mut sub_progress,
        analytics,
        mirrord_for_ci.as_ref(),
        CrashReporting::Enabled,
    )
    .await?;

    // This is not being yielded, as this is not proper async, something along those lines.
    // We need an `await` somewhere in this function to drive our socket IO that happens
    // in `MirrordExecution::start`. If we don't have this here, then the websocket
    // connection resets, and in the operator you'll get a websocket error.
    tokio::time::sleep(Duration::from_micros(1)).await;

    #[cfg(target_os = "macos")]
    let (_did_sip_patch, binary) = match execution_info.patched_path {
        None => (false, args.binary.clone()),
        Some(ref sip_result) => (true, sip_result.to_owned()),
    };

    // Known only now: `skip_sip` may have left a SIP-protected binary unpatched.
    #[cfg(target_os = "macos")]
    let no_layer = no_layer.or_else(|| {
        (!_did_sip_patch && mirrord_sip::is_sip_protected(&args.binary))
            .then_some(NoLayer::UnpatchedSip)
    });
    #[cfg(target_os = "macos")]
    if debug_hold.is_requested()
        && let Some(reason) = no_layer
    {
        return Err(CliError::DebugHoldWithoutLayer {
            binary: args.binary.clone(),
            reason,
        });
    }

    #[cfg(not(target_os = "macos"))]
    let (_did_sip_patch, binary) = (false, args.binary.clone());

    let mut env_vars = compose_exec_environment(
        process_env::inherited(),
        &execution_info.environment,
        &execution_info.env_to_unset,
        execution_info.layer_path.as_deref(),
    );
    // Decided on the final environment, which may turn the runtime's diagnostics off. A program
    // that can't be found has no plan: the launch below fails on it anyway.
    let debug_plan = process_which(&args.binary)
        .ok()
        .and_then(|root| debug_hold.plan(&root, &env_vars));
    debug_hold.hand_to_program(debug_plan.as_ref(), &mut env_vars);
    if let Some(plan) = &debug_plan {
        // Before the program starts, so the IDE knows what to wait for.
        println!("{plan}");
    }

    // Put original executable in argv[0] even if actually running patched version.
    let user_command = std::iter::once(&args.binary)
        .chain(args.binary_args.iter())
        .map(Clone::clone)
        .collect::<Vec<_>>();
    // The target task's arguments can carry secrets, so they are counted in messages, never
    // shown.
    let appended_args = execution_info.remote_args.0.len();
    let binary_args = user_command
        .iter()
        .chain(execution_info.remote_args.0.iter())
        .map(Clone::clone)
        .collect::<Vec<_>>();

    sub_progress.success(Some("ready to launch process"));

    #[cfg(not(target_os = "windows"))]
    if config.experimental.browser_extension_config {
        browser::init_browser_extension(&config.feature.network, progress);
    }

    // Print config details for the user
    let mut sub_progress_config = progress.subtask("config summary");
    print_config(
        &sub_progress_config,
        Some(&user_command),
        &config,
        config_file_path,
        execution_info.uses_operator,
    );
    if appended_args > 0 {
        sub_progress_config.info(&format!(
            "Appending the target task's {appended_args} arguments to the command"
        ));
    }
    sub_progress_config.success(Some("config summary"));

    let run_count = user_data
        .bump_session_count()
        .await
        .inspect_err(|fail| {
            // in case of failure to update, return the count as zero to prevent any prompts from
            // being shown repeatedly if the update fails multiple times
            trace!(
                %fail,
                "Failed to update number of previous mirrord runs."
            );
        })
        .unwrap_or_default();

    // print an invitation to the newsletter on certain run count numbers
    suggest_newsletter_signup(run_count, progress);

    // Read before the task below: on Windows that task borrows `progress` until the handoff.
    let line_mode = progress.line_mode();

    #[cfg(not(target_os = "windows"))]
    let mut sub_progress = progress.subtask(EXEC_RUNNING_TASK);
    #[cfg(target_os = "windows")]
    let mut sub_progress = ProcessHandoffProgress::new(progress, "running process");

    // Nudge users toward queue splitting when appropriate
    suggest_queue_splitting(
        &config,
        &execution_info.environment,
        execution_info.uses_operator,
        &mut sub_progress,
    )?;

    // Point runs without the operator to its free tier on certain run count numbers
    suggest_operator_install(
        run_count,
        execution_info.uses_operator,
        mirrord_for_ci.is_some(),
        &mut sub_progress,
    );

    if let Some(link) = &execution_info.share_link {
        report_share_link(&mut sub_progress, line_mode, link, &config)?;
    }

    // `None` when no layer will load, or when `sub_progress` is for a person or prints nothing:
    // `exec` then reports `Ready!` through it as before, so a terminal keeps its whole tree.
    #[cfg(not(target_os = "windows"))]
    let layer_ready = if no_layer.is_some() {
        None
    } else {
        sub_progress.line_mode()
    };

    run_process_with_mirrord(
        binary,
        binary_args,
        #[cfg(not(target_os = "windows"))]
        appended_args,
        env_vars,
        #[cfg(target_os = "windows")]
        args.injection_method,
        _did_sip_patch,
        sub_progress,
        analytics,
        &config,
        #[cfg(not(target_os = "windows"))]
        mirrord_for_ci,
        #[cfg(not(target_os = "windows"))]
        layer_ready,
        #[cfg(target_os = "windows")]
        debug_plan.map(|plan| plan.trigger),
    )
    .await
}

/// Environment the user's process is launched with: `inherited`, then the execution's
/// `overrides` and progress output switched off, minus the variables in `unset`.
///
/// Overrides match names the way the platform matches them (see [`process_env`]), so on Windows an
/// override of `PATH` also applies to an inherited `Path`. Unsets ignore the case of names on every
/// platform, as the layers do.
///
/// `layer_path` is [`None`] under the seccomp layer, which loads no library into the program.
/// Otherwise it's the library of the layer that `MirrordExecution::start_internal` injects into the
/// program with `LD_PRELOAD` (or `DYLD_INSERT_LIBRARIES`). `start_internal` appends the library to
/// an inherited value only when the value is UTF-8, because the overrides are strings, and
/// otherwise sets the variable to the library alone. The program must keep the libraries of an
/// inherited value that isn't UTF-8 too, so this function appends the library to that value.
///
/// Under the seccomp layer, `overrides` has an `LD_PRELOAD` only when the configuration sets one,
/// because `LayerConfig::sanitize_remote_env` removes the target's. That value replaces the
/// inherited value like any other override.
fn compose_exec_environment(
    mut env: process_env::ProcessEnv,
    overrides: &HashMap<String, String>,
    unset: &[String],
    #[cfg_attr(windows, allow(unused_variables))] layer_path: Option<&str>,
) -> process_env::ProcessEnv {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let inherited_preload = env
        .get(std::ffi::OsStr::new(execution::INJECTION_ENV_VAR))
        .filter(|value| value.to_str().is_none())
        .cloned();

    for (name, value) in overrides {
        process_env::set(&mut env, name, value.clone());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let (Some(mut preload), Some(layer)) = (inherited_preload, layer_path) {
        preload.push(":");
        preload.push(layer);
        env.insert(execution::INJECTION_ENV_VAR.into(), preload);
    }

    process_env::set(
        &mut env,
        mirrord_progress::MIRRORD_PROGRESS_ENV,
        "off".to_owned(),
    );
    // Only the CLI reports errors to `up`; the app must not pass this request on.
    process_env::remove(&mut env, SESSION_OUTPUT_ENV);
    for name in unset {
        process_env::unset(&mut env, name);
    }
    process_env::remove(&mut env, ci::MIRRORD_CI_API_KEY);
    env
}

fn process_which(binary: &str) -> Result<std::path::PathBuf, CliError> {
    which(binary).map_err(|error| CliError::BinaryWhichError(binary.to_owned(), error.to_string()))
}

#[allow(clippy::too_many_arguments)]
#[cfg(not(target_os = "windows"))]
async fn run_process_with_mirrord<P: Progress>(
    binary: String,
    binary_args: Vec<String>,
    // How many of `binary_args`, at their end, are the target task's, which stay out of errors.
    appended_args: usize,
    mut env_vars: process_env::ProcessEnv,
    _did_sip_patch: bool,
    mut progress: P,
    analytics: &mut AnalyticsReporter,
    config: &LayerConfig,
    mirrord_for_ci: Option<MirrordCi>,
    layer_ready: Option<LineMode>,
) -> CliResult<()> {
    // since execvpe doesn't exist on macOS, resolve path with which and use execve
    let binary_path = process_which(&binary)?;

    let path = CString::new(binary_path.as_os_str().as_bytes())?;

    let args = binary_args
        .clone()
        .into_iter()
        .map(CString::new)
        .collect::<CliResult<Vec<_>, _>>()?;

    // Under the seccomp layer, this executable runs as the layer's wrapper, which runs the program
    // under the supervisor with the `argv[0]` that the user typed.
    #[cfg(target_os = "linux")]
    let wrapper_args = if config.runs_under_seccomp_layer() {
        env_vars = layer_linux::hide_loader_variables(env_vars);
        Some(|exec_errno_fd| {
            layer_linux::wrapper_args(Some(&binary_path), exec_errno_fd, &binary_args)
        })
    } else {
        None
    };
    #[cfg(not(target_os = "linux"))]
    let wrapper_args = None::<fn(Option<std::os::fd::RawFd>) -> std::iter::Empty<OsString>>;

    // Foreground CI start command with no given log output location is treated same as mirrord exec
    // upon this point, while background CI start command spawns a child process
    match mirrord_for_ci {
        Some(mirrord_ci) if mirrord_ci.spawns_the_program(&config.ci) => {
            // The program's output goes to files here, so `exec` says `Ready!` itself.
            progress.success(Some(SESSION_READY_MESSAGE));
            mirrord_ci
                .prepare_command(
                    &mut progress,
                    &binary_path,
                    &binary_args,
                    &env_vars,
                    &config.ci,
                    wrapper_args,
                )
                .await
                .map_err(From::from)
        }
        Some(_) | None => {
            // TRICK: as for the debug hold, `execve` keeps this pid for the program. `Ready!`
            // means the layer has started, which happens only after `execve`, so the layer prints
            // it, and only in the process with this pid.
            if let Some(ready) = layer_ready {
                process_env::set(
                    &mut env_vars,
                    MIRRORD_LAYER_READY,
                    format!("{}:{}", ready.as_str(), std::process::id()),
                );
            }

            // env vars should be formatted as "varname=value" CStrings
            let env = env_vars
                .into_iter()
                .map(|(name, value)| {
                    let mut entry = name.into_vec();
                    entry.push(b'=');
                    entry.extend(value.into_vec());
                    CString::new(entry)
                })
                .collect::<CliResult<Vec<_>, _>>()?;

            // Otherwise the layer prints it, as asked above.
            if layer_ready.is_none() {
                progress.success(Some(SESSION_READY_MESSAGE));
            }

            // Under the seccomp layer, this process becomes the layer's wrapper, whose environment
            // reaches the program.
            let wrapper_args = wrapper_args
                .map(|wrapper_args| {
                    std::iter::once(OsString::from("mirrord"))
                        .chain(wrapper_args(None))
                        .map(|arg| CString::new(arg.into_vec()))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
            let (path, args, wrapper) = match wrapper_args {
                Some(wrapper_args) => {
                    let wrapper = std::env::current_exe().map_err(CliError::CliPathError)?;
                    (
                        CString::new(wrapper.as_os_str().as_bytes())?,
                        wrapper_args,
                        Some(wrapper),
                    )
                }
                None => (path, args, None),
            };

            // The Rust runtime ignores `SIGPIPE` in this process, and the program would inherit
            // that through `execve`, so `yes` in `mirrord exec -- yes | head -1` would fail with
            // `EPIPE` instead of ending quietly, as it does in a shell. `std::process::Command`
            // restores the default for the programs that it spawns in the same way.
            // SAFETY: neither disposition is a handler.
            let _ = unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl) };

            // The execve hook is not yet active and does not hijack this call.
            let errno = nix::unistd::execve(&path, args.as_slice(), env.as_slice())
                .expect_err("call to execve cannot succeed");
            // SAFETY: as above.
            let _ = unsafe { signal(Signal::SIGPIPE, SigHandler::SigIgn) };
            error!("Couldn't execute {:?}", errno);
            analytics.set_error(AnalyticsError::BinaryExecuteFailed);

            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if errno == Errno::EBADARCH {
                // "Bad CPU type in executable"
                if _did_sip_patch {
                    return Err(CliError::RosettaMissing(binary));
                }
            }

            if errno == nix::errno::Errno::E2BIG {
                #[cfg(target_os = "linux")]
                if config.runs_under_seccomp_layer() {
                    return Err(layer_linux::SeccompLayerError::ExecveE2Big.into());
                }
                return Err(CliError::ExecveE2Big);
            }

            // The wrapper executes the program later, so this `execve` only failed to execute the
            // CLI itself, for example because an update replaced its binary.
            if let Some(wrapper) = wrapper {
                return Err(CliError::WrapperExecuteFailed(wrapper, errno));
            }

            let mut user_args = binary_args;
            user_args.truncate(user_args.len().saturating_sub(appended_args));
            Err(CliError::BinaryExecuteFailed(binary, user_args))
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(target_os = "windows")]
async fn run_process_with_mirrord<P>(
    binary: String,
    binary_args: Vec<String>,
    env_vars: process_env::ProcessEnv,
    injection_method: InjectionMethod,
    _did_sip_patch: bool,
    progress: P,
    analytics: &mut AnalyticsReporter,
    _config: &LayerConfig,
    debug_trigger: Option<Trigger>,
) -> CliResult<()>
where
    P: Progress,
{
    // Let Windows handle executable resolution naturally
    // Don't force .exe extension - Windows will try .exe, .bat, .cmd, etc. automatically
    let binary_name = binary.clone();

    let binary_path = process_which(&binary_name).map_err(|e| {
        error!("process_which failed: {:?}", e);
        analytics.set_error(AnalyticsError::BinaryExecuteFailed);
        e
    })?;
    let binary_path_str = binary_path.to_string_lossy().to_string();

    // Build `lpCommandLine` with CRT-compatible quoting. A naive space-join would split
    // any argument containing a space (e.g. an executable under `C:\Program Files\...`),
    // corrupting the child's `argv`.
    let command_line = match binary_args.split_first() {
        Some((exe, rest)) => build_command_line(exe, rest),
        None => String::new(),
    };

    // spawn the process (including mirrord layer injection and wait for initialization)
    let exit_code = LayerManagedProcess::execute(
        Some(binary_path_str),
        command_line,
        // current_directory (inherit from parent)
        None,
        env_vars,
        injection_method,
        // `mirrord exec` runs-and-waits; bind the child tree to this process so an
        // abrupt kill can't leave the layer-loaded child (and thus the agent) alive.
        true,
        // On Windows `exec` holds the program itself, from outside: the launch keeps it suspended
        // once its layer is ready, until an IDE releases it. A runtime hold needs none of that:
        // the runtime pauses itself.
        debug_trigger == Some(Trigger::Process),
        Some(progress),
    )
    .and_then(|managed_process| managed_process.wait_until_exit())
    .map_err(|e| {
        error!("Failed to create process: {:?}", e);
        analytics.set_error(AnalyticsError::BinaryExecuteFailed);
        CliError::WindowsBinaryExecuteFailed(binary.clone(), Box::new(e))
    })?;

    // Exit with the same code as the child process
    std::process::exit(exit_code as i32);
}

/// Prints config summary as multiple info messages, using the given [`Progress`].
pub(crate) fn print_config<P>(
    progress: &P,
    command: Option<&[String]>,
    config: &LayerConfig,
    config_file_path: Option<&str>,
    operator_used: bool,
) where
    P: Progress,
{
    if let Some(cmd) = command {
        progress.info(&format!("Running command: {}", cmd.join(" ")));
    }

    let target_and_config_path_info = format!(
        "{}, {}",
        match &config.target.path {
            Some(path) => {
                format!("mirrord will target: {}", path)
            }
            None => "mirrord will run without a target".into(),
        },
        match config_file_path {
            Some(path) => {
                format!("the configuration file was loaded from {path}")
            }
            None => "no configuration file was loaded".into(),
        }
    );
    progress.info(&target_and_config_path_info);

    let operator_info = format!(
        "mirrord will run {} the mirrord Operator",
        if operator_used { "with" } else { "without" },
    );
    progress.info(&operator_info);

    let exclude = config.feature.env.exclude.as_ref();
    let include = config.feature.env.include.as_ref();
    let env_info = if let Some(excluded) = exclude {
        if excluded.clone().to_vec().contains(&String::from("*")) {
            "no"
        } else {
            "not all"
        }
    } else if include.is_some() {
        "not all"
    } else {
        "all"
    };
    progress.info(&format!(
        "env: {} remote environment variables will be fetched",
        env_info
    ));

    let fs_info = match config.feature.fs.mode {
        FsModeConfig::Read => "read from the remote",
        FsModeConfig::Write => "read from and write to the remote",
        _ => "read and write locally",
    };
    progress.info(&format!("fs: file operations will default to {}", fs_info));

    let incoming_info = match config.feature.network.incoming.mode {
        IncomingMode::Mirror => "mirrored",
        IncomingMode::Steal => "stolen",
        IncomingMode::Off => "ignored",
    };
    progress.info(&format!(
        "incoming: incoming traffic will be {}",
        incoming_info
    ));

    let outgoing_info = match (
        config.feature.network.outgoing.tcp,
        config.feature.network.outgoing.udp,
    ) {
        (true, true) => "enabled on TCP and UDP",
        (true, false) => "enabled on TCP",
        (false, true) => "enabled on UDP",
        (false, false) => "disabled on TCP and UDP",
    };
    progress.info(&format!("outgoing: forwarding is {}", outgoing_info));

    let dns_info = match &config.feature.network.dns {
        DnsConfig { enabled: false, .. } => "locally",
        DnsConfig {
            enabled: true,
            filter: None,
        } => "remotely",
        DnsConfig {
            enabled: true,
            filter: Some(DnsFilterConfig::Remote(filters)),
        } if filters.is_empty() => "locally",
        DnsConfig {
            enabled: true,
            filter: Some(DnsFilterConfig::Local(filters)),
        } if filters.is_empty() => "remotely",
        DnsConfig {
            enabled: true,
            filter: Some(DnsFilterConfig::Remote(..)),
        } => "locally with exceptions",
        DnsConfig {
            enabled: true,
            filter: Some(DnsFilterConfig::Local(..)),
        } => "remotely with exceptions",
    };
    progress.info(&format!("dns: DNS will be resolved {}", dns_info));

    progress.info(&format!(
        "internal proxy: logs will be written to {}",
        config.internal_proxy.log_destination.display()
    ));

    if operator_used {
        progress.info(&format!(
            "Session key: {}\nIf enabled, a `mirrord-key` header with this value will be injected \
into redirected HTTP requests and their responses, and into the queue-split messages routed to \
this session.",
            config.key.as_str()
        ));
    }
}

#[mirrord_macros::boxed_future]
async fn exec(
    args: &ExecArgs,
    watch: drain::Watch,
    user_data: &mut UserData,
    progress: &mut ProgressTracker,
    mirrord_for_ci: Option<MirrordCi>,
) -> CliResult<()> {
    ensure_not_nested()?;

    if !args.params.disable_version_check {
        prompt_outdated_version(progress).await;
    }
    info!(
        "Launching {:?} with arguments {:?}",
        args.binary, args.binary_args
    );

    let container_detection =
        Regex::new("docker|podman|nerdctl").expect("Failed building container detection regex!");
    if container_detection.is_match(&args.binary) {
        progress.warning(EXEC_CONTAINER_BINARY);
    }

    if !(args.params.no_tcp_outgoing || args.params.no_udp_outgoing) && args.params.no_remote_dns {
        warn!(
            "TCP/UDP outgoing enabled without remote DNS might cause issues when local machine has IPv6 enabled but remote cluster doesn't"
        )
    }

    let mut cfg_context = ConfigContext::default()
        .override_envs(args.params.as_env_vars())
        .override_env_opt("MIRRORD_SHARE", args.share.then_some("true"));
    cfg_context = apply_test_env_overrides(cfg_context);

    let (config_file_path, mut config) = util::resolve_config(&mut cfg_context).await?;

    crate::profile::apply_profile_if_configured(&mut config, progress).await?;

    // Before the local Redis branch starts, so a misconfigured session starts nothing.
    let result = config.verify(&mut cfg_context);
    for warning in cfg_context.into_warnings() {
        progress.warning(&warning);
    }
    result?;

    let _local_redis: Option<local_redis::LocalRedis> = if let Some(redis_config) =
        config.feature.db_branches.iter().find_map(|branch| {
            if let DatabaseBranchConfig::Redis(redis_config) = branch
                && let RedisBranchConfig::Local(local_redis_config) = &**redis_config
            {
                return Some(local_redis_config.clone());
            }
            None
        }) {
        let port = redis_config.local.port;
        let redis_instance_id = resolve_branch_id(&redis_config.id, config.key.as_str(), progress);
        let redis_container_name = format!("mirrord-redis-{redis_instance_id}");

        // Get the override variable and build the appropriate connection string
        if let Some(variable) = redis_config.connection.override_variable() {
            let local_conn =
                local_redis::build_local_connection_string(port, &redis_config.connection);
            config
                .feature
                .env
                .r#override
                .get_or_insert_with(Default::default)
                .insert(variable.to_owned(), local_conn);
        }

        // Auto-configure: ignore localhost so traffic goes directly to local Redis
        config.feature.network.outgoing.ignore_localhost = true;

        Some(local_redis::start(progress, &redis_config.local, redis_container_name).await?)
    } else {
        None
    };

    #[cfg(unix)]
    if let Some(ref redis) = _local_redis
        && let Err(e) = redis.spawn_cleanup_guardian()
    {
        warn!(?e, "Failed to spawn cleanup guardian for local Redis");
    }

    let mut analytics = AnalyticsReporter::only_error(
        config.telemetry,
        Default::default(),
        watch.clone(),
        user_data.machine_id(),
        Some(config.key.as_str().to_owned()),
    );
    (&config).collect_analytics(analytics.get_mut());
    if let Some(correlation_id) = read_correlation_id_from_env() {
        analytics.get_mut().add("correlation_id", correlation_id);
    }

    analytics
        .get_mut()
        .add("key_length", config.key.analytics_len());

    #[cfg(target_os = "macos")]
    if config.telemetry
        && config.operator != Some(true)
        && let Err(error) = prompt_sip_report(progress, watch.clone(), user_data.machine_id()).await
    {
        progress.warning(&error.to_string());
    }

    let res = exec_process(
        config,
        config_file_path.as_deref(),
        args,
        progress,
        &mut analytics,
        user_data,
        mirrord_for_ci,
    )
    .await;

    if res.is_err() && !analytics.has_error() {
        analytics.set_error(AnalyticsError::Unknown);
    }
    res
}

#[mirrord_macros::boxed_future]
async fn port_forward(
    args: &PortForwardArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    fn hash_port_mappings(
        args: &PortForwardArgs,
    ) -> CliResult<HashMap<SocketAddr, (RemoteAddr, u16)>, PortForwardError> {
        let port_mappings = &args.port_mapping;
        let mut mappings: HashMap<SocketAddr, (RemoteAddr, u16)> =
            HashMap::with_capacity(port_mappings.len());
        for mapping in port_mappings {
            if mappings
                .insert(mapping.local, mapping.remote.clone())
                .is_some()
            {
                // two mappings shared a key thus keys were not unique
                return Err(PortForwardError::PortMapSetupError(mapping.local));
            }
        }
        Ok(mappings)
    }

    fn hash_rev_port_mappings(
        args: &PortForwardArgs,
    ) -> CliResult<HashMap<RemotePort, LocalPort>, PortForwardError> {
        let port_mappings = &args.reverse_port_mapping;
        let mut mappings: HashMap<RemotePort, LocalPort> =
            HashMap::with_capacity(port_mappings.len());
        for mapping in port_mappings {
            // check destinations are unique
            if mappings.insert(mapping.remote, mapping.local).is_some() {
                // two mappings shared a key thus keys were not unique
                return Err(PortForwardError::ReversePortMapSetupError(mapping.remote));
            }
        }
        Ok(mappings)
    }

    let mut progress = ProgressTracker::from_env("mirrord port-forward");
    progress.warning("Port forwarding is currently an unstable feature and subject to change. See https://github.com/metalbear-co/mirrord/issues/2640 for more info.");

    // validate that mappings have unique local ports and reverse mappings have unique remote ports
    // before we do any more setup, keeping the hashmaps for calling PortForwarder/Reverse
    // it would be nicer to do this with clap but we're limited by the derive interface
    let port_mappings = hash_port_mappings(args)?;
    let rev_port_mappings = hash_rev_port_mappings(args)?;

    if !args.disable_version_check {
        prompt_outdated_version(&progress).await;
    }

    let mut cfg_context = ConfigContext::default()
        .override_envs(args.target.as_env_vars())
        .override_envs(args.agent.as_env_vars())
        .override_env_opt("MIRRORD_TELEMETRY", args.no_telemetry.then_some("false"))
        .override_env_opt(
            "MIRRORD_ACCEPT_INVALID_CERTIFICATES",
            args.accept_invalid_certificates.map(|accept| {
                if accept {
                    warn!("Accepting invalid certificates");
                    "true"
                } else {
                    "false"
                }
            }),
        )
        .override_env_opt("MIRRORD_KUBE_CONTEXT", args.context.as_ref())
        .override_env_opt(LayerConfig::FILE_PATH_ENV, args.config_file.as_ref());
    let mut config = util::resolve_layer_config(&mut cfg_context).await?;
    if config.share {
        return Err(LocalShareError::UnsupportedPortForward.into());
    }

    crate::profile::apply_profile_if_configured(&mut config, &progress).await?;

    let mut analytics = AnalyticsReporter::new(
        config.telemetry,
        ExecutionKind::PortForward,
        watch,
        user_data.machine_id(),
        Some(config.key.as_str().to_owned()),
    );
    (&config).collect_analytics(analytics.get_mut());

    let result = config.verify(&mut cfg_context);
    for warning in cfg_context.into_warnings() {
        progress.warning(&warning);
    }
    result?;

    let branch_name = GIT_BRANCH.clone();
    let mirrord_for_ci = MirrordCi::new(CiCommonArgs::default())?;

    let mut connector = create_and_connect(
        &mut config,
        &mut progress,
        &mut analytics,
        branch_name,
        mirrord_for_ci.api_key().map(|_| &mirrord_for_ci),
        None,
    )
    .await?
    .connector;

    let friendly = |err| match err {
        connector::ConnectionError::AgentPortForward(error) => {
            CliError::friendlier_error_or_else(error.into(), CliError::PortForwardingSetupError)
        }
        _ => CliError::PortForwardingError(err.into()),
    };

    let connection = Connection::from_channel(connector.connect().await.map_err(friendly)?);

    let connection_2 = Connection::from_channel(connector.connect().await.map_err(friendly)?);

    progress.success(Some(SESSION_READY_MESSAGE));
    let _ = tokio::try_join!(
        async {
            if !args.port_mapping.is_empty() {
                let (agent_tx, agent_rx) = connection.destructure();
                let mut port_forward =
                    PortForwarder::new(agent_tx, agent_rx, port_mappings, None).await?;
                port_forward.run().await.map_err(|error| error.into())
            } else {
                Ok::<(), CliError>(())
            }
        },
        async {
            if !args.reverse_port_mapping.is_empty() {
                let mut port_forward = ReversePortForwarder::new(
                    connection_2,
                    rev_port_mappings,
                    config.feature.network.incoming,
                    Duration::from_millis(config.experimental.idle_local_http_connection_timeout),
                )
                .await?;
                port_forward.run().await.map_err(|error| error.into())
            } else {
                Ok::<(), CliError>(())
            }
        }
    )?;

    Ok(())
}

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> miette::Result<()> {
    // Armed before anything else runs: in a debug build, parsing the arguments alone takes about
    // half a megabyte of stack.
    #[cfg(target_os = "windows")]
    mirrord_utils_win::diagnostics::stack::report_stack_overflows();

    rustls::crypto::CryptoProvider::install_default(rustls::crypto::aws_lc_rs::default_provider())
        .expect("Failed to install crypto provider");

    // Ensure Windows consoles have VT enabled or fall back to dumb progress before we start
    // logging.
    #[cfg(target_os = "windows")]
    console::ensure_vt_or_dumb_progress();

    // IDEA plugin dispatches Java runs through a fake JDK whose `bin/java.exe`
    // is a copy of this binary. When invoked under that name, skip clap entirely
    // and run the `pitm` flow on the real java.exe (path passed via env var).
    #[cfg(target_os = "windows")]
    if let Some(result) = pitm::run_as_java_launcher() {
        return result;
    }

    let cli = Cli::parse();

    // The roles fork, so they must run before anything starts a thread, like the runtime below.
    #[cfg(target_os = "linux")]
    if let Commands::LayerLinux(role) = cli.commands {
        role.run(&["layer-linux"])
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CliError::RuntimeError)?;

    let (signal, watch) = drain::channel();

    // The IDE plugins parse the JSON error from stderr, so they must not get the environment.
    let print_kube_environment = !logging::reports_json_errors(&cli.commands);
    let all_namespaces = cli.commands.all_namespaces();

    let res: CliResult<(), CliError> = rt.block_on(async move {
        logging::init_tracing_registry(&cli.commands, watch.clone()).await?;

        let mut user_data = UserData::from_default_path()
            .await
            .inspect_err(|fail| trace!(?fail, "Failed initializing `UserData`!"))
            .unwrap_or_default();
        match cli.commands {
            Commands::Exec(args) => {
                if ci_api_key_available()?.is_some() {
                    let mut progress = ProgressTracker::from_env("mirrord exec");
                    progress.warning("Detected `mirrord exec` running with a CI token.");
                    progress.info(
                        "This run is being handled as a mirrord CI session. \
                        For future compatibility, please migrate to: `mirrord ci start` \
                        More details can be found here: \
                        https://metalbear.com/mirrord/docs/using-mirrord/mirrord-for-ci",
                    );
                    progress.success(None);
                    drop(progress);

                    let ci_args = CiArgs {
                        command: CiCommand::Start(Box::new(CiStartArgs {
                            exec_args: args,
                            ci_common_args: CiCommonArgs {
                                foreground: true,
                                environment: None,
                                pipeline: None,
                                triggered_by: None,
                            },
                        })),
                    };
                    windows_unsupported!(args, "ci", {
                        ci::ci_command(ci_args, watch, &mut user_data).await?
                    });
                } else {
                    let mut progress = ProgressTracker::from_env("mirrord exec");
                    exec(&args, watch, &mut user_data, &mut progress, None).await?
                }
            }
            Commands::Dump(args) => windows_unsupported!(args, "dump", {
                dump_command(&args, watch, &user_data).await?
            }),
            Commands::Extract { path } => {
                extract_library(
                    Some(path),
                    &ProgressTracker::from_env("mirrord extract library..."),
                    false,
                )?;
            }
            Commands::ListTargets(args) => {
                let rich_output = std::env::var(ListTargetArgs::RICH_OUTPUT_ENV)
                    .ok()
                    .and_then(|value| value.parse::<bool>().ok())
                    .unwrap_or_default();

                list::print_targets(*args, rich_output).await?
            }
            Commands::Operator(args) => {
                operator_command(*args, watch, &user_data).await?;
            }
            Commands::ExtensionExec(args) => {
                extension_exec(*args, watch, &user_data).await?;
            }
            Commands::InternalProxy {
                port,
                mirrord_for_ci,
                ..
            } => {
                let config = mirrord_config::util::read_resolved_config()?;
                let shutdown_handler =
                    internal_proxy::install_ci_shutdown_handler(mirrord_for_ci.is_some())?;

                if let Some(session_dir) = mirrord_for_ci {
                    MirrordCi::prepare_intproxy(&session_dir, &shutdown_handler).await?;
                }

                logging::init_intproxy_tracing_registry(&config).await?;
                internal_proxy::proxy(config, port, watch, &user_data, shutdown_handler).await?
            }
            #[cfg(windows)]
            Commands::CrashMonitor { port, root_pid, .. } => {
                crash_monitor::monitor(port, root_pid).await?
            }
            Commands::VerifyConfig(args) => verify_config(args).await?,
            Commands::Completions(args) => {
                let mut cmd = Cli::command_for_completions();
                generate(args.shell, &mut cmd, "mirrord", &mut std::io::stdout());
            }
            Commands::Teams => {
                windows_unsupported!((), "teams", { teams::navigate_to_intro().await })
            }
            Commands::Diagnose(args) => diagnose_command(*args, watch, &user_data).await?,
            Commands::Container(args) => windows_unsupported!(args, "container", {
                let mut progress = ProgressTracker::from_env("mirrord container");

                let (runtime_args, exec_params) = args.into_parts();

                let exit_code = container_command(
                    runtime_args,
                    exec_params,
                    watch,
                    &user_data,
                    &mut progress,
                    None,
                )
                .await?;

                if exit_code != 0 {
                    std::process::exit(exit_code);
                }
            }),
            Commands::ExtensionContainer(args) => windows_unsupported!(args, "container-ext", {
                let mut progress = ProgressTracker::try_from_env("mirrord preparing to launch")
                    .unwrap_or_else(|| JsonProgress::new("mirrord preparing to launch").into());

                container_ext_command(
                    args.config_file,
                    args.target,
                    watch,
                    &user_data,
                    &mut progress,
                    None,
                )
                .await?
            }),
            Commands::ExternalProxy { port, .. } => windows_unsupported!(port, "extproxy", {
                let config = mirrord_config::util::read_resolved_config()?;

                logging::init_extproxy_tracing_registry(&config).await?;
                external_proxy::proxy(config, port, watch, &user_data).await?
            }),
            Commands::PortForward(args) => port_forward(&args, watch, &user_data).await?,
            Commands::Vpn(args) => {
                windows_unsupported!(args, "vpn", { vpn::vpn_command(*args).await? })
            }
            Commands::Newsletter => newsletter::newsletter_command().await,
            Commands::Ci(args) => windows_unsupported!(args, "ci", {
                ci::ci_command(*args, watch, &mut user_data).await?
            }),
            Commands::GlobalConfig(args) => global_config_command(*args).await?,
            Commands::Preview(args) => preview::preview_command(*args, watch, &user_data).await?,
            Commands::Subscribe(args) => subscribe::subscribe_command(*args).await?,
            Commands::Up(args) => up::up_command(*args, watch, &user_data).await?,
            Commands::DbBranches(args) => db_branches_command(*args).await?,
            Commands::Queues(args) => queues::queues_command(*args).await?,
            Commands::Fix(args) => fix::fix_command(args).await?,
            Commands::Login(args) => login::login_command(*args).await?,
            Commands::Logout(args) => login::logout_command(*args).await?,
            Commands::Whoami(args) => login::whoami_command(args).await?,
            #[cfg(windows)]
            Commands::Attach(args) => {
                let progress = ProgressTracker::from_env("mirrord attach");
                attach::attach_command(args, &progress)?;
            }
            #[cfg(windows)]
            Commands::Pitm(args) => pitm::pitm_command(args)?,
            Commands::Tui => windows_unsupported!((), "tui", {
                tui::tui_command(watch.clone(), &user_data).await?
            }),
            Commands::Mcp => mcp::mcp_command(watch.clone(), &user_data).await?,
            Commands::Ui { args, command } => ui::ui_command(*args, command, "/").await?,
            Commands::Wizard {
                args,
                no_telemetry,
                tui,
            } => ui::wizard_command(args, no_telemetry, tui, watch, &user_data).await?,
            Commands::Chaos(args) => ui::chaos_command(args).await?,
            Commands::Replay(args) => replay::replay_command(*args).await?,
            Commands::Session(args) => session::session_command(*args).await?,
            Commands::Kill(args) => session::kill_command(*args).await?,
            #[cfg(unix)]
            Commands::CleanupGuardian {
                watch_pid,
                container_runtime,
                container_name,
                process_pid,
            } => {
                util::run_cleanup_guardian(
                    watch_pid,
                    container_runtime,
                    container_name,
                    process_pid,
                );
            }
            Commands::PrintSchema => {
                let schema = schemars::schema_for!(LayerFileConfig);
                println!("{}", serde_json::to_string_pretty(&schema).unwrap());
            }
            #[cfg(target_os = "linux")]
            Commands::LayerLinux(_) => {
                unreachable!("the seccomp layer's roles run before the runtime starts")
            }
        };

        Ok(())
    });

    rt.block_on(async move {
        tokio::time::timeout(Duration::from_secs(10), signal.drain())
            .await
            .is_err()
            .then(|| {
                warn!("Failed to drain in a timely manner, ongoing tasks dropped.");
            });
    });

    if res.is_err() && print_kube_environment {
        error::print_run_kube_environment(all_namespaces);
    }

    res.map_err(Into::into)
}

/// Make sure we're not running nested inside another mirrord exec
fn ensure_not_nested() -> CliResult<()> {
    match std::env::var(mirrord_config::LayerConfig::RESOLVED_CONFIG_ENV) {
        Ok(_) => Err(CliError::NestedExec),
        Err(_) => Ok(()),
    }
}

/// Sends a request to the `analytics-server` at `/get-latest-version` to check if the mirrord
/// version being used is outdated.
///
/// We send some extra information in the query params of this request, to help us identify the
/// `source` (cli, or some IDE), `platform` (linux, macos, windows), and if we're running in ci.
async fn prompt_outdated_version(progress: &ProgressTracker) {
    let mut progress = progress.subtask("version check");
    let check_version: bool = std::env::var("MIRRORD_CHECK_VERSION")
        .map(|s| s.parse().unwrap_or(true))
        .unwrap_or(true);

    if check_version {
        let result: Result<(), Box<dyn std::error::Error>> = async {
            let client = reqwest::Client::builder()
                .user_agent(format!("mirrord-cli/{CURRENT_VERSION}"))
                .build()
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;

            let sent = client
                .get(format!(
                    "https://version.mirrord.dev/get-latest-version?source=2&currentVersion={version}&platform={platform}",
                    version = CURRENT_VERSION,
                    platform = std::env::consts::OS,
                ))
                .timeout(Duration::from_secs(1))
                .send().await.map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;

            let latest_version = Version::parse(&sent.text().await.unwrap())
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;

            if latest_version > Version::parse(CURRENT_VERSION).unwrap() {
                let is_homebrew = which("mirrord")
                    .ok()
                    .map(|mirrord_path| mirrord_path.to_string_lossy().contains("homebrew"))
                    .unwrap_or_default();
                let command = if is_homebrew {
                    "brew upgrade metalbear-co/mirrord/mirrord"
                } else {
                    "curl -fsSL https://raw.githubusercontent.com/metalbear-co/mirrord/main/scripts/install.sh | bash"
                };
                progress.print(&format!(
                    "New mirrord version available: {latest_version}. To update, run: `{command}`."
                ));
                progress.print(
                    "To disable version checks, set env variable MIRRORD_CHECK_VERSION to 'false'.",
                );
                progress.success(Some(&format!("update to {latest_version} available")));
            } else {
                progress.success(Some("running on latest!"));
            }

            Ok(())
        }
        .await;

        result.ok();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    use clap::Parser;
    #[cfg(windows)]
    use mirrord_layer_lib::process::windows::environment::WindowsEnv;
    #[cfg(windows)]
    use mirrord_progress::MIRRORD_PROGRESS_ENV;
    #[cfg(windows)]
    use mirrord_up::SESSION_OUTPUT_JSON;
    use rstest::rstest;

    #[cfg(windows)]
    use crate::SESSION_OUTPUT_ENV;
    use crate::{Cli, Commands, ci::MIRRORD_CI_API_KEY, compose_exec_environment, process_env};

    /// `feature.env.unset` removes an inherited variable whatever the case of its name, even on
    /// platforms whose names are case-sensitive.
    #[test]
    fn exec_environment_unsets_names_case_insensitively() {
        let env = compose_exec_environment(
            process_env::from_entries([
                ("aws_profile", "lower".to_owned()),
                ("Aws_Profile", "mixed".to_owned()),
                ("KEPT", "kept".to_owned()),
            ]),
            &HashMap::new(),
            &["AWS_PROFILE".to_owned()],
            None,
        );
        assert_eq!(process_env::get(&env, "aws_profile"), None);
        assert_eq!(process_env::get(&env, "Aws_Profile"), None);
        assert_eq!(process_env::get(&env, "KEPT"), Some("kept"));
    }

    /// The program gets the inherited variables whose names or values aren't UTF-8 unchanged, even
    /// when `feature.env.unset` names other variables. The unset compares names as strings, so it
    /// must keep the names that aren't UTF-8.
    #[cfg(unix)]
    #[test]
    fn exec_environment_keeps_what_isnt_utf8() {
        let name = OsString::from_vec(b"NAME_\xff".to_vec());
        let value = OsString::from_vec(b"\xff".to_vec());
        let env = compose_exec_environment(
            process_env::ProcessEnv::from([(name.clone(), value.clone())]),
            &HashMap::new(),
            &["OTHER".to_owned()],
            None,
        );
        assert_eq!(env.get(&name), Some(&value));
    }

    /// The program keeps the libraries of an inherited `LD_PRELOAD` (or `DYLD_INSERT_LIBRARIES`)
    /// whose value isn't UTF-8, and gets the layer after them, when the CLI injects the layer. The
    /// overrides then set the variable to the layer alone, because
    /// `MirrordExecution::start_internal` can't read the inherited value as a string. Without the
    /// layer, as under the seccomp layer, an override of the variable from the configuration
    /// replaces the inherited value.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[rstest]
    #[case::injected_layer(Some("/layer.so"), "/layer.so", b"/lib\xff.so:/layer.so")]
    #[case::no_layer(None, "/override.so", b"/override.so")]
    fn exec_environment_with_a_preload_that_isnt_utf8(
        #[case] layer_path: Option<&str>,
        #[case] overridden: &str,
        #[case] expected: &[u8],
    ) {
        let name = OsString::from(crate::execution::INJECTION_ENV_VAR);
        let env = compose_exec_environment(
            process_env::ProcessEnv::from([(
                name.clone(),
                OsString::from_vec(b"/lib\xff.so".to_vec()),
            )]),
            &HashMap::from([(
                crate::execution::INJECTION_ENV_VAR.to_owned(),
                overridden.to_owned(),
            )]),
            &[],
            layer_path,
        );
        assert_eq!(env.get(&name), Some(&OsString::from_vec(expected.to_vec())));
    }

    /// Windows matches names case-insensitively when overriding or removing them, including
    /// the CLI's JSON error request, which the app must not inherit.
    #[cfg(windows)]
    #[test]
    fn exec_environment_matches_names_case_insensitively() {
        let env = compose_exec_environment(
            WindowsEnv::from_ordered_entries([
                ("Path".to_owned(), "C:\\inherited".to_owned()),
                ("Temp".to_owned(), "C:\\temp".to_owned()),
                (
                    SESSION_OUTPUT_ENV.to_owned(),
                    SESSION_OUTPUT_JSON.to_owned(),
                ),
            ]),
            &HashMap::from([
                ("PATH".to_owned(), "C:\\override".to_owned()),
                (
                    SESSION_OUTPUT_ENV.to_ascii_lowercase(),
                    SESSION_OUTPUT_JSON.to_owned(),
                ),
            ]),
            &["TEMP".to_owned()],
            None,
        );
        assert_eq!(
            env.iter().collect::<Vec<_>>(),
            [(MIRRORD_PROGRESS_ENV, "off"), ("PATH", "C:\\override")],
            "the app inherits neither unset variables nor the CLI's JSON error request",
        );
    }

    /// The user's process does not get the CI API key, also when an override sets it.
    #[test]
    fn exec_environment_drops_ci_api_key() {
        let env = compose_exec_environment(
            process_env::from_entries([
                (MIRRORD_CI_API_KEY, "inherited".to_owned()),
                ("KEPT", "value".to_owned()),
            ]),
            &HashMap::from([(MIRRORD_CI_API_KEY.to_owned(), "override".to_owned())]),
            &[],
            None,
        );

        assert_eq!(process_env::get(&env, MIRRORD_CI_API_KEY), None);
        assert_eq!(process_env::get(&env, "KEPT"), Some("value"));
    }

    /// Verifies that
    /// [`ExecParams::accept_invalid_certificates`](crate::config::ExecParams::accept_invalid_certificates)
    /// and [`PortForwardArgs::accept_invalid_certificates`](crate::config::PortForwardArgs::accept_invalid_certificates)
    /// correctly parse from command line arguments.
    #[rstest]
    #[case(&["mirrord", "exec", "-c", "--", "echo", "hello"], Some(true))]
    #[case(&["mirrord", "exec", "-c=true", "--", "echo", "hello"], Some(true))]
    #[case(&["mirrord", "exec", "-c=false", "--", "echo", "hello"], Some(false))]
    #[case(&["mirrord", "exec", "--", "echo", "hello"], None)]
    #[case(&["mirrord", "port-forward", "-c", "-L", "8080:py-serv:80"], Some(true))]
    #[case(&["mirrord", "port-forward", "-c=true", "-L", "8080:py-serv:80"], Some(true))]
    #[case(&["mirrord", "port-forward", "-c=false", "-L", "8080:py-serv:80"], Some(false))]
    #[case(&["mirrord", "port-forward", "-L", "8080:py-serv:80"], None)]
    fn parse_accept_invalid_certificates(
        #[case] args: &[&str],
        #[case] expected_value: Option<bool>,
    ) {
        match Cli::parse_from(args).commands {
            Commands::Exec(params) if *args.get(1).unwrap() == "exec" => {
                assert_eq!(params.params.accept_invalid_certificates, expected_value)
            }
            Commands::PortForward(params) if *args.get(1).unwrap() == "port-forward" => {
                assert_eq!(params.accept_invalid_certificates, expected_value)
            }
            other => panic!("unexpected args parsed: {other:?}"),
        }
    }
}
