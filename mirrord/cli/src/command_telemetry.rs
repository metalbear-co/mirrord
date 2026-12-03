//! Reports each run of a CLI command, so that a new command is counted without telemetry code of
//! its own.
//!
//! A command doesn't send its own report, because it would then wait for the request before it
//! exits. It starts a second `mirrord` process, the sender, which sends the report, and doesn't
//! wait for the sender.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{self, Stdio},
    thread,
    time::Duration,
};

use clap::{ArgMatches, Command, parser::ValueSource};
use mirrord_analytics::{AnalyticsReporter, ReportTarget, Reporter, SanitizedString};
use mirrord_command::resolve_command;
use mirrord_config::{
    LayerConfig,
    config::{ConfigContext, EnvKey},
    util::MIRRORD_BRANCH_NAME_ENV,
};
use mirrord_up::{UpConfig, load_preview_up_config};
use uuid::Uuid;

use crate::ui::MIRRORD_SERVER_PORT_ENV_NAME;

/// The name of the hidden command that the sender runs.
pub(crate) const REPORT_COMMAND: &str = "report-command";

/// The `mirrord-up.yaml` that `mirrord up` and `mirrord preview up` read when the command line
/// names none.
const DEFAULT_UP_FILE: &str = "mirrord-up.yaml";

/// Commands that are made for a program to run, far more often than a person does: shells run
/// `mirrord completions` when they start, and the JSON output of `mirrord up list` is made for IDE
/// extensions, which would run it each time that they refresh their list of services.
///
/// A report of these runs would start a sender for every new shell and every refresh. The name of
/// the command doesn't say who ran it, so the runs of a person are skipped too.
const UNREPORTED_COMMANDS: [&str; 2] = ["completions", "up list"];

/// The longest time that the sender runs. A report that isn't sent by then is lost.
///
/// Nothing waits for the sender, so without the limit nothing would end one whose connection
/// stalls, or one that waits for a name lookup or for a file on a network drive that doesn't
/// answer.
const SENDER_TIME_LIMIT: Duration = Duration::from_secs(5);

/// The report of one run of a CLI command.
#[derive(Debug)]
pub(crate) struct CommandReport {
    /// The names of the command and its subcommands, such as `operator status`.
    ///
    /// The names come from the command definitions, so they hold nothing that the user typed.
    command: String,

    /// The file that the user named with `-f`.
    config_file: Option<PathBuf>,
}

impl CommandReport {
    /// Builds the report of the run that `matches` describes. `matches` is the parsed command
    /// line of `cli_definition`. Returns `None` for a run that isn't reported.
    ///
    /// These runs are not reported:
    /// - A command that the help hides. mirrord and the IDE extensions run most of those, such as
    ///   `intproxy` and `ext`. The rest are alpha, deprecated or not supported on the platform,
    ///   such as `vpn` and `operator setup`.
    /// - A command that mirrord started, as [`started_by_mirrord`] describes.
    /// - One of the [`UNREPORTED_COMMANDS`].
    /// - A run with `--no-telemetry` or `MIRRORD_TELEMETRY=false`. A config file can also turn
    ///   telemetry off. The sender checks that, in [`run_sender`], so that the command doesn't
    ///   spend time reading the file.
    /// - A run with a config that isn't a regular file, such as a pipe or standard input. Only
    ///   the command can read such a config, so the sender can't know its telemetry setting. The
    ///   configs of a run are the file that `-f` names, the file that `MIRRORD_CONFIG_FILE` names
    ///   and the `mirrord-up.yaml` of the working directory.
    /// - A run on Windows. A process there inherits every inheritable handle of the process that
    ///   starts it, so the sender would keep the output of the command open, and a program that
    ///   reads that output to its end would wait for the report.
    pub(crate) fn from_matches(cli_definition: &Command, matches: &ArgMatches) -> Option<Self> {
        let telemetry_off_in_environment =
            env::var("MIRRORD_TELEMETRY").is_ok_and(|value| value.parse() == Ok(false));
        if cfg!(not(unix)) || telemetry_off_in_environment || started_by_mirrord() {
            return None;
        }

        let mut names = Vec::new();
        let mut config_file = None;

        let (mut definition, mut matches) = (cli_definition, matches);
        while let Some((name, subcommand_matches)) = matches.subcommand()
            && let Some(subcommand) = definition.find_subcommand(name)
        {
            // Every command names `--no-telemetry` and `-f` the same way, so they are read by
            // name rather than from each command's own arguments.
            let no_telemetry = matches!(
                subcommand_matches.try_get_one::<bool>("no_telemetry"),
                Ok(Some(true))
            );
            if subcommand.is_hide_set() || no_telemetry {
                return None;
            }

            names.push(name);
            // A default of `-f` isn't a file that the user named.
            if let Ok(Some(mut paths)) = subcommand_matches.try_get_raw("config_file")
                && subcommand_matches.value_source("config_file") == Some(ValueSource::CommandLine)
            {
                config_file = paths.next().map(PathBuf::from).or(config_file);
            }

            (definition, matches) = (subcommand, subcommand_matches);
        }

        let command = names.join(" ");
        if UNREPORTED_COMMANDS.contains(&command.as_str()) {
            return None;
        }

        let config_in_environment = env::var_os(LayerConfig::FILE_PATH_ENV).map(PathBuf::from);
        // `-` names the standard input, even when the working directory has a file of that name.
        let named_configs_are_regular = [&config_file, &config_in_environment]
            .into_iter()
            .flatten()
            .all(|path| path.as_os_str() != "-" && path.is_file());
        // A `mirrord-up.yaml` that is missing is no config of the run.
        let up_file_is_regular_or_missing =
            fs::metadata(DEFAULT_UP_FILE).map_or(true, |file| file.is_file());

        (named_configs_are_regular && up_file_is_regular_or_missing).then_some(Self {
            command,
            config_file,
        })
    }

