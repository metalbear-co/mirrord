//! Reports each run of a CLI command, so that a new command is counted without telemetry code of
//! its own.
//!
//! A command doesn't send its own report, because it would then wait for the request before it
//! exits. It appends the report as one line to the [`QUEUE_FILE`] of mirrord's data directory,
//! with one write and without waiting for any other process.
//!
//! The command that appends to a queue file that has no sender yet locks the file and starts a
//! second `mirrord` process, the sender, which gets the locked file as its standard input. The
//! lock belongs to the open file, so it lasts until the sender ends, and tells the commands that
//! append in the meantime that their file has a sender. The sender waits [`BATCH_INTERVAL`] for
//! those commands, removes the name of the file, and sends the reports of the file. A command
//! that reports after that begins a new queue file, with a sender of its own. So commands that
//! run close together share one sender.

use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
    process::{self, Stdio},
    sync::Mutex,
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{ArgMatches, Command, parser::ValueSource};
use futures::{StreamExt, stream};
use mirrord_analytics::{AnalyticsReporter, ReportClient, ReportTarget, Reporter, SanitizedString};
use mirrord_command::resolve_command;
use mirrord_config::{
    LayerConfig,
    config::{ConfigContext, EnvKey},
    util::MIRRORD_BRANCH_NAME_ENV,
};
use mirrord_up::{UpConfig, load_preview_up_config};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{data, ui::MIRRORD_SERVER_PORT_ENV_NAME};

/// The name of the hidden command that the sender runs.
pub(crate) const REPORT_COMMAND: &str = "report-command";

/// The `mirrord-up.yaml` that `mirrord up` and `mirrord preview up` read when the command line
/// names none.
const DEFAULT_UP_FILE: &str = "mirrord-up.yaml";

/// Commands that are made for a program to run, far more often than a person does: shells run
/// `mirrord completions` when they start, and the JSON output of `mirrord up list` is made for IDE
/// extensions, which would run it each time that they refresh their list of services.
///
/// The name of the command doesn't say who ran it, so the runs of a person are skipped too.
const UNREPORTED_COMMANDS: [&str; 2] = ["completions", "up list"];

/// The file in mirrord's data directory that holds the reports that wait for a sender, one
/// [`QueuedReport`] per line.
const QUEUE_FILE: &str = "command-reports.jsonl";

/// A command appends no report to a queue file that is larger than this, in bytes, so that the
/// file stays small when no sender can start.
const QUEUE_SIZE_LIMIT: u64 = 1024 * 1024;

/// How long a sender leaves its queue file in place for more commands to append to it.
const BATCH_INTERVAL: Duration = Duration::from_secs(1);

/// How long a sender waits between removing the name of its queue file and reading the file.
///
/// A command that opened the file just before can still be writing its report. The write follows
/// the opening at once, so it is done long before the sender reads.
const QUEUE_SETTLE_TIME: Duration = Duration::from_millis(50);

/// The longest time that a sender runs. The reports that it didn't send by then are lost.
///
/// Nothing waits for a sender, so without the limit nothing would end one whose connection
/// stalls, or one that waits for a name lookup or for a file on a network drive that doesn't
/// answer.
const SENDER_TIME_LIMIT: Duration = Duration::from_secs(6);

/// A sender drops a report that is older than this.
///
/// An event gets the time at which the server receives it, so a report that waited for long
/// would count for the wrong time. A report waits when its queue file got no sender, for example
/// because the command was killed before it started one. The next command that reports then
/// starts a sender for that file.
const REPORT_MAX_AGE: Duration = Duration::from_secs(60);

/// How many reports a sender sends at the same time.
const REPORTS_SENT_AT_ONCE: usize = 16;

/// The thread that starts a sender, when this command starts one.
static SENDER_START: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// The report of one run of a CLI command.
#[derive(Debug)]
pub(crate) struct CommandReport {
    /// The names of the command and its subcommands, such as `operator status`.
    ///
    /// The names come from the command definitions, so they hold nothing that the user typed.
    command: String,

    configs: RunConfigs,
}

/// The config files that a run could read. Each of them can turn the telemetry of the run off.
#[derive(Debug, Serialize, Deserialize)]
struct RunConfigs {
    /// The working directory of the run, which its relative paths start from.
    working_directory: PathBuf,

    /// The file that the user named with `-f`.
    config_file: Option<PathBuf>,

