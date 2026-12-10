//! Reports each run of a CLI command, so that a new command is counted without telemetry code of
//! its own.
//!
//! A command doesn't send its own report, because it would then wait for the request before it
//! exits. It appends the report as one line to the [`QUEUE_FILE`] of mirrord's data directory,
//! with one write and without waiting for any other process. A separate thread does that, so that
//! the command goes on in the meantime.
//!
//! The command that appends to a queue file that has no sender yet locks the file and starts a
//! second `mirrord` process, the sender, which gets the locked file as its standard input. The
//! lock belongs to the open file, so it lasts until the sender gives it up or ends, and tells the
//! commands that append in the meantime that their file has a sender. The sender waits for those
//! commands, removes the name of the file, and sends the reports of the file. A command that
//! reports after that begins a new queue file, with a sender of its own. So commands that run
//! close together share one sender.
//!
//! A report is sent at most once, as long as the file system keeps two senders from locking one
//! file. It can be lost: when its sender is killed or reaches its time limit, when the request
//! fails, and when the queue file can't be locked or written.

use std::{
    env,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{self, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::{ArgMatches, Command, parser::ValueSource};
use mirrord_analytics::{AnalyticsReporter, ReportTarget, Reporter, SanitizedString};
use mirrord_command::resolve_command;
use mirrord_config::{LayerConfig, config::ConfigContext, util::MIRRORD_BRANCH_NAME_ENV};
use mirrord_up::UpConfig;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{data, ui::MIRRORD_SERVER_PORT_ENV_NAME};

#[cfg(unix)]
pub(crate) mod sender;

/// The first argument of the `mirrord` process that runs as a sender.
///
/// It is no command of the CLI: `main` looks for it before anything else, as `sender::run`
/// describes.
pub(crate) const REPORT_COMMAND: &str = "report-command";

/// The setting that turns telemetry off, in a mirrord config and in a `mirrord-up.yaml`.
const TELEMETRY_SETTING: &str = "telemetry";

/// The starts of the tags that make a config file a template.
const TEMPLATE_TAGS: [&str; 2] = ["{{", "{%"];

/// The user-wide mirrord config, in mirrord's data directory.
const USER_CONFIG_FILE: &str = "mirrord.json";

/// The `mirrord-up.yaml` that the [`UP_FILE_COMMANDS`] read when the command line names none.
const DEFAULT_UP_FILE: &str = "mirrord-up.yaml";

/// The commands whose subcommands read a `mirrord-up.yaml`, which can turn the telemetry of the
/// run off. A new command that reads one must be added.
const UP_FILE_COMMANDS: [&str; 2] = ["up", "preview"];

/// Commands that are made for a program to run, far more often than a person does: shells run
/// `mirrord completions` when they start, and the JSON output of `mirrord up list` is made for IDE
/// extensions, which would run it each time that they refresh their list of services.
///
/// The name of the command doesn't say who ran it, so the runs of a person are skipped too.
const UNREPORTED_COMMANDS: [&str; 2] = ["completions", "up list"];

/// The file in mirrord's data directory that holds the reports that wait for a sender, one
/// [`QueueLine`] per line.
const QUEUE_FILE: &str = "command-reports.jsonl";

/// A command appends no report to a queue file that is larger than this, in bytes, so that the
/// file stays small when no sender can start.
const QUEUE_SIZE_LIMIT: u64 = 1024 * 1024;

/// The longest time that a command waits for the thread that queues its report.
///
/// The thread takes a few milliseconds at most. The limit is for a thread that doesn't end, for
/// example because the file system of the queue file doesn't answer. Its report is then lost.
const QUEUE_TIME_LIMIT: Duration = Duration::from_secs(1);

/// The thread that queues the report of this command, as [`CommandReport::queue`] describes.
struct QueueThread {
    /// Gets a message when the report is in the queue file and that file has a sender, and
    /// disconnects when the thread ends. A thread that started the sender ends when the
    /// `mirrord report-command` process that it started has ended, which that process does as
    /// soon as it has forked the sender.
    ///
    /// the thread --> the command
    queued_rx: mpsc::Receiver<()>,
}

/// The thread that queues the report of this command, until the command waited for it.
static QUEUE_THREAD: Mutex<Option<QueueThread>> = Mutex::new(None);

/// The report of one run of a CLI command.
#[derive(Debug)]
pub(crate) struct CommandReport {
    /// The names of the command and its subcommands, such as `operator status`.
    ///
    /// The names come from the command definitions, so they hold nothing that the user typed.
    command: String,

    configs: RunConfigs,
}

/// The config files of a run. Each of them can turn the telemetry of the run off.
#[derive(Debug)]
struct RunConfigs {
    /// The file that the user named with `-f`.
    config_file: Option<PathBuf>,

    /// Whether the command is one of the [`UP_FILE_COMMANDS`].
    reads_up_file: bool,
}

/// One line of the queue file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum QueueLine {
    /// A command appends it: the report of its run, which waits for a sender.
    Report(QueuedReport),

    /// A sender appends it before it sends reports: the reports that start before the position
    /// `sent_until` of the file, in bytes, are taken. So no sender takes a report twice.
    Checkpoint { sent_until: usize },
}

#[derive(Debug, Serialize, Deserialize)]
struct QueuedReport {
    /// When the command queued the report, in seconds since the Unix epoch.
    queued_at: u64,

    /// The report, as [`AnalyticsReporter::into_serialized`] returned it in the command. So it
    /// describes the process of the command, not the sender: its machine ID, and whether it ran
    /// in CI or under an AI agent.
    report: String,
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
    ///   file can also turn telemetry off, which [`CommandReport::queue`] checks.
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

        let reads_up_file = names
            .first()
            .is_some_and(|name| UP_FILE_COMMANDS.contains(name));

        Some(Self {
            command,
            configs: RunConfigs {
                config_file,
                reads_up_file,
            },
        })
    }

    /// Queues the report on a separate thread, so that the command goes on in the meantime: the
    /// thread reads the config files of the run, writes to the queue file and starts a process,
    /// none of which the command should wait for. [`wait_for_queued_report`] waits for the thread.
    ///
    /// The thread appends the report to the queue file, and starts a sender for that file when it
    /// has none. It does neither when a config file of the run turns telemetry off.
    ///
    /// The report is lost when it can't be queued, because a command must not fail for it.
    pub(crate) fn queue(self, machine_id: Uuid, watch: drain::Watch) {
        let (queued_tx, queued_rx) = mpsc::channel();
        // Not `thread::spawn`, which panics when the thread can't start.
        let thread = thread::Builder::new()
            .spawn(move || self.queue_and_start_sender(machine_id, watch, &queued_tx));

        if thread.is_ok()
            && let Ok(mut queue_thread) = QUEUE_THREAD.lock()
        {
            queue_thread.replace(QueueThread { queued_rx });
        }
    }

    /// What the thread of [`CommandReport::queue`] runs.
    fn queue_and_start_sender(
        self,
        machine_id: Uuid,
        watch: drain::Watch,
        queued_tx: &mpsc::Sender<()>,
    ) {
        // Before anything that can take long, because the command waits at its end until `watch`
        // is dropped, which `into_serialized` does.
        let mut reporter =
            AnalyticsReporter::for_event(ReportTarget::CliCommand, true, watch, machine_id);
        reporter
            .get_mut()
            .add("command", SanitizedString::new_plaintext(&self.command));
        let Some(report) = reporter.into_serialized() else {
            return;
        };

        if !self.configs.allow_telemetry() || has_file_size_limit() {
            return;
        }

        let queued = QueueLine::Report(QueuedReport {
            queued_at: seconds_since_epoch(),
            report,
        });
        let Ok(line) = serde_json::to_string(&queued) else {
            return;
        };
        // Starts with a line end, so that a line before it that was cut short, as by a full disk,
        // doesn't make this line unreadable.
        let line = format!("\n{line}\n");

        // The sender reads the file through this descriptor, hence `read`.
        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        // So that a queue file that is a symbolic link doesn't get lines appended to its target.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NOFOLLOW);
        let Ok(mut queue) = open_owner_only(&mut options, &data::default_path(QUEUE_FILE)) else {
            return;
        };

        // A file that can't be locked, as on a file system without locks, would get a sender from
        // each command, and two senders could take the same report. So it gets no report.
        let lock = queue.try_lock();
        if matches!(lock, Err(TryLockError::Error(_))) {
            return;
        }

        if queue
            .metadata()
            .is_ok_and(|file| file.len() < QUEUE_SIZE_LIMIT)
        {
            // One write, so that the lines of commands that append at the same time don't mix.
            let _ = queue.write_all(line.as_bytes());
        }

        // Asks for the lock again when the file had a sender. That sender reads the file once
        // more after it gives up the lock. So either it still holds the lock, and then finds this
        // report, or this command gets the lock, and starts the next sender of the file. A file
        // that is too large to append to gets a sender too, which removes it.
        if lock.is_ok() || queue.try_lock().is_ok() {
            // A container's process 1 adopts the orphans in it, so a sender of process 1 would
            // be a child of the program that `mirrord exec` turns into. The report waits for
            // the sender of a later command instead.
            if process::id() != 1 {
                start_sender(queue, queued_tx);
            }
        }
    }
}