    /// Starts the sender, which is a `mirrord report-command` process, and returns without
    /// waiting for it to send the report.
    ///
    /// The sender is cut off from the command, so that nothing that waits for the command waits
    /// for the report:
    /// - It gets process 1 as its parent and its own session, as the cleanup guardian of a local
    ///   Redis does. So it outlives a command that exits first, and the program that `mirrord
    ///   exec` turns into doesn't become its parent. A container is the exception, because its
    ///   process 1 is the program that the container started with. When that program is
    ///   `mirrord`, the sender ends with the command, or becomes a child of the program that
    ///   `mirrord exec` turns into. When that program doesn't wait for its children, the sender
    ///   stays as a zombie until the container ends.
    /// - Its standard streams are `/dev/null`. So it doesn't keep the output of the command open,
    ///   and doesn't read a config that the command gets on its standard input.
    /// - It inherits no other file that the command has open on a descriptor below 1024, which
    ///   covers the files that a shell hands over. So it can't hold a lock or a pipe that another
    ///   program waits for.
    ///
    /// The report is lost when the sender can't start, because a command must not fail for it.
    pub(crate) fn send_detached(self, machine_id: Uuid) {
        let Ok(mirrord) = env::current_exe() else {
            return;
        };

        let mut sender = resolve_command(mirrord);
        sender
            .arg(REPORT_COMMAND)
            .arg(&self.command)
            .arg("--machine-id")
            .arg(machine_id.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(config_file) = &self.config_file {
            sender.arg("--config-file").arg(config_file);
        }
        // Without a branch name, the sender would run `git` to fill the templates of each config
        // that it reads. A fixed name gives the wrong answer only for a file that sets its
        // telemetry from the branch. An empty name counts as none, as it does where mirrord reads
        // the name.
        if env::var_os(MIRRORD_BRANCH_NAME_ENV).is_none_or(|name| name.is_empty()) {
            sender.env(MIRRORD_BRANCH_NAME_ENV, "branch");
        }

        // Windows starts no sender, as `from_matches` describes.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;

            use nix::{
                libc,
                unistd::{ForkResult, fork, setsid},
            };

            /// The sender inherits none of the files that the command has open on a descriptor
            /// from 3 to below this one. Its standard streams are `/dev/null`.
            ///
            /// Shells and other callers hand over files with low numbers. Covering every
            /// descriptor up to the limit of open files would take long where that limit is in
            /// the millions.
            const INHERITED_FD_LIMIT: libc::c_int = 1024;

            // SAFETY: the closure runs in the forked child before it executes `mirrord`, where
            // only async-signal-safe functions may be called. `fork`, `_exit`, `setsid` and
            // `fcntl` are async-signal-safe.
            unsafe {
                sender.pre_exec(|| {
                    // `reparent_to_init` and `detach_io` do the same, but they call `exit` and
                    // lock the standard output. Both can wait forever in the forked copy of a
                    // process that has other threads, and the command waits for this closure.
                    if let ForkResult::Parent { .. } = fork()? {
                        libc::_exit(0);
                    }
                    setsid()?;

                    for fd in 3..INHERITED_FD_LIMIT {
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }

                    Ok(())
                });
            }

            // Reaps the process that `spawn` started, so that it doesn't stay a zombie of the
            // command. That process ends as soon as it has forked the sender, so the wait returns
            // at once.
            if let Ok(mut forked) = sender.spawn() {
                let _ = forked.wait();
            }
        }
    }
}