    /// The file that `MIRRORD_CONFIG_FILE` named.
    config_in_environment: Option<PathBuf>,
}

/// One line of the queue file: the report of one run, which waits for the sender.
#[derive(Debug, Serialize, Deserialize)]
struct QueuedReport {
    /// When the command queued the report, in seconds since the Unix epoch.
    queued_at: u64,

    /// The report, as [`AnalyticsReporter::into_serialized`] returned it in the command. So it
    /// describes the process of the command, not the sender: its machine ID, and whether it ran
    /// in CI or under an AI agent.
    report: String,

    #[serde(flatten)]
    configs: RunConfigs,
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
    /// - A run with `--no-telemetry`, or with a `MIRRORD_TELEMETRY` that isn't `true`. A config
    ///   file can also turn telemetry off. The sender checks that, in
    ///   [`RunConfigs::allow_telemetry`], so that the command doesn't spend time reading the file.
    /// - A run with a config that only the command can read, so the sender can't know its
    ///   telemetry setting: one that isn't a regular file, such as a pipe or standard input, and
    ///   one below `/dev` or `/proc`, such as `/dev/fd/3`, which names a file that the command
    ///   has open. The configs of a run are the file that `-f` names, the file that
    ///   `MIRRORD_CONFIG_FILE` names and the `mirrord-up.yaml` of the working directory.
    /// - A run on Windows. A process there inherits every inheritable handle of the process that
    ///   starts it, so the sender would keep the output of the command open, and a program that
    ///   reads that output to its end would wait for the sender.
    pub(crate) fn from_matches(cli_definition: &Command, matches: &ArgMatches) -> Option<Self> {
        // A value that is no boolean leaves the setting unknown, so it turns the report off too.
        let telemetry_off_in_environment = env::var_os("MIRRORD_TELEMETRY")
            .is_some_and(|value| value.to_str().map(str::parse) != Some(Ok(true)));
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
        let sender_can_read_named_configs = [&config_file, &config_in_environment]
            .into_iter()
            .flatten()
            .all(|path| {
                path.as_os_str() != "-"
                    && path.is_file()
                    && !path.starts_with("/dev")
                    && !path.starts_with("/proc")
            });
        // A `mirrord-up.yaml` that is missing is no config of the run.
        let up_file_is_regular_or_missing =
            fs::metadata(DEFAULT_UP_FILE).map_or(true, |file| file.is_file());
        if !sender_can_read_named_configs || !up_file_is_regular_or_missing {
            return None;
        }

        Some(Self {
            command,
            configs: RunConfigs {
                working_directory: env::current_dir().ok()?,
                config_file,
                config_in_environment,
            },
        })
    }

    /// Appends the report to the queue file, and starts a sender for that file when it has none.
    ///
    /// A separate thread starts the sender, so that the command goes on in the meantime.
    /// [`wait_for_sender_start`] waits for that thread.
    ///
    /// The report is lost when it can't be queued, because a command must not fail for it.
    pub(crate) fn queue(self, machine_id: Uuid, watch: drain::Watch) {
        let mut reporter =
            AnalyticsReporter::for_event(ReportTarget::CliCommand, true, watch, machine_id);
        reporter
            .get_mut()
            .add("command", SanitizedString::new_plaintext(&self.command));

        let Some(report) = reporter.into_serialized() else {
            return;
        };
        let queued = QueuedReport {
            queued_at: seconds_since_epoch(),
            report,
            configs: self.configs,
        };
        let Ok(mut line) = serde_json::to_string(&queued) else {
            return;
        };
        line.push('\n');

        // The sender reads the file through this descriptor, hence `read`.
        let Ok(mut queue) = open_owner_only(
            OpenOptions::new().read(true).append(true).create(true),
            &data::default_path(QUEUE_FILE),
        ) else {
            return;
        };
        if queue
            .metadata()
            .is_ok_and(|file| file.len() < QUEUE_SIZE_LIMIT)
        {
            // One write, so that the lines of commands that append at the same time don't mix.
            let _ = queue.write_all(line.as_bytes());
        }

        // Unless the file has a sender, which then holds the lock. So also for a file that is
        // too large to append to, which a sender empties, and for a file that can't be locked, as
        // on a file system without locks, where each command starts a sender of its own.
        if !matches!(queue.try_lock(), Err(TryLockError::WouldBlock)) {
            // Not `thread::spawn`, which panics when the thread can't start.
            let start = thread::Builder::new().spawn(move || start_sender(queue));

            if let Ok(start) = start
                && let Ok(mut sender_start) = SENDER_START.lock()
            {
                sender_start.replace(start);
            }
        }
    }
}

