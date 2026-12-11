//! Counts CLI command runs. Each run is queued in a file that a detached process sends.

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
#[cfg(unix)]
use nix::sys::resource::{RLIM_INFINITY, Resource, getrlimit};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{config::DEFAULT_PREVIEW_CONFIG_FILE, data, ui::MIRRORD_SERVER_PORT_ENV_NAME};

#[cfg(unix)]
pub(crate) mod sender;

pub(crate) const REPORT_COMMAND: &str = "report-command";

const TELEMETRY_SETTING: &str = "telemetry";

const TEMPLATE_TAGS: [&str; 2] = ["{{", "{%"];

const USER_CONFIG_FILE: &str = "mirrord.json";

const DEFAULT_UP_FILE: &str = "mirrord-up.yaml";

const UP_FILE_COMMANDS: [&str; 2] = ["up", "preview"];

/// Shells and IDE extensions run these on their own.
const UNREPORTED_COMMANDS: [&str; 2] = ["completions", "up list"];

const QUEUE_FILE: &str = "command-reports.jsonl";

const QUEUE_SIZE_LIMIT: u64 = 1024 * 1024;

const QUEUE_TIME_LIMIT: Duration = Duration::from_secs(1);

struct QueueThread {
    /// queue thread --> command. A message means the sender was started, and a disconnect that
    /// the thread ended.
    queued_rx: mpsc::Receiver<()>,
}

static QUEUE_THREAD: Mutex<Option<QueueThread>> = Mutex::new(None);

#[derive(Debug)]
pub(crate) struct CommandReport {
    command: String,

    configs: RunConfigs,
}

#[derive(Debug)]
struct RunConfigs {
    config_file: Option<PathBuf>,

    reads_up_file: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum QueueLine {
    Report(QueuedReport),

    Checkpoint { sent_until: usize },
}

#[derive(Debug, Serialize, Deserialize)]
struct QueuedReport {
    queued_at: u64,

    report: String,
}

impl CommandReport {
    pub(crate) fn from_matches(cli_definition: &Command, matches: &ArgMatches) -> Option<Self> {
        let telemetry_off_in_environment = env::var_os("MIRRORD_TELEMETRY")
            .is_some_and(|value| value.to_str().map(str::parse) != Some(Ok(true)));
        // On Windows, the sender would inherit the output of the command and keep it open.
        if cfg!(not(unix)) || telemetry_off_in_environment || started_by_mirrord() {
            return None;
        }

        let mut names = Vec::new();
        let mut config_file = None;

        let (mut definition, mut matches) = (cli_definition, matches);
        while let Some((name, subcommand_matches)) = matches.subcommand()
            && let Some(subcommand) = definition.find_subcommand(name)
        {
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
        // `mirrord preview` takes a bare `-f` to mean its up file when this file is missing.
        let config_file = config_file.filter(|path| {
            !reads_up_file || path != Path::new(DEFAULT_PREVIEW_CONFIG_FILE) || path.exists()
        });

        Some(Self {
            command,
            configs: RunConfigs {
                config_file,
                reads_up_file,
            },
        })
    }

    pub(crate) fn queue(self, machine_id: Uuid, watch: drain::Watch) {
        let (queued_tx, queued_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .spawn(move || self.queue_and_start_sender(machine_id, watch, &queued_tx));

        if thread.is_ok()
            && let Ok(mut queue_thread) = QUEUE_THREAD.lock()
        {
            queue_thread.replace(QueueThread { queued_rx });
        }
    }

    fn queue_and_start_sender(
        self,
        machine_id: Uuid,
        watch: drain::Watch,
        queued_tx: &mpsc::Sender<()>,
    ) {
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
        // The leading newline isolates a line that a full disk cut short.
        let line = format!("\n{line}\n");

        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, nix::libc::O_NOFOLLOW);
        let Ok(mut queue) = open_owner_only(&mut options, &data::default_path(QUEUE_FILE)) else {
            return;
        };

        // Without file locks, two senders could send the same report.
        let lock = queue.try_lock();
        if matches!(lock, Err(TryLockError::Error(_))) {
            return;
        }

        if queue
            .metadata()
            .is_ok_and(|file| file.len() < QUEUE_SIZE_LIMIT)
        {
            let _ = queue.write_all(line.as_bytes());
        }

        // The sender may have released the lock before it saw this report.
        if lock.is_ok() || queue.try_lock().is_ok() {
            // A sender started by PID 1 would become a child of the `mirrord exec` target.
            if process::id() != 1 {
                start_sender(queue, queued_tx);
            }
        }
    }
}

impl RunConfigs {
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
                    // A dangling symlink hides the user's setting.
                    Err(error) => {
                        error.kind() == io::ErrorKind::NotFound && path.symlink_metadata().is_err()
                    }
                })
    }

    fn can_be_read_twice(&self) -> bool {
        let config_in_environment = env::var_os(LayerConfig::FILE_PATH_ENV).map(PathBuf::from);

        [&self.config_file, &config_in_environment]
            .into_iter()
            .flatten()
            .all(|path| {
                // Reading a pipe or an open descriptor would take input from the command.
                path.as_os_str() != "-"
                    && path.is_file()
                    && fs::canonicalize(path)
                        .is_ok_and(|path| !path.starts_with("/dev") && !path.starts_with("/proc"))
            })
    }
}

fn file_allows_telemetry(path: &Path) -> bool {
    let Ok(content) = fs::read_to_string(path) else {
        return false;
    };
    // A backslash can escape a key, as in `telem\u0065try`.
    if !content.contains(TELEMETRY_SETTING) && !content.contains('\\') {
        return true;
    }
    // Templates aren't rendered here, so their setting is unknown.
    if TEMPLATE_TAGS.iter().any(|tag| content.contains(tag)) {
        return false;
    }

    let mut context = ConfigContext::default()
        .override_env(LayerConfig::FILE_PATH_ENV, path)
        // Stops config resolution from running `git`.
        .override_env(MIRRORD_BRANCH_NAME_ENV, "unused");

    match LayerConfig::resolve(&mut context) {
        Ok(config) => config.telemetry,
        Err(_) => serde_saphyr::from_str::<UpConfig>(&content)
            .is_ok_and(|up_file| up_file.telemetry_enabled()),
    }
}

pub(crate) fn wait_for_queued_report() {
    if let Some(queue_thread) = take_queue_thread() {
        let _ = queue_thread.queued_rx.recv_timeout(QUEUE_TIME_LIMIT);
    }
}

/// Keeps `execve` from handing a child process to the user's program.
#[cfg(not(target_os = "windows"))]
pub(crate) fn wait_for_sender_detach() {
    let Some(queue_thread) = take_queue_thread() else {
        return;
    };

    let deadline = std::time::Instant::now() + QUEUE_TIME_LIMIT;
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

fn start_sender(queue: File, queued_tx: &mpsc::Sender<()>) {
    let Ok(mirrord) = env::current_exe() else {
        return;
    };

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

fn started_by_mirrord() -> bool {
    [
        mirrord_up::RESOLVED_CONFIG_ENV,
        MIRRORD_SERVER_PORT_ENV_NAME,
        mirrord_tui::STARTED_BY_TUI_ENV,
    ]
    .into_iter()
    .any(|name| env::var_os(name).is_some())
}

/// Writing past `ulimit -f` would kill the process.
fn has_file_size_limit() -> bool {
    #[cfg(unix)]
    {
        getrlimit(Resource::RLIMIT_FSIZE).map_or(true, |(limit, _)| limit != RLIM_INFINITY)
    }

    #[cfg(not(unix))]
    {
        false
    }
}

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
