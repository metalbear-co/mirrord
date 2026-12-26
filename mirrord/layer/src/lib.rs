// NOTE(gabriela): prevent compiling lib.rs so layer acts as empty
// library to allow layer-lib as optional dependency for unix.
#![cfg(unix)]
#![allow(rustdoc::private_intra_doc_links)]
#![warn(clippy::indexing_slicing)]
#![deny(unused_crate_dependencies)]

//! Loaded dynamically with your local process.
//!
//! Paired with `mirrord-agent`, it makes your local process behave as if it was running in a
//! remote context.
//!
//! Check out the [Introduction](https://metalbear.com/mirrord/docs/overview/introduction/) guide to learn
//! more about mirrord.
//!
//! ## How it works
//!
//! This crate intercepts your processes' [`libc`] calls, and instead of executing them locally (as
//! normal), it instead forwards them as a message to the mirrord-agent pod.
//! The operation is executed there, with the result being returned back to `mirrord-layer`, and
//! finally to the original [`libc`] call.
//!
//! ### Example
//!
//! Let's say you have a Node.js app that just opens a file, like this:
//!
//! - `open-file.mjs`
//!
//! ```js
//! import { open } from 'node:fs';
//!
//! const file = open('/tmp/hello.txt');
//! ```
//!
//! When run with mirrord, this is what's going to happen:
//!
//! 1. We intercept the call to [`libc::open`] using our `open_detour` hook, which calls
//!    [`file::ops::open`];
//!
//! 2. [`file::ops::open`] sends an open file message to `mirrord-agent`;
//!
//! 3. `mirrore-agent` tries to open `/tmp/hello.txt` in the remote context it's running, and
//!    returns the result of the operation back to `mirrord-layer`;
//!
//! 4. We handle the mapping of the remote file (the one we have open in `mirrord-agent`), and a
//!    local file (temporarily created);
//!
//! 5. And finally, we return the expected result (type) to your Node.js application, as if it had
//!    just called [`libc::open`].
//!
//! Your application will get an fd that is valid in the context of mirrord, and calls to other file
//! functions (like [`libc::read`]), will work just fine, operating on the remote file.
//!
//! ## Configuration
//!
//! The functions we intercept are controlled via the `mirrord-config` crate, check its
//! documentation for more details, or
//! [Configuration](https://metalbear.com/mirrord/docs/reference/configuration/) for usage information.

extern crate alloc;
extern crate core;

#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
use std::ffi::c_void;
use std::{
    cell::Cell,
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    net::{IpAddr, SocketAddr},
    os::{
        fd::{IntoRawFd, RawFd},
        unix::process::parent_id,
    },
    panic,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};

use ctor::ctor;
use file::{OPEN_FILES, ops::RemoteFile};
use hooks::HookManager;
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
use libc::c_char;
use libc::{c_int, pid_t};
#[cfg(target_os = "linux")]
use libc::{c_long, statx};
use load::ExecuteArgs;
#[cfg(doc)]
use mirrord_config::feature::fs::FsConfig;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, feature::env::mapper::EnvVarsRemapper,
};
use mirrord_debug_hold::env::dotnet_ports;
use mirrord_intproxy_protocol::NewSessionRequest;
#[cfg(target_os = "linux")]
use mirrord_layer_lib::detour::DetourExt;
#[cfg(doc)]
use mirrord_layer_lib::setup::SETUP;
use mirrord_layer_lib::{
    HookError,
    detour::DetourGuard,
    error::{LayerError, Result},
    logging::init_tracing,
    proxy_connection::{PROXY_CONNECTION, ProxyConnection},
    setup::{LayerSetup, init_layer_setup, setup},
    socket::dns::reverse_dns::REMOTE_DNS_REVERSE_MAPPING,
    trace_only::is_trace_only_mode,
};
use mirrord_layer_macro::{hook_fn, hook_guard_fn};
use mirrord_protocol::{EnvVars, GetEnvVarsRequest};
use nix::{
    errno::Errno,
    fcntl::{OFlag, open},
    sys::stat::Mode,
};
use socket::{SOCKETS, UserSocket, ops::release_socket};

pub(crate) use crate::macros::*;
use crate::{
    common::make_proxy_request_with_response, load::LoadType, socket::hooks::MANAGED_ADDRINFO,
};

#[cfg(target_os = "macos")]
fn collect_sip_x64_fallback() {
    let Some(binary_path) = std::env::var_os(mirrord_sip::MIRRORD_SIP_X64_FALLBACK_ENV) else {
        return;
    };
    // SAFETY: the layer constructor runs before user threads start, env mutation won't cause races.
    unsafe { std::env::remove_var(mirrord_sip::MIRRORD_SIP_X64_FALLBACK_ENV) };

    let _detour_guard = DetourGuard::new();
    let result = mirrord_sip::rosetta::current_macos_version().and_then(|os_version| {
        mirrord_sip::rosetta::record_rosetta_fallback(
            binary_path.to_string_lossy().into_owned(),
            os_version,
        )
    });

    if let Err(error) = result {
        tracing::warn!(%error, "Failed to collect the SIP x86_64 fallback");
    }
}

/// Silences `deny(unused_crate_dependencies)`.
///
/// These dependencies are only used in integration tests.
#[cfg(test)]
mod integration_tests_deps {
    use actix_codec as _;
    use futures as _;
    use mirrord_intproxy as _;
    use mirrord_layer_tests as _;
    use mirrord_test_utils as _;
    use serde_json as _;
    use tempfile as _;
    use test_cdylib as _;
    use tokio as _;
    use tracing_subscriber as _;
}

mod common;
#[cfg(target_os = "linux")]
mod diagnostics;
mod exec_hooks;
#[cfg(target_os = "macos")]
mod exec_utils;
mod file;
mod hooks;
mod load;
mod macros;
mod program_stdout;
mod ready;
mod socket;
#[cfg(target_os = "macos")]
mod tls;
mod turbo;

#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
mod go;

/// if this env var exists, we exit.
/// This to allow a way to protect from mirrord being used in destructive tests and such.
const FAILSAFE_ENV: &str = "MIRRORD_DONT_LOAD";