impl RunConfigs {
    /// Whether the config files of the run allow telemetry.
    ///
    /// The sender doesn't know which files the command read, so each file that the command could
    /// read can turn the report off: the file that `-f` names, which is a mirrord config or a
    /// `mirrord-up.yaml`, the file that `MIRRORD_CONFIG_FILE` names, and the `mirrord-up.yaml` of
    /// the working directory, unless `-f` names another `mirrord-up.yaml`. A file that the run
    /// names and that can't be read as a config allows no telemetry, because its setting is
    /// unknown. The same holds for a `mirrord-up.yaml` of the working directory that exists and
    /// can't be read as one.
    ///
    /// The sender reads the files up to about a second after the command queued its report, and
    /// without the environment of that command. So a file that was removed in the meantime allows
    /// no telemetry, `MIRRORD_TELEMETRY=true` doesn't turn the report on for a file that turns
    /// telemetry off, and a file that sets its telemetry from an environment variable, the key or
    /// the branch can get the wrong answer.
    fn allow_telemetry(&self) -> bool {
        let in_working_directory = |path: &PathBuf| self.working_directory.join(path);
        let config_file = self.config_file.as_ref().map(in_working_directory);
        let config_in_environment = self
            .config_in_environment
            .as_ref()
            .map(in_working_directory);

        let named_up_file = config_file.as_deref().and_then(read_up_file);
        let mirrord_config = config_file
            .filter(|_| named_up_file.is_none())
            .or(config_in_environment);

        let default_up_file = self.working_directory.join(DEFAULT_UP_FILE);
        let up_file_allows_telemetry = match named_up_file {
            Some(up_file) => up_file.telemetry_enabled(),
            None if default_up_file.exists() => {
                read_up_file(&default_up_file).is_some_and(|up_file| up_file.telemetry_enabled())
            }
            None => true,
        };

        up_file_allows_telemetry
            && mirrord_config.is_none_or(|path| {
                // Without the environment of this process, which belongs to the command that
                // started the sender and not to the run of this report.
                let mut context = ConfigContext::default()
                    .strict_env(true)
                    .invocation_directory(Some(self.working_directory.clone()))
                    .override_env(LayerConfig::FILE_PATH_ENV, &path);

                // A file that became a pipe would keep the sender waiting.
                path.is_file()
                    && LayerConfig::resolve(&mut context).is_ok_and(|config| config.telemetry)
            })
    }
}

/// Waits until the sender that this command starts runs on its own. Returns at once when the
/// command starts none, or started it long enough ago.
///
/// A command calls this before it ends. Otherwise a command that ends at once could end before
/// it has started the sender, and its report would wait in the queue file for the next command
/// that reports.
///
/// `mirrord exec` calls this before it turns into the program of the user. Otherwise that program
/// could get the process that forks the sender as a child that it never started.
pub(crate) fn wait_for_sender_start() {
    let start = SENDER_START
        .lock()
        .ok()
        .and_then(|mut sender_start| sender_start.take());

    if let Some(start) = start {
        let _ = start.join();
    }
}

/// Starts the sender of `queue`, which is a `mirrord report-command` process, and hands it
/// `queue`, which this command locked, as its standard input. So the file stays locked until the
/// sender ends, however it ends, and is unlocked when the sender can't start.
///
/// The sender is cut off from the command, so that nothing that waits for the command waits for
/// the sender:
/// - It gets process 1 as its parent and its own session, as the cleanup guardian of a local Redis
///   does. So it outlives a command that exits first, and the program that `mirrord exec` turns
///   into doesn't become its parent. A container is the exception, because its process 1 is the
///   program that the container started with. When that program is `mirrord`, the sender ends with
///   the command, or becomes a child of the program that `mirrord exec` turns into. When that
///   program doesn't wait for its children, the sender stays as a zombie until the container ends.
/// - Its standard output and error are `/dev/null`. So it doesn't keep the output of the command
///   open.
/// - It inherits no other file that the command has open on a descriptor below 1024, which covers
///   the files that a shell hands over. So it can't hold a lock or a pipe that another program
///   waits for.
fn start_sender(queue: File) {
    let Ok(mirrord) = env::current_exe() else {
        return;
    };

    let mut sender = resolve_command(mirrord);
    sender
        .arg(REPORT_COMMAND)
        .stdin(queue)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Without a branch name, the sender would run `git` to fill the templates of each config
    // that it reads. A fixed name gives the wrong answer only for a file that sets its
    // telemetry from the branch. An empty name counts as none, as it does where mirrord reads
    // the name.
    if env::var_os(MIRRORD_BRANCH_NAME_ENV).is_none_or(|name| name.is_empty()) {
        sender.env(MIRRORD_BRANCH_NAME_ENV, "branch");
    }

    // Windows starts no sender, as `CommandReport::from_matches` describes.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        use nix::{
            libc,
            unistd::{ForkResult, fork, setsid},
        };

        /// The sender inherits none of the files that the command has open on a descriptor
        /// from 3 to below this one.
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
                // process that has other threads.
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