impl RunConfigs {
    /// Whether the config files of the run allow telemetry.
    ///
    /// The files are the mirrord config or `mirrord-up.yaml` that `-f` names, the mirrord config
    /// that `MIRRORD_CONFIG_FILE` names, the user-wide `~/.mirrord/mirrord.json`, and for one of
    /// the [`UP_FILE_COMMANDS`] the `mirrord-up.yaml` of the working directory. Any one of them
    /// can turn telemetry off, also when the command ends up not using it.
    ///
    /// The command reads its config files again when it uses them, which mirrord can't hook into
    /// for every command. So a file that can be read only once allows no telemetry, because only
    /// the command itself can read it, as [`RunConfigs::can_be_read_twice`] describes.
    fn allow_telemetry(&self) -> bool {
        if !self.can_be_read_twice() {
            return false;
        }

        let config_in_environment = env::var_os(LayerConfig::FILE_PATH_ENV).map(PathBuf::from);
        let default_up_file = self.reads_up_file.then(|| PathBuf::from(DEFAULT_UP_FILE));

        [&self.config_file, &config_in_environment]
            .into_iter()
            .flatten()
            .all(|path| file_allows_telemetry(path))
            && default_up_file
                .into_iter()
                .chain([data::default_path(USER_CONFIG_FILE)])
                .all(|path| match fs::metadata(&path) {
                    Ok(file) => file.is_file() && file_allows_telemetry(&path),
                    // Not a symbolic link whose target is missing, such as one to a volume
                    // that isn't mounted, because its setting is unknown.
                    Err(error) => {
                        error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err()
                    }
                })
    }