// The following statics are to avoid using CoreFoundation or high level macOS APIs
// that aren't safe to use after fork.

/// Executable information (name, args)
static EXECUTABLE_ARGS: OnceLock<ExecuteArgs> = OnceLock::new();

/// Executable path we're loaded to
static EXECUTABLE_PATH: OnceLock<String> = OnceLock::new();

/// Read/write timeout for layer<->intproxy TCP sockets.
/// Can be configured in the [`LayerConfig`].
static PROXY_CONNECTION_TIMEOUT: OnceLock<Duration> = OnceLock::new();

/// Loads mirrord configuration and does some patching (SIP, dotnet, etc)
fn layer_pre_initialization() -> Result<(), LayerError> {
    // we don't care about value, just that this env exists
    let dont_start = std::env::var(FAILSAFE_ENV).is_ok();
    if dont_start {
        panic!("{FAILSAFE_ENV} environment variable found, stopping execution.")
    }

    let given_process = ExecuteArgs::from_env()?;
    let given_process = EXECUTABLE_ARGS.get_or_init(|| given_process);

    let executable_path = std::env::current_exe()?.to_string_lossy().into_owned();
    EXECUTABLE_PATH.get_or_init(|| executable_path);

    let mut config = mirrord_config::util::read_resolved_config()?;

    // `feature.magic.turbo`: if this is a Next.js process, flag localhost-ignoring (via env) so it
    // and its Turbopack worker children keep loopback IPC local.
    if config.feature.magic.turbo {
        turbo::detect(&given_process.args);
        turbo::apply(&mut config);
    }

    #[cfg(target_os = "macos")]
    let patch_binaries = config
        .sip_binaries
        .clone()
        .map(|x| x.to_vec())
        .unwrap_or_default();

    #[cfg(target_os = "macos")]
    let skip_patch_binaries = config.skip_sip.to_vec();

    // SIP Patch the process' binary then re-execute it. Needed
    // for https://github.com/metalbear-co/mirrord/issues/1529
    #[cfg(target_os = "macos")]
    if given_process.ends_with("dotnet") {
        let path = EXECUTABLE_PATH
            .get()
            .expect("EXECUTABLE_PATH needs to be set!");
        let args = EXECUTABLE_ARGS
            .get()
            .expect("EXECUTABLE_ARGS needs to be set!")
            .args
            .clone();
        let load_type = match &given_process.load_type(&config) {
            LoadType::Full => "full",
            LoadType::SIPOnly => "SIP only",
            LoadType::Skip => "skip",
        };
        let log_info = config
            .experimental
            .sip_log_destination
            .as_ref()
            .map(|log_destination| mirrord_sip::SipLogInfo {
                log_destination,
                args: Some(args.as_slice()),
                load_type: Some(load_type),
            });

        if let Ok(Some(result)) = mirrord_sip::sip_patch(
            path,
            mirrord_sip::SipPatchOptions {
                patch: &patch_binaries,
                skip: &skip_patch_binaries,
                sip_binaries_dir: config
                    .experimental
                    .sip_utils
                    .then(|| mirrord_sip::MIRRORD_BINARIES_DIR_PATH_BUF.as_path()),
            },
            log_info,
        ) {
            if let Some(fallback) = result.x64_fallback.as_ref() {
                // SAFETY: the layer constructor runs before user threads start, so environment
                // mutation cannot race another thread.
                unsafe {
                    std::env::set_var(
                        mirrord_sip::MIRRORD_SIP_X64_FALLBACK_ENV,
                        fallback.as_os_str(),
                    )
                };
            }
            let err = exec::execvp(result.path, args);
            tracing::error!("Couldn't execute {:?}", err);
            return Err(LayerError::ExecFailed(err));
        }
    }

    match given_process.load_type(&config) {
        LoadType::Full => layer_start(config),
        #[cfg(target_os = "macos")]
        LoadType::SIPOnly => sip_only_layer_start(config, patch_binaries, skip_patch_binaries),
        LoadType::Skip => load_only_layer_start(&config),
    }

    // Every start above, early returns included, ends here.
    ready::layer_ready()?;

    Ok(())
}

/// Ensures the standard fds (0-2) are open, pointing any closed one at `/dev/null`.
///
/// When the process is `exec`'d with a standard fd closed (Next.js with Turbopack does this with
/// stdin for its transform workers), any socket or file the layer opens can be assigned fds 0-2.
/// The application's runtime may then reconfigure the layer's fd as if it was a std stream (e.g.
/// `libuv` setting `O_NONBLOCK` on stdin), breaking the layer's connection to the internal proxy.
/// Must be called before the layer creates any long-lived fd, most importantly the
/// [`PROXY_CONNECTION`] socket.
/// Can still be opted out of with the deprecated
/// [`ExperimentalConfig::guard_std_fds`](mirrord_config::experimental::ExperimentalConfig).
///
/// See [#4622](https://github.com/metalbear-co/mirrord/issues/4622).
fn guard_std_fds() {
    for fd in 0..=2 {
        // SAFETY: `F_GETFD` accepts arbitrary descriptor numbers and reports closed ones with
        // `EBADF`, so probing does not require a valid borrowed descriptor.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } == -1 {
            // `open` returns the lowest free fd, which is exactly `fd`:
            // lower fds were verified or opened in previous iterations.
            // Converting to a raw descriptor keeps it open for the rest of the process lifetime.
            let _ = open("/dev/null", OFlag::O_RDWR, Mode::empty()).map(IntoRawFd::into_raw_fd);
        }
    }
}

