#[cfg(target_os = "macos")]
use std::env;
use std::{borrow::Cow, io, net::SocketAddr};

#[cfg(not(target_os = "windows"))]
use io::Write;
use mirrord_command::resolve_command;
use mirrord_config::{
    LayerConfig, config::ConfigContext, internal_proxy::MIRRORD_INTPROXY_CONTAINER_MODE_ENV,
};
#[cfg(target_os = "macos")]
use mirrord_sip::MIRRORD_SANTA_MODE_ENV;
#[cfg(not(target_os = "windows"))]
use nix::libc;
use tokio::net::TcpListener;
use tracing::Level;
#[cfg(target_os = "macos")]
use which::which;

use crate::{
    data::GlobalConfig,
    error::CliResult,
    kube::{ConfigSource, record_run_kube_environment},
    login::apply_login_and_global_defaults,
};

/// Address for mirrord-console is listening on.
pub(crate) const MIRRORD_CONSOLE_ADDR_ENV: &str = "MIRRORD_CONSOLE_ADDR";

/// When set, the CLI resolves config using only overrides and ignores the process environment.
pub(crate) const MIRRORD_CLI_STRICT_ENV: &str = "MIRRORD_CLI_STRICT_ENV";

/// Comma/whitespace separated allowlist of env vars to read even in strict env mode.
pub(crate) const MIRRORD_CLI_STRICT_ENV_ALLOWLIST: &str = "MIRRORD_CLI_STRICT_ENV_ALLOWLIST";

