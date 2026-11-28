use mirrord_analytics::{AnalyticsError, AnalyticsReporter, Reporter};
use mirrord_config::{LayerConfig, config::ConfigContext};
use mirrord_progress::{JsonProgress, Progress, ProgressTracker};

use crate::{
    CliResult,
    config::ExtensionExecArgs,
    data::UserData,
    execution::{CrashReporting, MirrordExecution, report_share_link},
    print_config,
    queue_splitting::suggest_queue_splitting,
};

/// Actually facilitate execution after all preparations were complete
async fn mirrord_exec(
    #[cfg(target_os = "macos")] executable: Option<&str>,
    mut config: LayerConfig,
    mut progress: ProgressTracker,
    analytics: &mut AnalyticsReporter,
    config_file_path: Option<&str>,
) -> CliResult<()> {
    #[cfg(target_os = "macos")]
    crate::util::maybe_enable_santa_mode();

    let execution_info = MirrordExecution::start_internal(
        &mut config,
        false,
        #[cfg(target_os = "macos")]
        executable,
        #[cfg(target_os = "macos")]
        None,
        &mut progress,
        analytics,
        None,
        CrashReporting::Disabled,
    )
    .await?;

    // Check if MIRRORD_EXT_PRINT_CONFIG is set to TRUE and print config if so
    if std::env::var("MIRRORD_EXT_PRINT_CONFIG")
        .ok()
        .map(|v| v.to_uppercase() == "TRUE")
        .unwrap_or(false)
    {
        let mut sub_progress_config = progress.subtask("config summary");
        print_config(
            &sub_progress_config,
            None, // No command in extension context
            &config,
            config_file_path,
            execution_info.uses_operator,
        );
        sub_progress_config.success(Some("config summary"));
    }

    suggest_queue_splitting(
        &config,
        &execution_info.environment,
        execution_info.uses_operator,
        &mut progress,
    )?;

    // The IDEs stop reading the CLI's output at the execution JSON below, so the link goes first.
    if let Some(link) = &execution_info.share_link {
        let line_mode = progress.line_mode();
        report_share_link(&mut progress, line_mode, link, &config)?;
    }

    let output = serde_json::to_string(&execution_info)?;
    progress.success(Some(&output));
    execution_info.wait().await?;

    Ok(())
}

/// Facilitate the execution of a process using mirrord by an IDE extension
#[mirrord_macros::boxed_future]
pub(crate) async fn extension_exec(
    args: ExtensionExecArgs,
    watch: drain::Watch,
    user_data: &UserData,
) -> CliResult<()> {
    let progress = ProgressTracker::try_from_env("mirrord preparing to launch")
        .unwrap_or_else(|| JsonProgress::new("mirrord preparing to launch").into());

    let mut cfg_context = ConfigContext::default()
        .override_env_opt(LayerConfig::FILE_PATH_ENV, args.config_file.clone())
        .override_env_opt("MIRRORD_IMPERSONATED_TARGET", args.target);

    let mut config = crate::util::resolve_layer_config(&mut cfg_context).await?;
    crate::profile::apply_profile_if_configured(&mut config, &progress).await?;
    config.internal_proxy.wait_indefinitely_by_default();

    let mut analytics = AnalyticsReporter::only_error(
        config.telemetry,
        Default::default(),
        watch,
        user_data.machine_id(),
        Some(config.key.as_str().to_owned()),
    );

    analytics
        .get_mut()
        .add("key_length", config.key.analytics_len());

    let result = config.verify(&mut cfg_context);
    for warning in cfg_context.into_warnings() {
        progress.warning(&warning);
    }
    result?;

    // The IDE runs the program itself, with the environment that `mirrord_exec` prints, so the
    // program can't run under the seccomp layer's wrapper.
    if config.runs_under_seccomp_layer() {
        progress.warning(
            "The IDE extensions don't support `experimental.seccomp_layer`, so the program runs \
             under the `LD_PRELOAD` layer.",
        );
    }

    #[cfg(target_os = "linux")]
    {
        use std::path::Path;

        use crate::is_static;

        let is_static = args
            .executable
            .as_deref()
            .map(Path::new)
            .is_some_and(is_static::is_binary_static);
        if is_static {
            progress
                .warning("Target binary might not be dynamically linked. mirrord might not work!");
        }
    }

    #[cfg(target_os = "macos")]
    let execution_result = mirrord_exec(
        args.executable.as_deref(),
        config,
        progress,
        &mut analytics,
        args.config_file.as_ref().and_then(|p| p.to_str()),
    )
    .await;
    #[cfg(not(target_os = "macos"))]
    let execution_result = mirrord_exec(
        config,
        progress,
        &mut analytics,
        args.config_file.as_ref().and_then(|p| p.to_str()),
    )
    .await;

    if execution_result.is_err() && !analytics.has_error() {
        analytics.set_error(AnalyticsError::Unknown);
    }

    execution_result
}