/// Initialize a new session with the internal proxy and set [`PROXY_CONNECTION`]
/// if not in trace only mode.
fn load_only_layer_start(config: &LayerConfig) {
    if config.experimental.guard_std_fds {
        guard_std_fds();
    }

    #[cfg(target_os = "macos")]
    collect_sip_x64_fallback();

    // Check if we're in trace only mode (no agent)
    if is_trace_only_mode() {
        return;
    }

    let address = std::env::var(MIRRORD_LAYER_INTPROXY_ADDR)
        .expect("missing internal proxy address")
        .parse::<SocketAddr>()
        .expect("malformed internal proxy address");

    let new_connection = ProxyConnection::new(
        address,
        NewSessionRequest {
            process_info: EXECUTABLE_ARGS
                .get()
                .expect("EXECUTABLE_ARGS MUST BE SET")
                .to_process_info(config),
            parent_layer: None,
        },
        *PROXY_CONNECTION_TIMEOUT
            .get_or_init(|| Duration::from_secs(config.internal_proxy.socket_timeout)),
    )
    .expect("failed to initialize proxy connection");

    unsafe {
        // SAFETY
        // Called only from library constructor.
        #[allow(static_mut_refs)]
        PROXY_CONNECTION
            .set(new_connection)
            .expect("setting PROXY_CONNECTION singleton")
    }
}

/// The one true start of mirrord-layer.
///
/// Calls [`layer_pre_initialization`], which runs mirrord-layer.
#[ctor]
fn mirrord_layer_entry_point() {
    if cfg!(test) {
        return;
    }

    let res = panic::catch_unwind(|| match layer_pre_initialization() {
        Err(LayerError::NoProcessFound) => {}
        Err(e) => {
            eprintln!("mirrord layer setup failed with {e:?}");
            std::process::exit(-1)
        }
        Ok(()) => {}
    });

    if res.is_err() {
        eprintln!("mirrord layer setup panicked");
        std::process::exit(-1);
    }
}

/// Occurs after [`layer_pre_initialization`] has succeeded.
///
/// Initialized the main parts of mirrord-layer.
///
/// ## Details
///
/// Sets up a few things based on the [`LayerConfig`] given by the user:
///
/// 1. [`guard_std_fds`] so the layer's own fds cannot be assigned std fd numbers;
///
/// 2. [`init_tracing`] for `tracing_subscriber` or `mirrord_console`
///
/// 3. Global [`SETUP`];
///
/// 4. Global [`PROXY_CONNECTION`];
///
/// 5. Replaces the [`libc`] calls with our hooks with [`enable_hooks`];
///
/// 6. Fetches remote environment from the agent (if enabled with
///    [`EnvFileConfig::load_from_process`](mirrord_config::feature::env::EnvFileConfig::load_from_process)).
fn layer_start(config: LayerConfig) {
    if config.experimental.guard_std_fds {
        guard_std_fds();
    }
    init_tracing();

    let proxy_connection_timeout = *PROXY_CONNECTION_TIMEOUT
        .get_or_init(|| Duration::from_secs(config.internal_proxy.socket_timeout));

    let process_info = EXECUTABLE_ARGS
        .get()
        .expect("EXECUTABLE_ARGS MUST BE SET")
        .to_process_info(&config);

    // initialize LayerSetup from config
    init_layer_setup(config, false);

    let state = setup();
    enable_hooks(state);
    register_atfork_handlers();

    let _detour_guard = DetourGuard::new();

    #[cfg(target_os = "macos")]
    collect_sip_x64_fallback();

    // remove resolved encoded config from env vars when logging them
    let env_vars_print_only: Vec<_> = std::env::vars()
        .filter(|(k, _v)| k != LayerConfig::RESOLVED_CONFIG_ENV)
        .collect();
    tracing::info!("Initializing mirrord-layer!");
    #[cfg(target_os = "linux")]
    diagnostics::log_environment();
    tracing::debug!(
        executable = ?EXECUTABLE_PATH.get(),
        args = ?EXECUTABLE_ARGS.get(),
        pid = std::process::id(),
        parent_pid = parent_id(),
        env_vars = ?env_vars_print_only,
        "Loaded into executable (base64 config omitted)",
    );

    if is_trace_only_mode() {
        tracing::debug!("Skipping new intproxy connection (trace only)");
        return;
    }

    #[allow(static_mut_refs)]
    unsafe {
        let address = setup().proxy_address();
        let new_connection = ProxyConnection::new(
            address,
            NewSessionRequest {
                process_info,
                parent_layer: None,
            },
            proxy_connection_timeout,
        )
        .unwrap_or_else(|_| panic!("failed to initialize proxy connection at {address}"));
        PROXY_CONNECTION
            .set(new_connection)
            .expect("setting PROXY_CONNECTION singleton")
    }

    let fetch_env = setup().env_config().load_from_process.unwrap_or(false)
        && !std::env::var(REMOTE_ENV_FETCHED)
            .unwrap_or_default()
            .parse::<bool>()
            .unwrap_or(false);
    if fetch_env {
        let env = fetch_env_vars();
        for (key, value) in env {
            // TODO: Audit that the environment access only happens in single-threaded code.
            unsafe { std::env::set_var(key, value) };
        }

        // TODO: Audit that the environment access only happens in single-threaded code.
        unsafe { std::env::set_var(REMOTE_ENV_FETCHED, "true") };
    }

    if let Some(unset) = setup().env_config().unset.as_ref() {
        let unset = unset.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
        std::env::vars().for_each(|(key, _)| {
            if unset.contains(&key.to_lowercase()) {
                // TODO: Audit that the environment access only happens in single-threaded code.
                unsafe { std::env::remove_var(&key) };
            }
        });
    }

    #[cfg(target_os = "macos")]
    if setup().experimental().applev.as_ref().is_some() {
        unsafe {
            let mut applev = exec_utils::extract_applev();
            let mut count: usize = 0;
            while !(*applev).is_null() {
                let c_str = std::ffi::CStr::from_ptr(*applev);
                tracing::info!("applev[{}]: {}", count, c_str.to_string_lossy());
                applev = applev.add(1);
                count = count.saturating_add(1);
            }
            tracing::info!(count, "Finished reading Apple variables");
        }
    }
}

/// Name of environment variable used to mark whether remote environment has already been fetched.
const REMOTE_ENV_FETCHED: &str = "MIRRORD_REMOTE_ENV_FETCHED";