    /// Whether each config file that the run names can be read more than once.
    ///
    /// A file that isn't a regular file can't, such as a pipe or the standard input. Neither can
    /// a file below `/dev` or `/proc`, such as `/dev/fd/3`, which names a file that the command
    /// has open, so that reading it would move the position at which the command reads.
    fn can_be_read_twice(&self) -> bool {
        let config_in_environment = env::var_os(LayerConfig::FILE_PATH_ENV).map(PathBuf::from);

        // `-` names the standard input, even when the working directory has a file of that name.
        [&self.config_file, &config_in_environment]
            .into_iter()
            .flatten()
            .all(|path| {
                path.as_os_str() != "-"
                    && path.is_file()
                    // The path without its symbolic links, so that a link to such a file counts.
                    && fs::canonicalize(path).is_ok_and(|path| {
                        !path.starts_with("/dev") && !path.starts_with("/proc")
                    })
            })
    }
}

/// Whether the file at `path`, a mirrord config or a `mirrord-up.yaml`, allows telemetry.
///
/// Only a file that mentions `telemetry` can turn it off. Such a file allows no telemetry when it
/// is a template, because the command fills its templates with values that this doesn't have,
/// such as the session key, or can only get from a `git` process. Neither does a file that can't
/// be read, or that mentions `telemetry` and is neither kind of config, because its setting is
/// unknown.
fn file_allows_telemetry(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    if !content.contains(TELEMETRY_SETTING) {
        return true;
    }
    if TEMPLATE_TAGS.iter().any(|tag| content.contains(tag)) {
        return false;
    }

    // The branch keeps the resolution from running `git` for the templates, which the file has
    // none of.
    let mut context = ConfigContext::default()
        .override_env(LayerConfig::FILE_PATH_ENV, path)
        .override_env(MIRRORD_BRANCH_NAME_ENV, "unused");

    match LayerConfig::resolve(&mut context) {
        Ok(config) => config.telemetry,
        Err(_) => serde_saphyr::from_str::<UpConfig>(&content)
            .is_ok_and(|up_file| up_file.telemetry_enabled()),
    }
}