/// Runs the sender, which is the hidden [`REPORT_COMMAND`] that [`start_sender`] starts: sends
/// the reports of the queue file that is its standard input, and ends the process.
///
/// Must be called in a tokio runtime.
pub(crate) async fn run_sender() -> ! {
    thread::spawn(|| {
        thread::sleep(SENDER_TIME_LIMIT);
        process::exit(0);
    });

    if let Some(mut queue) = queue_on_standard_input()
        && let Ok(client) = ReportClient::new()
    {
        tokio::time::sleep(BATCH_INTERVAL).await;

        // A command that reports from here on begins a new queue file, gets its lock and starts
        // a sender of its own. When the file of this sender had lost its name before, this
        // removes the name of a newer queue file. The sender of that file still reads it, and
        // the next command begins another file.
        let _ = fs::remove_file(data::default_path(QUEUE_FILE));
        tokio::time::sleep(QUEUE_SETTLE_TIME).await;

        let mut lines = Vec::new();
        // The command that started this sender appended through the same open file, which left
        // the position at the end.
        if queue.rewind().is_ok() && queue.read_to_end(&mut lines).is_ok() {
            // The file can get a second sender: a command that opened it before it lost its name
            // can still lock it when this sender has ended, and on a file system without locks
            // each command starts one. That sender must not find the reports that this one sends.
            let _ = queue.set_len(0);

            let now = seconds_since_epoch();
            let reports = lines
                .split(|byte| *byte == b'\n')
                // A line that isn't a report is skipped, such as one that a full disk cut short.
                .filter_map(|line| serde_json::from_slice::<QueuedReport>(line).ok())
                .filter(|queued| {
                    now.saturating_sub(queued.queued_at) <= REPORT_MAX_AGE.as_secs()
                        && queued.configs.allow_telemetry()
                });

            stream::iter(reports)
                .for_each_concurrent(REPORTS_SENT_AT_ONCE, |queued| {
                    let sent = client.send_serialized(ReportTarget::CliCommand, queued.report);
                    async move {
                        let _ = sent.await;
                    }
                })
                .await;
        }
    }

    // Doesn't return to `main`, where the runtime would wait for a name lookup that doesn't
    // answer.
    process::exit(0)
}

/// The queue file that the command that started this sender locked and handed over as the
/// standard input. `None` when the standard input is no regular file, as when a person runs the
/// sender.
fn queue_on_standard_input() -> Option<File> {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;

        // A second descriptor of the same open file, so the lock stays with the standard input.
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(File::from)
            .filter(|queue| queue.metadata().is_ok_and(|file| file.is_file()))
    }

    #[cfg(not(unix))]
    None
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

/// Reads the `mirrord-up.yaml` at `path`. Returns `None` when there is no such regular file, or
/// the file can't be read as a `mirrord-up.yaml`.
fn read_up_file(path: &Path) -> Option<UpConfig> {
    // The key fills the templates of the file. A fixed key gives the wrong answer only for a file
    // that sets `common.telemetry` from the key.
    let key = EnvKey::Provided("key".to_owned());

    path.is_file()
        .then(|| load_preview_up_config(path, &key).ok())
        .flatten()
}

/// Opens the file at `path` with `options`. A file that this creates can be read and written by
/// its owner only, because the queue file holds the paths of the config files of each run.
fn open_owner_only(options: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);

    options.open(path)
}

fn seconds_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_secs())
}