/// Fetches remote environment from the agent.
/// Uses [`SETUP`] and [`PROXY_CONNECTION`] globals.
fn fetch_env_vars() -> HashMap<String, String> {
    let (env_vars_exclude, env_vars_include) = match (
        setup()
            .env_config()
            .exclude
            .clone()
            .map(|exclude| exclude.join(";")),
        setup()
            .env_config()
            .include
            .clone()
            .map(|include| include.join(";")),
    ) {
        (Some(..), Some(..)) => {
            panic!("invalid env config");
        }
        (Some(exclude), None) => (HashSet::from(EnvVars(exclude)), HashSet::new()),
        (None, Some(include)) => (HashSet::new(), HashSet::from(EnvVars(include))),
        (None, None) => (HashSet::new(), HashSet::from(EnvVars("*".to_owned()))),
    };

    let mut env_vars = if !env_vars_exclude.is_empty() || !env_vars_include.is_empty() {
        {
            make_proxy_request_with_response(GetEnvVarsRequest {
                env_vars_filter: env_vars_exclude,
                env_vars_select: env_vars_include,
            })
            .expect("failed to make request to proxy")
            .expect("failed to fetch remote env")
        }
    } else {
        Default::default()
    };

    setup().layer_config().sanitize_remote_env(&mut env_vars);
    // As in `exec`'s own fetch: a pod's own ports name sockets inside the pod, which no local
    // runtime can reach, and one with `suspend` keeps it paused for good. They're dropped before
    // the env file and the overrides apply, and only fetched variables are set, so the user's own
    // values stay.
    dotnet_ports::drop_remote(&mut env_vars);

    if let Some(file) = &setup().env_config().env_file {
        let envs_from_file = dotenvy::from_path_iter(file)
            .and_then(|iter| iter.collect::<Result<Vec<_>, _>>())
            .expect("failed to access the env file");

        env_vars.extend(envs_from_file);
    }

    if let Some(mapping) = setup().env_config().mapping.clone() {
        env_vars = EnvVarsRemapper::new(mapping, env_vars)
            .expect("Failed creating regex, this should've been caught when verifying config!")
            .remapped();
    }

    if let Some(overrides) = setup().env_config().r#override.as_ref() {
        env_vars.extend(overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    env_vars
}

/// We need to hook execve syscall to allow mirrord-layer to be loaded with sip patch when loading
/// mirrord-layer on a process where specified to skip with MIRRORD_SKIP_PROCESSES
#[cfg(target_os = "macos")]
fn sip_only_layer_start(
    config: LayerConfig,
    patch_binaries: Vec<String>,
    skip_patch_binaries: Vec<String>,
) {
    load_only_layer_start(&config);

    let mut hook_manager = HookManager::new(config.experimental.native_hooks.unwrap_or_default());

    unsafe {
        exec_utils::enable_macos_hooks(&mut hook_manager, patch_binaries, skip_patch_binaries)
    };
    unsafe { exec_hooks::hooks::enable_exec_hooks(&mut hook_manager) };
    unsafe { replace!(&mut hook_manager, "vfork", vfork_detour, FnVfork, FN_VFORK) };

    init_layer_setup(config, true);

    unsafe { file::hooks::enable_file_hooks(&mut hook_manager) };
    hook_manager
        .commit()
        .expect("failed to commit mirrord hooks");
    register_atfork_handlers();

    if let Some(unset) = setup().env_config().unset.as_ref() {
        let unset = unset.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>();
        std::env::vars().for_each(|(key, _)| {
            if unset.contains(&key.to_lowercase()) {
                unsafe { std::env::remove_var(&key) };
            }
        });
    }
}

/// Prepares the [`HookManager`] and [`replace!`]s [`libc`] calls with our hooks, according to what
/// the user configured.
///
/// ## Parameters
///
/// - `enabled_file_ops`: replaces [`libc`] file-ish calls with our own from [`file::hooks`], see
///   `FsConfig::is_active`, and [`hooks::enable_file_hooks`](file::hooks::enable_file_hooks);
///
/// - `enabled_remote_dns`: replaces [`libc::getaddrinfo`] and [`libc::freeaddrinfo`] when this is
///   `true`, see [`NetworkConfig`](mirrord_config::feature::network::NetworkConfig), and
///   [`hooks::enable_socket_hooks`](socket::hooks::enable_socket_hooks).
#[mirrord_layer_macro::instrument(level = tracing::Level::TRACE)]
fn enable_hooks(state: &LayerSetup) {
    let enabled_file_ops = state.fs_config().is_active();
    let enabled_remote_dns = state.remote_dns_enabled();

    let mut hook_manager = HookManager::new(state.experimental().native_hooks.unwrap_or_default());

    unsafe {
        replace!(&mut hook_manager, "close", close_detour, FnClose, FN_CLOSE);
        replace!(
            &mut hook_manager,
            "close$NOCANCEL",
            close_nocancel_detour,
            FnClose_nocancel,
            FN_CLOSE_NOCANCEL
        );

        replace!(
            &mut hook_manager,
            "__close_nocancel",
            __close_nocancel_detour,
            Fn__close_nocancel,
            FN___CLOSE_NOCANCEL
        );

        replace!(
            &mut hook_manager,
            "__close",
            __close_detour,
            Fn__close,
            FN___CLOSE
        );

        // Solve leak on uvloop which calls the syscall directly.
        #[cfg(target_os = "linux")]
        {
            replace!(
                &mut hook_manager,
                "uv_fs_close",
                uv_fs_close_detour,
                FnUv_fs_close,
                FN_UV_FS_CLOSE
            );
        };

        #[cfg(target_os = "linux")]
        if state.experimental().hook_libc_syscall {
            replace!(
                &mut hook_manager,
                "syscall",
                syscall_detour,
                FnSyscall,
                FN_SYSCALL
            );
        };

        replace!(&mut hook_manager, "fork", fork_detour, FnFork, FN_FORK);
        replace!(&mut hook_manager, "vfork", vfork_detour, FnVfork, FN_VFORK);
    };

    unsafe {
        socket::hooks::enable_socket_hooks(
            &mut hook_manager,
            enabled_remote_dns,
            state.experimental(),
        )
    };

    if cfg!(target_os = "macos") || state.experimental().enable_exec_hooks_linux {
        unsafe { exec_hooks::hooks::enable_exec_hooks(&mut hook_manager) };
    }

    #[cfg(target_os = "macos")]
    {
        use crate::exec_utils::enable_macos_hooks;

        let patch_binaries = state.sip_binaries();
        let skip_patch_binaries = state.skip_patch_binaries();
        unsafe { enable_macos_hooks(&mut hook_manager, patch_binaries, skip_patch_binaries) };

        if state.experimental().trust_any_certificate {
            unsafe { tls::enable_tls_hooks(&mut hook_manager) };
        }
    }

    if enabled_file_ops {
        unsafe { file::hooks::enable_file_hooks(&mut hook_manager) };
    }

    #[cfg(all(
        any(target_arch = "x86_64", target_arch = "aarch64"),
        target_os = "linux"
    ))]
    {
        go::enable_hooks(
            &mut hook_manager,
            state.experimental().go_asmcgocall.unwrap_or_default(),
        );
    }

    #[cfg(all(
        any(target_arch = "x86_64", target_arch = "aarch64"),
        target_os = "linux"
    ))]
    {
        if state.experimental().dlopen_cgo {
            unsafe {
                replace!(
                    &mut hook_manager,
                    "dlopen",
                    dlopen_detour,
                    FnDlopen,
                    FN_DLOPEN
                );
            }
        }
    }

    hook_manager
        .commit()
        .expect("failed to commit mirrord hooks");
}