pub(crate) fn cli_strict_env_enabled() -> bool {
    std::env::var(MIRRORD_CLI_STRICT_ENV)
        .map(|value| matches!(value.to_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false)
}

/// Returns a list of env var names allowed to pass through in strict env mode.
pub(crate) fn cli_strict_env_allowlist() -> Vec<String> {
    std::env::var(MIRRORD_CLI_STRICT_ENV_ALLOWLIST)
        .ok()
        .map(|value| {
            value
                .split(|c: char| c == ',' || c.is_whitespace())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn apply_test_env_overrides(mut cfg_context: ConfigContext) -> ConfigContext {
    if cli_strict_env_enabled() {
        for key in cli_strict_env_allowlist() {
            if let Ok(value) = std::env::var(&key) {
                cfg_context = cfg_context.override_env(key, value);
            }
        }
        cfg_context = cfg_context.strict_env(true);
    }
    cfg_context
}

/// Produces the [`LayerConfig`] for a CLI command that may be running
/// as a child of `mirrord up`, along with the config file path it was
/// resolved from (if any).
fn resolve_project_or_up_config(
    cfg_context: &mut ConfigContext,
) -> CliResult<(Option<String>, LayerConfig, ConfigSource)> {
    match std::env::var(mirrord_up::RESOLVED_CONFIG_ENV) {
        Ok(encoded) => Ok((
            None,
            LayerConfig::decode(&encoded)?,
            ConfigSource::MirrordUp,
        )),
        Err(..) => resolve_project_config(cfg_context),
    }
}

/// Resolves a [`LayerConfig`], returning the config file path it was resolved from (if any) and
/// where the config came from.
fn resolve_project_config(
    cfg_context: &mut ConfigContext,
) -> CliResult<(Option<String>, LayerConfig, ConfigSource)> {
    let config_path = cfg_context.get_env(LayerConfig::FILE_PATH_ENV).ok();

    let config = LayerConfig::resolve(cfg_context)?;
    let source = config_path
        .clone()
        .map(ConfigSource::File)
        .unwrap_or(ConfigSource::None);

    Ok((config_path, config, source))
}

async fn apply_global_defaults_and_record(
    config: &mut LayerConfig,
    source: ConfigSource,
    cfg_context: &mut ConfigContext,
) -> CliResult<()> {
    let global = GlobalConfig::load().await;
    let login = apply_login_and_global_defaults(config, cfg_context, global).await?;
    record_run_kube_environment(source, config, login.as_ref());
    Ok(())
}

/// Resolves an exec config and fills unset fields from the global mirrord configuration.
pub(crate) async fn resolve_config(
    cfg_context: &mut ConfigContext,
) -> CliResult<(Option<String>, LayerConfig)> {
    let (path, mut config, source) = resolve_project_or_up_config(cfg_context)?;
    apply_global_defaults_and_record(&mut config, source, cfg_context).await?;
    Ok((path, config))
}

/// Resolves a [`LayerConfig`] and fills unset fields from global configuration.
pub(crate) async fn resolve_layer_config(
    cfg_context: &mut ConfigContext,
) -> CliResult<LayerConfig> {
    let (_, mut config, source) = resolve_project_config(cfg_context)?;
    apply_global_defaults_and_record(&mut config, source, cfg_context).await?;
    Ok(config)
}

/// Sets `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` (in any case) to an empty string.
pub(crate) fn remove_proxy_env() {
    for (key, _val) in std::env::vars() {
        let lower_key = key.to_lowercase();
        if matches!(
            lower_key.as_str(),
            "http_proxy" | "https_proxy" | "all_proxy"
        ) {
            // we set instead of unset since this way extension
            // will be able to propogate it as well.
            // TODO: Audit that the environment access only happens in single-threaded code.
            unsafe { std::env::set_var(key, "") }
        }
    }
}

/// Enable Santa-compatible signing mode when `santactl` is present.
#[cfg(target_os = "macos")]
pub(crate) fn maybe_enable_santa_mode() {
    let already_set = env::var(MIRRORD_SANTA_MODE_ENV)
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .and_then(|value| value.parse::<bool>().ok())
        .is_some();
    if already_set {
        return;
    }

    let present = which("santactl").is_ok();
    unsafe {
        env::set_var(MIRRORD_SANTA_MODE_ENV, present.to_string());
    }
    tracing::debug!("santa mode: {present}")
}

/// Used to pipe std[in/out/err] to "/dev/null" to prevent any printing to prevent any unwanted
/// side effects
#[cfg(not(target_os = "windows"))]
unsafe fn redirect_fd_to_dev_null(fd: libc::c_int) {
    unsafe {
        let devnull_fd = libc::open(b"/dev/null\0" as *const [u8; 10] as _, libc::O_RDWR);
        libc::dup2(devnull_fd, fd);
        libc::close(devnull_fd);
    }
}

/// Create a new session for the proxy process, detaching from the original terminal.
/// This makes the process not to receive signals from the "mirrord" process or it's parent
/// terminal fixes some side effects such as <https://github.com/metalbear-co/mirrord/issues/1232>
#[cfg(not(target_os = "windows"))]
pub(crate) unsafe fn detach_io() -> Result<(), nix::Error> {
    unsafe {
        nix::unistd::setsid()?;

        // flush before redirection
        {
            // best effort
            let _ = std::io::stdout().lock().flush();
        }
        for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            redirect_fd_to_dev_null(fd);
        }
        Ok(())
    }
}

/// "Reparent" this process to init by forking and then exiting in the
/// parent. The child process will get reparented to init,
/// and return from this function.
///
/// # Safety
///
/// This function forks the current process.
/// If the current process uses multiple threads,
/// it will be bound by [`signal-safety`](https://man7.org/linux/man-pages/man7/signal-safety.7.html) rules after returning from this function.
#[cfg(unix)]
pub(crate) unsafe fn reparent_to_init() -> Result<(), nix::Error> {
    use std::process::exit;

    use nix::unistd::{ForkResult, fork};

    unsafe {
        match fork()? {
            ForkResult::Parent { .. } => exit(0),
            ForkResult::Child => Ok(()),
        }
    }
}

/// Check whether a process with the given PID is still running.
#[cfg(unix)]
pub(crate) fn is_pid_alive(pid: u32) -> bool {
    use nix::{sys::signal::kill, unistd::Pid};

    match kill(Pid::from_raw(pid as i32), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        // EPERM means the process exists but we can't signal it.
        Err(_) => true,
    }
}

#[cfg(windows)]
pub(crate) fn is_pid_alive(pid: u32) -> bool {
    // Untested AI slop
    resolve_command("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(&pid.to_string()))
        .unwrap_or(false)
}

/// Poll `watch_pid` until it exits, then clean up the given container and/or process.
/// Runs as the `cleanup-guardian` hidden subcommand, fully detached from the terminal.
#[cfg(unix)]
pub fn run_cleanup_guardian(
    watch_pid: u32,
    container_runtime: Option<String>,
    container_name: Option<String>,
    process_pid: Option<u32>,
) {
    while is_pid_alive(watch_pid) {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }

    if let (Some(runtime), Some(name)) = (container_runtime, container_name) {
        let _ = resolve_command(&runtime).args(["rm", "-f", &name]).output();
    }

    if let Some(pid) = process_pid {
        let pid = nix::unistd::Pid::from_raw(pid as i32);
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        std::thread::sleep(std::time::Duration::from_secs(1));
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
    }
}

/// Creates a listening socket using socket2
/// to control the backlog and manage scenarios where
/// the proxy is under heavy load.
/// <https://github.com/metalbear-co/mirrord/issues/1716#issuecomment-1663736500>
/// in macOS backlog is documented to be hardcoded limited to 128.
#[tracing::instrument(level = Level::TRACE, ret)]
pub(crate) fn create_listen_socket(addr: SocketAddr) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;

    socket.bind(&socket2::SockAddr::from(addr))?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;

    // socket2 -> std -> tokio
    TcpListener::from_std(socket.into())
}

/// Returns whether this internal proxy process runs in the container mode.
///
/// Uses the [`MIRRORD_INTPROXY_CONTAINER_MODE_ENV`] variable.
pub fn intproxy_container_mode() -> bool {
    std::env::var(MIRRORD_INTPROXY_CONTAINER_MODE_ENV)
        .ok()
        .and_then(|value| value.parse::<bool>().ok())
        .unwrap_or_default()
}

/// Escapes control and direction-changing characters in captured traffic.
///
/// Keep line breaks and tabs so multiline bodies remain readable.
pub(super) fn printable(text: &str) -> Cow<'_, str> {
    let mut escaped: Option<String> = None;
    let mut chars = text.char_indices().peekable();

    while let Some((index, character)) = chars.next() {
        let keep = match character {
            '\n' | '\t' => true,
            // A carriage return without a newline moves the cursor over existing text.
            '\r' => chars.peek().is_some_and(|&(_, next)| next == '\n'),
            _ => !character.is_control() && !is_direction_change(character),
        };

        if keep {
            if let Some(escaped) = &mut escaped {
                escaped.push(character);
            }
        } else {
            let escaped = escaped.get_or_insert_with(|| {
                let mut escaped = String::with_capacity(text.len());
                escaped.push_str(text.split_at(index).0);
                escaped
            });
            escaped.extend(character.escape_default());
        }
    }

    escaped.map_or(Cow::Borrowed(text), Cow::Owned)
}

/// Returns whether `character` changes text direction under the Unicode bidirectional algorithm.
pub(super) fn is_direction_change(character: char) -> bool {
    matches!(
        character,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

pub(crate) mod mirrord_dir {
    use std::{env::home_dir, fs::create_dir_all, path::PathBuf};

    /// Returns a [`PathBuf`] for `$HOME/.mirrord` if $HOME could be determined, and creates
    /// `$HOME/.mirrord` if it doesn't exist. Tries to create `~/.mirrord` if $HOME could not be
    /// determined.
    pub(crate) fn get_path_and_create_with_fallback() -> Result<PathBuf, std::io::Error> {
        let dir = get_path_or_fallback();
        if !dir.exists() {
            create_dir_all(&dir)?;
        }
        Ok(dir)
    }

    /// Returns a [`PathBuf`] for `$HOME/.mirrord` if $HOME could be determined or `~/.mirrord`. The
    /// directory is not guaranteed to exist.
    pub(crate) fn get_path_or_fallback() -> PathBuf {
        get_path().unwrap_or(PathBuf::from("~"))
    }

    /// Returns a [`PathBuf`] for `$HOME/.mirrord` if $HOME could be determined. The directory is
    /// not guaranteed to exist.
    pub(crate) fn get_path() -> Option<PathBuf> {
        home_dir().map(|home| home.join(".mirrord"))
    }
}