/// Runs the sender, which is the hidden [`REPORT_COMMAND`] that
/// [`CommandReport::send_detached`] starts: sends the report of one run of `command`, unless a
/// config file turns telemetry off.
///
/// Ends the whole process [`SENDER_TIME_LIMIT`] after the call, so only that command may call
/// it. Must be called in a tokio runtime.
pub(crate) fn run_sender(
    command: &str,
    config_file: Option<&Path>,
    machine_id: Uuid,
    watch: drain::Watch,
) {
    thread::spawn(|| {
        thread::sleep(SENDER_TIME_LIMIT);
        process::exit(0);
    });

    let mut reporter = AnalyticsReporter::for_event(
        ReportTarget::CliCommand,
        telemetry_allowed(config_file),
        watch,
        machine_id,
    );
    reporter
        .get_mut()
        .add("command", SanitizedString::new_plaintext(command));

    // The reporter sends the report when it is dropped.
}

/// Whether mirrord started this process: `mirrord up` runs each service with `mirrord exec` or
/// `mirrord container`, and both `mirrord ui` and a mirrord session start a `mirrord ui` process
/// that stays running as the daemon.
///
/// The user ran none of these, and the command that the user did run is reported.
fn started_by_mirrord() -> bool {
    [
        mirrord_up::RESOLVED_CONFIG_ENV,
        MIRRORD_SERVER_PORT_ENV_NAME,
    ]
    .into_iter()
    .any(|name| env::var_os(name).is_some())
}

/// Whether the config of a run allows telemetry. `config_file` is the file that the run names
/// with `-f`, which is a mirrord config or a `mirrord-up.yaml`.
///
/// This doesn't know which files the command reads, so each file that the command could read can
/// turn the report off: the file that `-f` names, the file that `MIRRORD_CONFIG_FILE` names, and
/// the `mirrord-up.yaml` of the working directory, unless `-f` names another `mirrord-up.yaml`.
/// A file that the run names and that can't be read as a config allows no telemetry, because its
/// setting is unknown. The same holds for a `mirrord-up.yaml` of the working directory that exists
/// and can't be read as one.
fn telemetry_allowed(config_file: Option<&Path>) -> bool {
    let named_up_file = config_file.and_then(read_up_file);
    let named_mirrord_config = config_file.filter(|_| named_up_file.is_none());

    let default_up_file = Path::new(DEFAULT_UP_FILE);
    let up_file_allows_telemetry = match named_up_file {
        Some(up_file) => up_file.telemetry_enabled(),
        None if default_up_file.exists() => {
            read_up_file(default_up_file).is_some_and(|up_file| up_file.telemetry_enabled())
        }
        None => true,
    };

    let mut context =
        ConfigContext::default().override_env_opt(LayerConfig::FILE_PATH_ENV, named_mirrord_config);

    up_file_allows_telemetry
        && LayerConfig::resolve(&mut context).is_ok_and(|config| config.telemetry)
}

/// Reads the `mirrord-up.yaml` at `path`. Returns `None` when there is no such file, or the file
/// can't be read as a `mirrord-up.yaml`.
fn read_up_file(path: &Path) -> Option<UpConfig> {
    // The key fills the templates of the file. A fixed key gives the wrong answer only for a file
    // that sets `common.telemetry` from the key.
    let key = EnvKey::Provided("key".to_owned());

    load_preview_up_config(path, &key).ok()
}