/// Keeps a `fork` out of the middle of a close.
///
/// [`close_layer_fd`], `closedir` of a remote directory, and the calls that put a new fd on top of
/// a remote file (`dup2`, `dup3`, and `dup`, `fcntl(F_DUPFD)`, `open` or `openat` on an fd number
/// that still has an entry) hold this lock from the change of [`SOCKETS`], [`OPEN_FILES`] or
/// `OPEN_DIRS` until they have sent the close requests to the intproxy. [`atfork_prepare`] takes it
/// too. Without it, a `fork` on another thread can happen after the layer removed the fd but before
/// it sent the close request. When the child connects, the intproxy copies the port subscriptions,
/// remote files and remote directories of the parent to the child. The child does not have the fd,
/// so nothing closes its copy until the child exits.
///
/// `listen` takes it for a moment before it sends `PortSubscribe`, so that the subscription of a
/// new listener does not reach the intproxy before the `PortUnsubscribe` of an earlier listener on
/// the same address.
///
/// This lock is separate from [`SOCKETS`] and [`OPEN_FILES`], so that the close code can release
/// these locks before its I/O, and other hooks do not wait for that I/O. Also, [`close_layer_fd`]
/// takes it only for an fd that is in one of these maps, so a close of another fd does not wait.
pub(crate) static CLOSE_FORK_LOCK: Mutex<()> = Mutex::new(());

/// Shared code for closing `fd` in our data structures.
///
/// Callers should call this before their respective close: once the kernel frees `fd`, another
/// thread can get the same number for a new remote file, and a later call here would drop that
/// file instead.
///
/// ## Details
///
/// Removes the `fd` key from either [`SOCKETS`] or [`OPEN_FILES`], and sends the close requests
/// to the intproxy, while it holds [`CLOSE_FORK_LOCK`]. It does nothing for an fd that is in
/// neither map.
/// **DON'T ADD LOGS HERE SINCE CALLER MIGHT CLOSE STDOUT/STDERR CAUSING THIS TO CRASH**
#[mirrord_layer_macro::instrument(level = "trace", fields(pid = std::process::id()))]
pub(crate) fn close_layer_fd(fd: c_int) -> Result<(), HookError> {
    // Most fds are not in the maps, so look first, and only take the lock for an fd that is. If
    // another thread adds `fd` to a map after this check, the entry is for its own new resource,
    // and this close must keep it.
    let in_sockets = SOCKETS
        .lock()
        .expect("SOCKETS lock failed")
        .contains_key(&fd);
    let in_open_files = setup().fs_config().is_active()
        && OPEN_FILES
            .lock()
            .expect("OPEN_FILES lock failed")
            .contains_key(&fd);
    if !in_sockets && !in_open_files {
        return Ok(());
    }

    let _fork_guard = CLOSE_FORK_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    // Remove from sockets in a separate statement, so that the `SOCKETS` guard is dropped before
    // the requests to the intproxy below: `UserSocket::close`, and the drop of a `RemoteFile`. A
    // guard in the `match` scrutinee stays alive until the end of the `match`.
    let removed = SOCKETS.lock().expect("SOCKETS lock failed").remove(&fd);
    match removed {
        Some(socket) => {
            release_socket(socket);
            Ok(())
        }
        _ => {
            if setup().fs_config().is_active() {
                // Dropped after the `OPEN_FILES` guard, see [`OPEN_FILES`].
                let removed_file = OPEN_FILES
                    .lock()
                    .expect("OPEN_FILES lock failed")
                    .remove(&fd);

                if let Some(arc) = removed_file
                    && let Some(removed_file) = Arc::into_inner(arc)
                {
                    removed_file.close()
                } else {
                    Ok(())
                }
            } else {
                Ok(())
            }
        }
    }
}

// TODO: When this is annotated with `hook_guard_fn`, then the outgoing sockets never call it (we
// just bypass). Everything works, so, should we intervene?
//
/// Attempts to close on a managed `Socket`, if there is no socket with `fd`, then this means we
/// either let the `fd` bypass and call [`libc::close`] directly, or it might be a managed file
/// `fd`, so it tries to do the same for files.
///
/// ## Hook
///
/// Replaces [`libc::close`].
#[hook_guard_fn]
pub(crate) unsafe extern "C" fn close_detour(fd: c_int) -> c_int {
    unsafe {
        // `close_layer_fd` first, then the real close.
        let layer_result = close_layer_fd(fd);
        let real_result = FN_CLOSE(fd);
        if real_result == 0
            && let Err(hook_err) = layer_result
        {
            hook_err.into()
        } else {
            real_result
        }
    }
}