/// Waits until the report of this command is in the queue file and that file has a sender, for
/// [`QUEUE_TIME_LIMIT`] at most. Returns at once when the command queues no report, or queued it
/// long enough ago.
///
/// A command calls this before it ends. Otherwise a command that ends at once would end before
/// its report is queued, and the report would be lost.
pub(crate) fn wait_for_queued_report() {
    if let Some(queue_thread) = take_queue_thread() {
        // Also returns when the thread gave the report up, and at the limit.
        let _ = queue_thread.queued_rx.recv_timeout(QUEUE_TIME_LIMIT);
    }
}

/// Waits until the sender that this command started runs on its own, for [`QUEUE_TIME_LIMIT`] at
/// most. That takes longer than [`wait_for_queued_report`]. Returns at once when the command
/// queues no report, or queued it long enough ago.
///
/// `mirrord exec` calls this before it turns into the program of the user. Otherwise that program
/// would get the process that forks the sender as a child that it never started.
#[cfg(not(target_os = "windows"))]
pub(crate) fn wait_for_sender_detach() {
    let Some(queue_thread) = take_queue_thread() else {
        return;
    };

    let deadline = std::time::Instant::now() + QUEUE_TIME_LIMIT;
    // Until the thread ends, which disconnects the channel.
    while queue_thread
        .queued_rx
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .is_ok()
    {}
}

fn take_queue_thread() -> Option<QueueThread> {
    QUEUE_THREAD
        .lock()
        .ok()
        .and_then(|mut queue_thread| queue_thread.take())
}

/// Starts the sender of `queue`, which is a `mirrord report-command` process, and hands it
/// `queue`, which this command locked, as its standard input. So the file stays locked while the
/// sender needs it, however the sender ends, and is unlocked when the sender can't start.
///
/// Sends a message on `queued_tx` when the process exists, and returns when the process has ended, so
/// that it doesn't stay a zombie of the command. The process ends as soon as it has forked the
/// sender, as `sender::run` describes.
///
/// The standard output and error of the sender are `/dev/null`, so that it doesn't keep the
/// output of the command open.
fn start_sender(queue: File, queued_tx: &mpsc::Sender<()>) {
    let Ok(mirrord) = env::current_exe() else {
        return;
    };

    // Without a hook that runs between `fork` and `exec`, so that the standard library can start
    // the process with `posix_spawn`, which doesn't copy the memory tables of the command.
    let started = resolve_command(mirrord)
        .arg(REPORT_COMMAND)
        .stdin(queue)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let _ = queued_tx.send(());

    if let Ok(mut started) = started {
        let _ = started.wait();
    }
}

/// Whether mirrord started this process: `mirrord up` runs each service with `mirrord exec` or
/// `mirrord container`, both `mirrord ui` and a mirrord session start a `mirrord ui` process
/// that stays running as the daemon, and `mirrord tui` runs commands such as `mirrord up`.
///
/// The user ran none of these, and the command that the user did run is reported.
fn started_by_mirrord() -> bool {
    [
        mirrord_up::RESOLVED_CONFIG_ENV,
        MIRRORD_SERVER_PORT_ENV_NAME,
        mirrord_tui::STARTED_BY_TUI_ENV,
    ]
    .into_iter()
    .any(|name| env::var_os(name).is_some())
}

/// Whether the process has a limit on the size of the files that it writes, as `ulimit -f` sets.
///
/// An append that crosses the limit sends the process a signal that ends it, so such a process
/// queues no report.
fn has_file_size_limit() -> bool {
    #[cfg(unix)]
    {
        use nix::sys::resource::{RLIM_INFINITY, Resource, getrlimit};

        getrlimit(Resource::RLIMIT_FSIZE).map_or(true, |(limit, _)| limit != RLIM_INFINITY)
    }

    #[cfg(not(unix))]
    {
        false
    }
}

/// Opens the file at `path` with `options`. A file that this creates can be read and written by
/// its owner only.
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