/// The layer's global mutexes, locked by [`atfork_prepare`] and released by [`atfork_release`].
struct ForkGuards {
    _close: MutexGuard<'static, ()>,
    _sockets: MutexGuard<'static, HashMap<RawFd, Arc<UserSocket>>>,
    _open_files: MutexGuard<'static, HashMap<RawFd, Arc<RemoteFile>>>,
    _addr_info: MutexGuard<'static, HashSet<usize>>,
    _dns_mapping: MutexGuard<'static, HashMap<IpAddr, String>>,
}

thread_local! {
    /// Holds the [`ForkGuards`] from [`atfork_prepare`] until [`atfork_release`].
    ///
    /// `Some` means the locks are held, and taking the value unlocks them.
    ///
    /// This is thread local because `prepare` and `parent`/`child` handlers run on the same
    /// forking thread, and one thread must **not** set or unset another forking thread's guards.
    static FORK_GUARDS: Cell<Option<ForkGuards>> = const { Cell::new(None) };
}

/// `prepare` handler for [`libc::pthread_atfork`].
///
/// When running in a multi-threaded app, another thread can hold one of our mutexes while the fork
/// executes. The child only gets the forking thread, so there that mutex stays locked forever with
/// no owner to unlock it, and the first hook that tries to take it deadlocks - see
/// <https://github.com/metalbear-co/mirrord/issues/3659#issuecomment-3433990010>.
///
/// We acquire these locks across the `fork` syscall. The child inherits them locked right after
/// the syscall. [`atfork_release`] unlocks them.
///
/// We can't lock these in [`fork_with_detour_guard`] before calling FN_FORK. Because if the user app
/// registers a fork handler that tries acquiring these locks, the app reaches a deadlock.
///
/// `prepare` handlers are ran in the reverse order of their registration. We register before
/// user app starts so our handler runs after user apps' handlers.
extern "C" fn atfork_prepare() {
    // Poisoning doesn't matter here, we want the lock and not the data.
    // `CLOSE_FORK_LOCK` comes first, because the code that takes it locks the maps after it.
    let guards = ForkGuards {
        _close: CLOSE_FORK_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        _sockets: SOCKETS.lock().unwrap_or_else(PoisonError::into_inner),
        _open_files: OPEN_FILES.lock().unwrap_or_else(PoisonError::into_inner),
        _addr_info: MANAGED_ADDRINFO
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        _dns_mapping: REMOTE_DNS_REVERSE_MAPPING
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    };

    FORK_GUARDS.set(Some(guards));
}

/// `parent` and `child` handler for [`libc::pthread_atfork`], releasing what [`atfork_prepare`]
/// took.
extern "C" fn atfork_release() {
    drop(FORK_GUARDS.take());
}

/// Registers [`atfork_prepare`] and [`atfork_release`] with `libc`.
///
/// Called from the layer's initialization.
fn register_atfork_handlers() {
    let result = unsafe {
        libc::pthread_atfork(
            Some(atfork_prepare),
            Some(atfork_release),
            Some(atfork_release),
        )
    };

    if result != 0 {
        tracing::error!(
            result,
            "Failed to register `fork` handlers, forking this process might deadlock it."
        );
    }
}

/// Hook for `libc::fork`.
///
/// Guarding layer's mutexes during fork syscall is handled by [`atfork_prepare`] and
/// [`atfork_release`].
///
/// on macOS, be wary what we do in this path as we might trigger <https://github.com/metalbear-co/mirrord/issues/1745>
#[hook_guard_fn]
pub(crate) unsafe extern "C" fn fork_detour() -> pid_t {
    unsafe { fork_with_detour_guard() }
}

/// Gives forked children their own connection before application code can close inherited resources.
/// Both fork hooks call this directly: calling another guarded hook would bypass child initialization
/// while the caller's detour guard is active.
///
/// # Safety
///
/// The caller must hold the current thread's active detour guard throughout this call and any
/// surrounding layer I/O, so connection initialization cannot recursively enter layer hooks.
unsafe fn fork_with_detour_guard() -> pid_t {
    unsafe {
        tracing::debug!("Process {} forking!.", std::process::id());

        let res = FN_FORK();

        match res.cmp(&0) {
            Ordering::Equal => {
                tracing::debug!("Child process initializing layer.");
                #[allow(static_mut_refs)]
                let parent_connection = match PROXY_CONNECTION.take() {
                    Some(conn) => conn,
                    None => {
                        tracing::debug!("Skipping new inptroxy connection (trace only)");
                        return res;
                    }
                };

                let new_connection = ProxyConnection::new(
                    parent_connection.proxy_addr(),
                    NewSessionRequest {
                        parent_layer: Some(parent_connection.layer_id()),
                        process_info: EXECUTABLE_ARGS
                            .get()
                            .expect("should always be set in layer constructor")
                            .to_process_info(setup().layer_config()),
                    },
                    PROXY_CONNECTION_TIMEOUT
                        .get()
                        .copied()
                        .expect("PROXY_CONNECTION_TIMEOUT should be set by now!"),
                )
                .expect("failed to establish proxy connection for child");
                #[allow(static_mut_refs)]
                PROXY_CONNECTION
                    .set(new_connection)
                    .expect("Failed setting PROXY_CONNECTION in child fork");
                // in macOS (and tbh sounds logical) we can't just drop the old connection in the
                // child, as it needs to access a mutex with invalid state, so we
                // need to forget it. better implementation would be to somehow
                // close the underlying connections but side effect should be
                // trivial
                std::mem::forget(parent_connection);
            }
            Ordering::Greater => tracing::debug!("Child process id is {res}."),
            Ordering::Less => tracing::debug!("fork failed"),
        }

        res
    }
}

/// Transparently replaces `vfork` call with a safer `fork`.
///
/// `vfork` and `fork` calls are very similar (except performance),
/// except that with `vfork` the parent process is blocked until the child exits or execs.
/// This hook uses a dummy pipe to handle this difference:
/// 1. Parent process creates a pipe with O_CLOEXEC flag.
/// 2. Parent process forks.
/// 3. Parent process closes the writing end and blocks on reading from the reading end.
/// 4. The read call returns with EOF when the child process exits or execs.
///
/// # Rationale
///
/// To properly handle child processes, we need to hook functions from the `exec` family.
/// These are often used in tandem with `vfork`. However, `vfork` requires the child process
/// not to write to memory (it's shared with the parent). Doing it in the child process results with
/// an undefined behavior. Since our hooks always write to memory, `vfork` is not our ally.
#[hook_guard_fn]
pub(crate) unsafe extern "C" fn vfork_detour() -> pid_t {
    #[cfg(target_os = "macos")]
    let pipe_result = {
        use nix::fcntl::{FcntlArg, FdFlag};

        nix::unistd::pipe().and_then(|pipe| {
            nix::fcntl::fcntl(&pipe.1, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
            Ok(pipe)
        })
    };
    #[cfg(target_os = "linux")]
    let pipe_result = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC);

    let (pipe_read, pipe_write) = match pipe_result {
        Ok(pipe) => pipe,
        Err(error) => {
            // If we cannot create the pipe, fallback to vfork.
            tracing::error!(
                %error,
                "Failed to create a dummy pipe for vfork emulation. \
                Letting the vfork happen. This might cause unforeseen issues. \
                {}",
                if error == Errno::EMFILE {
                    "Try increasing the process open files limit using `ulimit`."
                } else {
                    "This is most probably a bug, please report it."
                }
            );
            return unsafe { FN_VFORK() };
        }
    };

    let fork_result = unsafe { fork_with_detour_guard() };
    match fork_result.cmp(&0) {
        // We're the child.
        // Write end of the pipe will be dropped when we exit or exec,
        // notifying the parent.
        Ordering::Equal => {
            std::mem::drop(pipe_read);
        }
        // We're the parent.
        // To emulate vfork properly, we need to wait until the child
        // drops the write end of the pipe.
        // Regardless of what happens now, we return with success.
        // Worst case scenario, the parent will resume without waiting for the child to
        // exit/exec.
        Ordering::Greater => {
            std::mem::drop(pipe_write);
            let mut file = File::from(pipe_read);
            let mut buf = Vec::new();
            match file.read_to_end(&mut buf) {
                Ok(0) => {
                    // Write end dropped, success.
                }
                Ok(..) => {
                    tracing::error!(
                        read_from_dummy_pipe = %String::from_utf8_lossy(&buf),
                        "Unexpected error in vfork emulation. \
                        This is a bug, please report it."
                    )
                }
                Err(error) => {
                    tracing::error!(
                        read_from_dummy_pipe_error = %error,
                        "Unexpected error in vfork emulation. \
                        This is a bug, please report it",
                    );
                }
            }
        }
        // fork failed, fallback to vfork.
        Ordering::Less => {
            std::mem::drop(pipe_read);
            std::mem::drop(pipe_write);
            tracing::error!(
                error = %Errno::from_raw(fork_result),
                "Failed to fork the current process for vfork emulation. \
                Letting the vfork happen. This might cause unforeseen issues.",
            );
            return unsafe { FN_VFORK() };
        }
    }

    fork_result
}

/// No need to guard because we call another detour which will do the guard for us.
///
/// ## Hook
///
/// One of the many [`libc::close`]-ish functions.
#[hook_fn]
pub(crate) unsafe extern "C" fn close_nocancel_detour(fd: c_int) -> c_int {
    unsafe { close_detour(fd) }
}

#[hook_fn]
pub(crate) unsafe extern "C" fn __close_nocancel_detour(fd: c_int) -> c_int {
    unsafe { close_detour(fd) }
}

#[hook_fn]
pub(crate) unsafe extern "C" fn __close_detour(fd: c_int) -> c_int {
    unsafe { close_detour(fd) }
}

/// ## Hook
///
/// Needed for libuv that calls the syscall directly.
/// <https://github.dev/libuv/libuv/blob/7b84d5b0ecb737b4cc30ce63eade690d994e00a6/src/unix/core.c#L557-L558>
#[cfg(target_os = "linux")]
#[hook_guard_fn]
pub(crate) unsafe extern "C" fn uv_fs_close_detour(
    a: usize,
    b: usize,
    fd: c_int,
    c: usize,
) -> c_int {
    unsafe {
        // `close_layer_fd` goes first, for the same fd-reuse reason as in `close_detour`. An async
        // `uv_fs_close` closes the fd later on a libuv worker thread or through io_uring, so by the
        // time `FN_UV_FS_CLOSE` returns, the number may already belong to a new remote file.
        //
        // Unlike `close_detour`, the remote close result is dropped. libuv reports errors as a
        // negated errno (`UV_EPERM` is `-1`), not as `-1` with `errno` set. An async
        // `uv_fs_close` returns 0 once the request is queued, and its result reaches the callback
        // through `req->result`, which this hook can't reach. Callers such as Node complete and
        // free the request when `uv_fs_close` returns an error, so returning one for a queued
        // request makes the callback run on a freed request later.
        let _ = close_layer_fd(fd);
        FN_UV_FS_CLOSE(a, b, fd, c)
    }
}

/// ## Hook
///
/// Some libraries make syscalls by hand through libc's generic `syscall` instead of calling the
/// libc export, so the named hooks never see them and the layer's placeholder fds reach the
/// kernel. Handled here:
///
/// - `SYS_statx` / `statx` (COR-2032): libuv stats paths and fds this way, so it builds against
///   libcs without a `statx` wrapper. Unhooked, remote paths fail with `ENOENT` and remote fds
///   describe the placeholder.
///   <https://github.com/nodejs/node/blob/80dc632040e6bada37aac1220dde9c79581c9c22/deps/uv/src/unix/linux.c#L396-L412>
/// - `SYS_close` / `close` (COR-2032): libuv closes fds this way, to skip the cancellation point
///   in [`libc::close`]. Unhooked, a closed fd stays in [`OPEN_FILES`], so the next local file
///   that reuses its number reads the remote file.
///   <https://github.com/nodejs/node/blob/80dc632040e6bada37aac1220dde9c79581c9c22/deps/uv/src/unix/core.c#L618-L619>
///
/// Every other syscall goes straight to the original, before taking a [`DetourGuard`]: Rust's std
/// and tokio call `syscall` for futexes, including inside the layer.
#[cfg(target_os = "linux")]
#[hook_fn]
pub(crate) unsafe extern "C" fn syscall_detour(number: c_long, mut args: ...) -> c_long {
    unsafe {
        // The kernel takes at most six arguments. Like glibc's own `syscall`, read all six: the
        // ones a caller didn't pass are never used by the kernel.
        let a1: c_long = args.next_arg();
        let a2: c_long = args.next_arg();
        let a3: c_long = args.next_arg();
        let a4: c_long = args.next_arg();
        let a5: c_long = args.next_arg();
        let a6: c_long = args.next_arg();

        match number {
            libc::SYS_close => {
                // `close_layer_fd` first, then the real close.
                let guard = DetourGuard::new();
                let layer_result = guard.as_ref().map(|_| close_layer_fd(a1 as c_int));
                let real_result = FN_SYSCALL(number, a1, a2, a3, a4, a5, a6);
                if real_result == 0
                    && let Some(Err(hook_err)) = layer_result
                {
                    hook_err.into()
                } else {
                    real_result
                }
            }
            libc::SYS_statx if setup().fs_config().is_active() => {
                let guard = DetourGuard::new();
                if guard.is_none() {
                    return FN_SYSCALL(number, a1, a2, a3, a4, a5, a6);
                }

                let path_name = a2 as *const c_char;
                file::ops::statx_logic(
                    a1 as RawFd,
                    path_name,
                    a3 as c_int,
                    a4 as c_int,
                    a5 as *mut statx,
                )
                .map(c_long::from)
                .unwrap_or_bypass_with(|bypass| {
                    let path_name = file::hooks::update_ptr_from_bypass(path_name, &bypass);
                    FN_SYSCALL(number, a1, path_name as c_long, a3, a4, a5, a6)
                })
            }
            _ => FN_SYSCALL(number, a1, a2, a3, a4, a5, a6),
        }
    }
}

/// Returns `(dlpi_name, dlpi_addr)` for every currently mapped ELF module via `dl_iterate_phdr`.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
fn loaded_module_bases() -> HashSet<(String, usize)> {
    unsafe extern "C" fn cb(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        data: *mut c_void,
    ) -> libc::c_int {
        let (info, set) = unsafe { (&*info, &mut *data.cast::<HashSet<(String, usize)>>()) };
        if !info.dlpi_name.is_null() {
            let name = unsafe { std::ffi::CStr::from_ptr(info.dlpi_name) }
                .to_string_lossy()
                .into_owned();
            set.insert((name, info.dlpi_addr as usize));
        }
        0
    }

    let mut set: HashSet<(String, usize)> = HashSet::new();
    // SAFETY: `set` lives for the duration of `dl_iterate_phdr`.
    unsafe {
        libc::dl_iterate_phdr(Some(cb), (&mut set as *mut HashSet<_>).cast::<c_void>());
    }
    set
}

/// ## Hook
///
/// Detect if `dlopen()` loaded go dynamic library. If so, enable go specific hooks.
#[cfg(all(
    any(target_arch = "x86_64", target_arch = "aarch64"),
    target_os = "linux"
))]
#[hook_fn]
pub(crate) unsafe extern "C" fn dlopen_detour(
    raw_path: *const c_char,
    mode: c_int,
) -> *const c_void {
    static HOOKED_DLOPEN_MODULES: std::sync::LazyLock<std::sync::Mutex<HashSet<(String, usize)>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(HashSet::new()));

    let filename = if raw_path.is_null() {
        None
    } else {
        let path_str = unsafe { std::ffi::CStr::from_ptr(raw_path) }
            .to_string_lossy()
            .into_owned();
        std::path::Path::new(&path_str)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    };

    // If the library is not currently mapped before `dlopen`, clear any stale entries for it so a
    // `dlclose` + re-`dlopen` (even at the same handle and load base) re-installs Go hooks.
    if let Some(ref filename) = filename {
        let before = loaded_module_bases();
        let was_loaded = before.iter().any(|(path, _)| {
            std::path::Path::new(path)
                .file_name()
                .is_some_and(|n| n.to_string_lossy() == *filename)
        });
        if !was_loaded && let Ok(mut hooked) = HOOKED_DLOPEN_MODULES.lock() {
            hooked.retain(|(path, _)| {
                std::path::Path::new(path)
                    .file_name()
                    .is_none_or(|n| n.to_string_lossy() != *filename)
            });
        }
    }

    let handle = unsafe { FN_DLOPEN(raw_path, mode) };
    let Some(filename) = filename else {
        return handle;
    };
    if handle.is_null() {
        return handle;
    }
    let _guard = DetourGuard::new();

    let Ok(mut hooked) = HOOKED_DLOPEN_MODULES.lock() else {
        return handle;
    };

    // Prune unloaded modules so reused `dlopen` handles never skip hooking a new library.
    let live = loaded_module_bases();
    hooked.retain(|entry| live.contains(entry));

    let mut newly_loaded = false;
    for entry in &live {
        if std::path::Path::new(&entry.0)
            .file_name()
            .is_some_and(|n| n.to_string_lossy() == filename)
            && hooked.insert(entry.clone())
        {
            newly_loaded = true;
        }
    }
    if !newly_loaded {
        return handle;
    }

    let mut hook_manager =
        HookManager::new(setup().experimental().native_hooks.unwrap_or_default());
    let go_asmcgocall = setup().experimental().go_asmcgocall.unwrap_or_default();
    go::enable_hooks_in_loaded_module(&mut hook_manager, filename, go_asmcgocall);
    if let Err(err) = hook_manager.commit() {
        tracing::error!(?err, "failed to commit dlopen Go hooks");
    }

    handle
}
