//! Windows process execution with mirrord layer injection.

use std::{
    io::Write,
    net::SocketAddr,
    ops::Deref,
    os::windows::io::BorrowedHandle,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

use base64::prelude::*;
use mirrord_config::{
    LayerConfig, MIRRORD_FS_PREFETCH_DIR, MIRRORD_LAYER_CRASH_MONITOR_ADDR,
    MIRRORD_LAYER_CRASH_REPORTING, MIRRORD_LAYER_FULL_MEMORY_DUMP, MIRRORD_LAYER_INTPROXY_ADDR,
    MIRRORD_LAYER_TARGET_CONTAINER_PORTS, MIRRORD_LAYER_WAIT_FOR_DEBUGGER,
};
use mirrord_progress::messages::SESSION_READY_MESSAGE;
use mirrord_str_win::string_to_u16_buffer;
use mirrord_utils_win::{
    diagnostics::monitor::{InitReport, LateHandover},
    layer_log::{
        self, LaunchId, LaunchIdentity, MIRRORD_LAYER_LAUNCH_ID, MIRRORD_LAYER_SESSION_ID,
    },
    process::process_image_path,
};
use stork::{BorrowedTarget, LoadTiming, LoaderState};
use winapi::{
    shared::{
        minwindef::{BOOL, DWORD, LPVOID},
        ntdef::{HANDLE, LPCWSTR, LPWSTR},
        ntstatus::{
            STATUS_DLL_INIT_FAILED, STATUS_DLL_NOT_FOUND, STATUS_ENTRYPOINT_NOT_FOUND,
            STATUS_INVALID_IMAGE_FORMAT, STATUS_INVALID_IMAGE_HASH, STATUS_ORDINAL_NOT_FOUND,
        },
    },
    um::{
        debugapi::CheckRemoteDebuggerPresent,
        handleapi::{CloseHandle, SetHandleInformation},
        jobapi2::{AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject},
        minwinbase::LPSECURITY_ATTRIBUTES,
        processenv::GetStdHandle,
        processthreadsapi::{
            CreateProcessW, GetExitCodeProcess, LPPROCESS_INFORMATION, LPSTARTUPINFOW,
            PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess,
        },
        synchapi::WaitForSingleObject,
        winbase::{
            CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, HANDLE_FLAG_INHERIT, INFINITE,
            STARTF_USESTDHANDLES, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            WAIT_OBJECT_0,
        },
        winnt::{
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, PHANDLE,
        },
    },
};

use super::{
    environment::WindowsEnv,
    injection::{InjectionMethod, MIRRORD_INJECTION_METHOD_ENV},
    skip,
    sync::{InitWaitOutcome, ParentInitEvents},
};
use crate::{
    error::{LayerError, LayerResult, windows::WindowsError},
    logging::MIRRORD_LAYER_LOG_PATH,
    process::hold::{self, Gate, HeldProcess, HoldOutcome},
    proxy_connection::PROXY_CONNECTION,
    setup::setup,
    socket::{SOCKETS, sockets::SHARED_SOCKETS_ENV_VAR},
};

pub mod debug;

pub use debug::{
    debugger_wait_names_a_program, debugger_wait_targets, format_debugger_config,
    get_current_process_name, is_debugger_wait_enabled, should_wait_for_debugger,
};

pub const MIRRORD_AGENT_ADDR_ENV: &str = "MIRRORD_AGENT_ADDR";
pub const MIRRORD_LAYER_ID_ENV: &str = "MIRRORD_LAYER_ID";
pub const MIRRORD_LAYER_FILE_ENV: &str = "MIRRORD_LAYER_FILE";

// Windows-specific child process inheritance environment variables
pub const MIRRORD_LAYER_CHILD_PROCESS_PARENT_PID: &str = "MIRRORD_LAYER_CHILD_PROCESS_PARENT_PID";
pub const MIRRORD_LAYER_CHILD_PROCESS_LAYER_ID: &str = "MIRRORD_LAYER_CHILD_PROCESS_LAYER_ID";
pub const MIRRORD_LAYER_CHILD_PROCESS_PROXY_ADDR: &str = "MIRRORD_LAYER_CHILD_PROCESS_PROXY_ADDR";

/// How long a launcher waits for the layer to report ready. Short under test, so the timeout
/// outcomes can be exercised.
#[cfg(not(test))]
const LAYER_INIT_TIMEOUT_MS: u32 = 30_000;
#[cfg(test)]
const LAYER_INIT_TIMEOUT_MS: u32 = 1_500;

/// How long a failed resume waits to see whether the process is ending anyway.
const EXIT_GRACE_MS: u32 = 1_000;

/// Pairs each `NTSTATUS` with its own name, as an exit code, so neither the value nor the name is
/// written by hand. `GetExitCodeProcess` reports the status's bits as a `u32`.
macro_rules! named_statuses {
    ($($status:ident),* $(,)?) => {
        &[$(($status as u32, stringify!($status))),*]
    };
}

/// Exit codes the Windows loader ends a process with when it cannot finish loading it, by name.
///
/// A heuristic, not a proof: a program may exit with one of these on its own, and the loader can
/// fail for a module that has nothing to do with mirrord. Seen while the layer is loading, it is
/// still the likeliest sign that Windows refused the layer or one of the modules it needs.
const LOADER_STATUSES: &[(u32, &str)] = named_statuses![
    STATUS_INVALID_IMAGE_FORMAT,
    STATUS_DLL_NOT_FOUND,
    STATUS_ORDINAL_NOT_FOUND,
    STATUS_ENTRYPOINT_NOT_FOUND,
    STATUS_DLL_INIT_FAILED,
    STATUS_INVALID_IMAGE_HASH,
];

/// The name of a loader exit code. See [`LOADER_STATUSES`].
fn loader_status_name(exit_code: u32) -> Option<&'static str> {
    LOADER_STATUSES
        .iter()
        .find(|(code, _)| *code == exit_code)
        .map(|(_, name)| *name)
}

/// Whether a resume that found `previous` suspensions on the primary thread lifted only the
/// launcher's own, so the rest belong to the attached debugger.
///
/// One is the launcher's alone. More are expected only while a debugger is attached: Windows
/// suspends the primary thread of a process a debugger attaches to, until the debugger handles
/// the attach's first event.
///
/// `debugger_attached` is asked only then. Zero (the thread was already running) and `u32::MAX`
/// (the resume failed) are never the launcher's.
fn resumed_only_ours(previous: u32, debugger_attached: impl FnOnce() -> bool) -> bool {
    match previous {
        1 => true,
        0 | u32::MAX => false,
        _ => debugger_attached(),
    }
}

/// The injector for `method`.
///
/// A layer that waits for a debugger does so inside `DllMain`, which holds a load-library
/// injection's remote thread for as long as attaching takes. Its injector waits for that thread
/// without a limit; every other one keeps stork's default bound.
fn injector_for(method: InjectionMethod, debugger_wait: bool) -> stork::Injector {
    let injector = method.injector();
    if debugger_wait {
        injector.with_remote_wait(None)
    } else {
        injector
    }
}

/// Where a launcher reports a child's startup problems, read from the environment it gave the
/// child rather than from its own: `mirrord exec` and `pitm` keep the monitor's address and the
/// log directory only there.
#[derive(Debug, Default)]
struct StartupReporting {
    /// The child's session crash monitor.
    monitor: Option<SocketAddr>,
    /// The directory the child's layer writes its log to.
    log_dir: Option<String>,
    /// The session and launch the child's layer names its log after.
    identity: LaunchIdentity,
}

impl StartupReporting {
    fn from_environment(environment: &WindowsEnv) -> Self {
        Self {
            monitor: environment
                .get(MIRRORD_LAYER_CRASH_MONITOR_ADDR)
                .and_then(|address| address.parse().ok()),
            log_dir: environment
                .get(MIRRORD_LAYER_LOG_PATH)
                .filter(|directory| !directory.is_empty())
                .map(str::to_owned),
            identity: LaunchIdentity::from_values(
                environment.get(MIRRORD_LAYER_SESSION_ID),
                environment.get(MIRRORD_LAYER_LAUNCH_ID),
            ),
        }
    }

    /// One sentence that tells the reader where the child's layer log is.
    fn log_hint(&self) -> String {
        let directory = self.log_dir.clone().unwrap_or_else(|| {
            layer_log::unsessioned_directory()
                .to_string_lossy()
                .into_owned()
        });
        match self.identity.launch {
            Some(launch) => {
                format!("Its layer log is in {directory}, the file whose name ends in _l{launch}.")
            }
            None => format!("Its layer log is in {directory}."),
        }
    }
}

/// Everything [`LayerManagedProcess::inject_and_resume`] needs besides the process.
struct LaunchPlan<'a> {
    /// The layer to load.
    dll_path: &'a str,
    /// How to load it.
    injection_method: InjectionMethod,
    /// Whether the creator asked for `CREATE_SUSPENDED` itself. Its one suspension is then left
    /// in place, and the process is resumed by the creator, not here.
    caller_suspended: bool,
    /// What to do with a process mirrord could not set up.
    on_layer_failure: LayerFailurePolicy,
    /// Where startup problems are reported.
    reporting: StartupReporting,
    /// Whether the child's layer waits for a debugger, so its startup has no time bound.
    debugger_wait: bool,
    /// Where the hold is announced, when the program is held at its entry point once its layer
    /// is ready, until an IDE releases it. See [`hold::hold`].
    debug_hold: Option<DebugHold<'a>>,
}

/// A program held for a debugger at its entry point: where its hold is announced, and what the
/// announcement says about it that only its creator knows.
pub struct DebugHold<'a> {
    /// Where the IDE reads the hold's lines: `mirrord exec`'s stdout.
    pub announce_to: &'a mut dyn Write,
    /// The command line the program is created with.
    pub command_line: String,
}

/// Variables Windows itself needs in every process: without `SystemRoot`, Winsock cannot start,
/// so the child's layer could not reach the internal proxy.
const SYSTEM_VARIABLES: &[&str] = &["SystemRoot", "windir"];

/// Environment variables that should be explicitly forwarded from parent to child process
///
/// A creator that passes its own environment block gets these added to it when the block leaves
/// them out, so they include everything the layer's setup reads: without the internal proxy
/// address, the child's layer fails to start. A value the block already has wins: under
/// `mirrord exec` that block is the session's composed environment, whose log directory, monitor
/// address and proxy address are fresher than the ones in the CLI's own environment.
///
/// Never the debug hold's variables: only the program `mirrord exec` starts is held, so no child
/// may get them. The Unix layer removes `MIRRORD_LAYER_DEBUG_HOLD`, and `MIRRORD_LAYER_READY`, for
/// the same reason.
const FORWARDED_ENV_VARS: &[&str] = &[
    MIRRORD_LAYER_INTPROXY_ADDR,
    MIRRORD_LAYER_TARGET_CONTAINER_PORTS,
    MIRRORD_FS_PREFETCH_DIR,
    MIRRORD_AGENT_ADDR_ENV,
    MIRRORD_LAYER_ID_ENV,
    MIRRORD_LAYER_FILE_ENV,
    MIRRORD_LAYER_LOG_PATH,
    MIRRORD_LAYER_SESSION_ID,
    MIRRORD_LAYER_FULL_MEMORY_DUMP,
    MIRRORD_LAYER_CRASH_MONITOR_ADDR,
    MIRRORD_LAYER_CRASH_REPORTING,
    "MIRRORD_LOG",
    "RUST_BACKTRACE",
];

/// Function signature for CreateProcessInternalW Windows API call.
pub type CreateProcessInternalWType = unsafe extern "system" fn(
    user_token: HANDLE,
    application_name: LPCWSTR,
    command_line: LPWSTR,
    process_attributes: LPSECURITY_ATTRIBUTES,
    thread_attributes: LPSECURITY_ATTRIBUTES,
    inherit_handles: BOOL,
    creation_flags: DWORD,
    environment: LPVOID,
    current_directory: LPCWSTR,
    startup_info: LPSTARTUPINFOW,
    process_information: LPPROCESS_INFORMATION,
    restricted_user_token: PHANDLE,
) -> BOOL;

/// What a launcher does with a process it created but could not set mirrord up in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerFailurePolicy {
    /// End the process and return the error.
    ///
    /// For `mirrord exec`: a program without mirrord is not what the user asked for, and nothing
    /// retries the launch.
    Terminate,
    /// Keep the process, without mirrord, and report the failure to the crash monitor.
    ///
    /// For the `CreateProcess` hook: its caller asked for a process and gets one. Answering with a
    /// failure would invite the caller, or the hook's own fallback, to create it again and run its
    /// side effects twice.
    RunWithoutMirrord,
}

/// A failed launch, and whether it got as far as creating the process.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct LaunchError {
    /// What failed. Displayed as the whole message, and not also exposed as a source, so an
    /// error chain does not print it twice.
    pub error: LayerError,
    /// Whether the process had been created. Once it had, it must not be created again; the
    /// process itself is ended when the [`LayerManagedProcess`] holding it drops.
    pub created: bool,
}

pub struct LayerManagedProcess {
    process_info: PROCESS_INFORMATION,
    released: bool,
    terminate_on_drop: bool,
    /// Job object the child is bound to when the caller asked to kill children on
    /// exit (`kill_children_on_exit`). `None` otherwise.
    ///
    /// Holding this handle open ties the child's lifetime to ours: when this process
    /// dies for *any* reason — clean exit, `TerminateProcess`, or a crash — the OS
    /// closes our handles, and the job's `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` limit
    /// then kills the whole child tree.
    ///
    /// `terminate_on_drop` alone can't guarantee this: it fires from `Drop`, which
    /// never runs when the OS kills us abruptly (exactly how IntelliJ/Gradle stop a
    /// run), leaving the layer-loaded child
    /// orphaned — and an orphaned child keeps the agent alive, which surfaces later
    /// as "dirty iptables".
    job: Option<HANDLE>,
}

impl LayerManagedProcess {
    /// Ensure a handle is inheritable for child processes
    fn ensure_handle_inheritable(handle: HANDLE) -> LayerResult<HANDLE> {
        if handle.is_null() {
            return Ok(handle); // Invalid handles can't be made inheritable
        }

        unsafe {
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                // If SetHandleInformation fails, log a warning but continue
                // Some handles (like console handles) might already be inheritable
                tracing::warn!(
                    "Failed to set handle inheritance: {}",
                    WindowsError::last_error()
                );
            }
        }
        Ok(handle)
    }

    /// Add mirrord-specific environment variables to caller's environment.
    ///
    /// # Arguments
    ///
    /// * `parent` - the launching process's environment, where the forwarded variables come from.
    /// * `env_vars` - the environment the child is created with.
    fn add_mirrord_env_vars(parent: &WindowsEnv, env_vars: &mut WindowsEnv) {
        // Forward the configured variables the child's environment does not already set.
        for &env_var in FORWARDED_ENV_VARS {
            if env_vars.get(env_var).is_some() {
                continue;
            }
            if let Some(value) = parent.get(env_var) {
                env_vars.set(env_var, value.to_owned());
            } else {
                tracing::debug!("No {} found in the parent environment", env_var);
            }
        }

        // Encode and forward current socket state to child process (like Unix prepare_execve_envp)
        let encoded_sockets = match SOCKETS.lock() {
            Ok(lock) => {
                let shared_sockets = lock
                    .iter()
                    .map(|(key, value)| (*key, value))
                    .collect::<Vec<_>>();
                let socket_count = shared_sockets.len();
                let encoded = bincode::encode_to_vec(shared_sockets, bincode::config::standard())
                    .map(|bytes| BASE64_URL_SAFE.encode(bytes));
                drop(lock);

                match encoded {
                    Ok(encoded_sockets) => Some((encoded_sockets, socket_count)),
                    Err(error) => {
                        tracing::warn!("Failed to encode shared sockets: {}", error);
                        None
                    }
                }
            }
            Err(error) => {
                tracing::warn!("Failed to lock shared sockets: {}", error);
                None
            }
        };

        if let Some((encoded_sockets, socket_count)) = encoded_sockets {
            tracing::debug!(
                "Encoded and forwarding {} shared sockets to child process: {}",
                socket_count,
                encoded_sockets
            );
            env_vars.set(SHARED_SOCKETS_ENV_VAR, encoded_sockets);
        } else if let Some(existing_sockets) = parent.get(SHARED_SOCKETS_ENV_VAR) {
            tracing::debug!(
                "Fallback: forwarding existing shared sockets: {}",
                existing_sockets
            );
            env_vars.set(SHARED_SOCKETS_ENV_VAR, existing_sockets.to_owned());
        }

        // Add resolved config for child process inheritance
        // Only add if not already present in the environment we're building
        if env_vars.get(LayerConfig::RESOLVED_CONFIG_ENV).is_none() {
            // First try to get from current environment variable, then fallback to encoding current
            // config
            if let Some(resolved_config) = parent.get(LayerConfig::RESOLVED_CONFIG_ENV) {
                env_vars.set(LayerConfig::RESOLVED_CONFIG_ENV, resolved_config.to_owned());
            } else {
                // Fallback: try to encode current config if layer setup is available
                // Use a safe approach that doesn't panic if setup isn't initialized
                match std::panic::catch_unwind(|| setup().layer_config().encode()) {
                    Ok(Ok(encoded_config)) => {
                        env_vars.set(LayerConfig::RESOLVED_CONFIG_ENV, encoded_config);
                        tracing::debug!(
                            "Fallback: encoded current config for child process inheritance"
                        );
                    }
                    Ok(Err(encode_error)) => {
                        tracing::warn!(
                            "Could not encode current config for child process: {}",
                            encode_error
                        );
                    }
                    Err(_) => {
                        tracing::error!(
                            "Layer setup not available yet, cannot provide fallback config to child process"
                        );
                    }
                }
            }
        }

        // Add Windows-specific child process inheritance variables if proxy connection exists
        #[allow(static_mut_refs)]
        unsafe {
            if let Some(proxy_conn) = PROXY_CONNECTION.get() {
                // Pass current process ID as parent PID for child
                env_vars.set(
                    MIRRORD_LAYER_CHILD_PROCESS_PARENT_PID,
                    std::process::id().to_string(),
                );

                // Pass current layer ID for child inheritance
                env_vars.set(
                    MIRRORD_LAYER_CHILD_PROCESS_LAYER_ID,
                    proxy_conn.layer_id().0.to_string(),
                );

                // Pass proxy address for child connection
                env_vars.set(
                    MIRRORD_LAYER_CHILD_PROCESS_PROXY_ADDR,
                    proxy_conn.proxy_addr().to_string(),
                );
            }
        }
    }

    /// Creates an anonymous job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and
    /// assigns `process` to it, returning the job handle.
    ///
    /// While the returned handle is held open the job's processes run; when the last
    /// handle to the job closes — including when *this* process dies and the OS
    /// reclaims its handles — the OS terminates every process still in the job. Assign
    /// the child while it is suspended so it is bound before it can spawn descendants.
    fn assign_to_kill_on_close_job(process: HANDLE) -> Result<HANDLE, WindowsError> {
        unsafe {
            let job = CreateJobObjectW(ptr::null_mut(), ptr::null());
            if job.is_null() {
                return Err(WindowsError::last_error());
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &mut info as *mut _ as LPVOID,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as DWORD,
            ) == 0
            {
                let error = WindowsError::last_error();
                CloseHandle(job);
                return Err(error);
            }

            if AssignProcessToJobObject(job, process) == 0 {
                let error = WindowsError::last_error();
                CloseHandle(job);
                return Err(error);
            }

            Ok(job)
        }
    }

    /// Execute process with layer injection for CLI context, returning managed process.
    ///
    /// A process mirrord cannot load its layer into is ended and reported as an error (see
    /// [`LayerFailurePolicy::Terminate`]): the user asked for this program under mirrord, and
    /// nothing retries it.
    ///
    /// `progress` succeeds before the program's primary thread first runs, so a caller that shares
    /// its console with the program can end its own output there. A layer that loads on resume
    /// comes up after that, and succeeds it a second time, with `Ready!`.
    ///
    /// `hold_for_debugger` makes this launcher hold the program: it keeps the program suspended
    /// once its layer is ready, until an IDE releases it (see [`hold::hold`]), and announces the
    /// hold on stdout. The program's layer takes no part in it.
    #[allow(clippy::too_many_arguments)]
    pub fn execute<P>(
        application_name: Option<String>,
        command_line: String,
        current_directory: Option<String>,
        env_vars: WindowsEnv,
        injection_method: InjectionMethod,
        kill_children_on_exit: bool,
        hold_for_debugger: bool,
        progress: Option<P>,
    ) -> LayerResult<Self>
    where
        P: mirrord_progress::Progress,
    {
        // For CLI context, create default parameters and use execute_with_closure
        let default_creation_flags = 0;
        // The CLI hands the child its own console handles, so the program's output reaches the
        // user's terminal.
        let mut default_startup_info = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: Self::ensure_handle_inheritable(unsafe { GetStdHandle(STD_INPUT_HANDLE) })?,
            hStdOutput: Self::ensure_handle_inheritable(unsafe {
                GetStdHandle(STD_OUTPUT_HANDLE)
            })?,
            hStdError: Self::ensure_handle_inheritable(unsafe { GetStdHandle(STD_ERROR_HANDLE) })?,
            ..unsafe { std::mem::zeroed() }
        };

        let create_process_fn = |creation_flags, environment, startup_info: &mut STARTUPINFOW| unsafe {
            // Convert strings to wide character format for Windows API
            let app_name_wide = if let Some(ref name) = application_name {
                string_to_u16_buffer(name)
            } else {
                vec![0]
            };
            let mut command_line_wide = string_to_u16_buffer(&command_line);
            let current_dir_wide = if let Some(ref dir) = current_directory {
                string_to_u16_buffer(dir)
            } else {
                vec![0]
            };

            let mut process_info: PROCESS_INFORMATION = std::mem::zeroed();

            let success = CreateProcessW(
                if application_name.is_some() {
                    app_name_wide.as_ptr()
                } else {
                    ptr::null()
                },
                command_line_wide.as_mut_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                // Enable handle inheritance so child can inherit console handles
                true.into(),
                creation_flags,
                environment,
                if current_directory.is_some() {
                    current_dir_wide.as_ptr()
                } else {
                    ptr::null()
                },
                startup_info,
                &mut process_info,
            );

            if success != 0 {
                Ok(process_info)
            } else {
                Err(LayerError::WindowsProcessCreation(
                    WindowsError::last_error(),
                ))
            }
        };

        // Only `mirrord exec` holds a program, never a hook inside the layer, so this stdout is
        // the CLI's.
        #[allow(clippy::disallowed_methods)]
        let mut stdout = std::io::stdout();
        let debug_hold = hold_for_debugger.then(|| DebugHold {
            announce_to: &mut stdout,
            command_line: command_line.clone(),
        });

        Self::execute_with_closure(
            &WindowsEnv::inherited(),
            Some(env_vars),
            injection_method,
            default_creation_flags,
            &mut default_startup_info,
            create_process_fn,
            kill_children_on_exit,
            LayerFailurePolicy::Terminate,
            debug_hold,
            progress,
        )
        .map_err(|launch| launch.error)
    }

    /// Execute process with layer injection using a closure for the original function call.
    /// This method is optimized for hook contexts where all original parameters are available.
    ///
    /// The caller's `STARTUPINFO` reaches `create_process_fn` untouched, standard handles
    /// included. A caller that asked for `CREATE_SUSPENDED` gets its child back suspended, with
    /// exactly the one suspension it asked for.
    ///
    /// # Errors
    ///
    /// A [`LaunchError`] says whether the process had been created. Once it had, it must not be
    /// created again: it may already have run, and its side effects would run twice.
    ///
    /// # Arguments
    ///
    /// * `parent` - the launching process's environment. The layer file and the variables Windows
    ///   needs come from it when `caller_env_vars` lacks them, and mirrord's own settings always
    ///   do.
    /// * `caller_env_vars` - the environment the creator asked for. `None` inherits `parent`; an
    ///   empty one asks for no variables at all, which is a different request.
    /// * `injection_method` - how the layer is loaded. The child's environment carries it on, so
    ///   its own descendants are loaded the same way.
    /// * `debug_hold` - where to announce the hold, to keep the program suspended once its layer
    ///   is ready, until an IDE releases it (see [`hold::hold`]). The layer is then loaded with
    ///   load-library whatever `injection_method` says, so it finishes starting, and connects to
    ///   the internal proxy, before the hold begins. Descendants still get `injection_method`.
    ///   - A held program is bound to a kill-on-close job, so it never outlives this process
    ///     while held. The launch fails when that binding fails.
    ///   - A creator that asked for `CREATE_SUSPENDED` cannot also hold: resuming is its call.
    ///   - Neither can a program whose layer waits for a debugger
    ///     (`MIRRORD_LAYER_WAIT_FOR_DEBUGGER`): that layer waits for the debugger before
    ///     reporting ready, and the IDE attaches only once the hold is announced.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_closure<F, P>(
        parent: &WindowsEnv,
        caller_env_vars: Option<WindowsEnv>,
        injection_method: InjectionMethod,
        caller_creation_flags: DWORD,
        caller_startup_info: &mut STARTUPINFOW,
        create_process_fn: F,
        kill_children_on_exit: bool,
        on_layer_failure: LayerFailurePolicy,
        debug_hold: Option<DebugHold<'_>>,
        progress: Option<P>,
    ) -> Result<Self, LaunchError>
    where
        F: FnOnce(DWORD, LPVOID, &mut STARTUPINFOW) -> LayerResult<PROCESS_INFORMATION>,
        P: mirrord_progress::Progress,
    {
        let not_created = |error| LaunchError {
            error,
            created: false,
        };
        let caller_suspended = caller_creation_flags & CREATE_SUSPENDED != 0;
        if debug_hold.is_some() && caller_suspended {
            return Err(not_created(LayerError::DebugHoldCallerSuspended));
        }
        let dll_path = caller_env_vars
            .as_ref()
            .and_then(|environment| environment.get(MIRRORD_LAYER_FILE_ENV))
            .or_else(|| parent.get(MIRRORD_LAYER_FILE_ENV))
            .map(str::to_owned)
            .ok_or(LayerError::VarError(std::env::VarError::NotPresent))
            .map_err(not_created)?;
        if !std::path::Path::new(&dll_path).exists() {
            return Err(not_created(LayerError::DllInjection(format!(
                "DLL file not found: {}",
                dll_path
            ))));
        }

        // An explicit environment is the creator's choice, apart from the variables Windows cannot
        // run without, which come from the parent when the creator left them out. Either way the
        // child gets mirrord's variables on top.
        let mut environment = match caller_env_vars {
            Some(mut environment) => {
                for &name in SYSTEM_VARIABLES {
                    if environment.get(name).is_none()
                        && let Some(value) = parent.get(name)
                    {
                        environment.set(name, value.to_owned());
                    }
                }
                environment
            }
            None => parent.clone(),
        };
        Self::add_mirrord_env_vars(parent, &mut environment);
        environment.set(MIRRORD_INJECTION_METHOD_ENV, injection_method.to_string());
        // A fresh one for every creation, whatever the parent's environment held: it names this
        // one process's layer log, and identifies this launch in what is reported about it.
        environment.set(MIRRORD_LAYER_LAUNCH_ID, LaunchId::generate().to_string());
        let mut env_storage = environment.to_block();
        let environment_ptr = env_storage.as_mut_ptr() as LPVOID;
        let reporting = StartupReporting::from_environment(&environment);
        let skip_processes = skip::skip_processes_for(&environment);
        let debugger_setting = environment
            .get(MIRRORD_LAYER_WAIT_FOR_DEBUGGER)
            .map(str::to_owned);

        // Calculate final creation flags (original + environment + suspended)
        let creation_flags = caller_creation_flags | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED;

        // Call the original function with processed parameters
        let process_info = create_process_fn(creation_flags, environment_ptr, caller_startup_info)
            .map_err(not_created)?;

        // Take ownership immediately so every later error path terminates the suspended process
        // and closes both process handles.
        let mut managed_process = Self {
            process_info,
            released: false,
            terminate_on_drop: true,
            job: None,
        };

        // Bind the child's lifetime to ours while it is still suspended, so an abrupt
        // kill of this process can't orphan it (see [`LayerManagedProcess::job`]). Some
        // hosts run mirrord inside a restrictive job that rejects nested assignment; in
        // that case preserve the pre-existing process behavior and fall back to Drop-based
        // cleanup instead of making an otherwise valid launch fail.
        //
        // A held program is the exception: it waits for as long as attaching takes, and a launcher
        // stopped meanwhile (an IDE's Stop, a killed `mirrord up`) would leave it suspended forever.
        let held = debug_hold.is_some();
        if kill_children_on_exit || held {
            match Self::assign_to_kill_on_close_job(managed_process.process_info.hProcess) {
                Ok(job) => managed_process.job = Some(job),
                Err(error) if held => {
                    return Err(LaunchError {
                        error: LayerError::DebugHoldWithoutJob(error),
                        created: true,
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to bind child process to a kill-on-close job");
                }
            }
        }

        // Matched against the image that was actually created, rather than the caller's
        // arguments: the application name may be missing, and the command line names the program
        // the way a search of `PATH` resolves it.
        if let Some(image) =
            mirrord_utils_win::process::process_image_name(managed_process.process_handle())
            && skip::is_skipped(&skip_processes, &image)
        {
            tracing::info!(
                child_pid = process_info.dwProcessId,
                image,
                ?skip_processes,
                "skip_processes names this program, so it runs without mirrord"
            );
            if held {
                tracing::warn!(
                    image,
                    "a program skipped by skip_processes is not held for a debugger"
                );
            }
            if let Some(mut progress) = progress {
                progress.success(Some("process skipped, running without mirrord"));
            }
            if !caller_suspended {
                managed_process
                    .resume_main_thread()
                    .map_err(|error| LaunchError {
                        error,
                        created: true,
                    })?;
            }
            return Ok(managed_process);
        }

        // Matched against the image that was actually created, the way the child's layer matches
        // it, so both sides agree on whether the layer waits. That is also why a hold that
        // conflicts with it is refused only here, before anything is loaded into the program.
        // Read through the handle `CreateProcess` returned, which can always query the process.
        let image_stem = || {
            mirrord_utils_win::process::process_image_name(managed_process.process_handle()).map(
                |image| {
                    Path::new(&image)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or(image)
                },
            )
        };
        let debugger_wait = match debugger_setting {
            Some(setting) => {
                let program = image_stem();
                let waits = debugger_wait_targets(&setting, program.as_deref().unwrap_or_default());
                // An unreadable name may still be the one the setting names, so the layer may
                // wait for a debugger first. A hold can't rule that out.
                let may_wait =
                    waits || (program.is_none() && debugger_wait_names_a_program(&setting));
                if may_wait && held {
                    let program =
                        program.unwrap_or_else(|| format!("process {}", process_info.dwProcessId));
                    return Err(LaunchError {
                        error: LayerError::DebugHoldWithDebuggerWait { setting, program },
                        created: true,
                    });
                }
                waits
            }
            None => false,
        };

        let mut plan = LaunchPlan {
            dll_path: &dll_path,
            injection_method: if held {
                InjectionMethod::LoadLibrary
            } else {
                injection_method
            },
            caller_suspended,
            on_layer_failure,
            reporting,
            debugger_wait,
            // Shortens the writer's object lifetime to the plan's, which `Option` alone won't.
            debug_hold: debug_hold.map(|hold| DebugHold {
                announce_to: hold.announce_to as &mut dyn Write,
                command_line: hold.command_line,
            }),
        };
        managed_process
            .inject_and_resume(&mut plan, progress)
            .map_err(|error| LaunchError {
                error,
                created: true,
            })
    }

    /// Loads the layer into the created, still-suspended process, waits for it where that is
    /// possible, and resumes the process unless its creator asked to keep it suspended.
    ///
    /// Everything here happens after creation, so no failure may lead anyone to create the
    /// process again. What a failure means for the process follows `plan.on_layer_failure`; a
    /// failure it cannot survive (an injection that left the image unsafe to run, a resume that
    /// failed) returns the error under either policy, and dropping `self` ends the process. Every
    /// failure is reported to the session's crash monitor, under either policy, so the session
    /// keeps the files the report points at.
    ///
    /// The primary thread is resumed at most once here, and never when the creator asked for
    /// `CREATE_SUSPENDED`: that one suspension is the creator's to lift.
    fn inject_and_resume<P>(
        self,
        plan: &mut LaunchPlan<'_>,
        mut progress: Option<P>,
    ) -> LayerResult<Self>
    where
        P: mirrord_progress::Progress,
    {
        let child_pid = self.process_info.dwProcessId;
        let method = plan.injection_method;

        // The child is suspended, so we can create the PID-based event before injection.
        let parent_events = match ParentInitEvents::create(child_pid) {
            Ok(parent_events) => parent_events,
            Err(error) => {
                tracing::error!(child_pid, %error, "inject: could not create the readiness events");
                let reason = format!(
                    "mirrord could not create the events its layer reports readiness through \
                     ({error}), so it did not load the layer into this process."
                );
                return self.without_layer(plan, &reason, error);
            }
        };

        // These handles come directly from CREATE_SUSPENDED and remain owned by self.
        let target = BorrowedTarget::new(self.process_handle())?
            .with_main_thread(unsafe {
                BorrowedHandle::borrow_raw(self.process_info.hThread.cast())
            })
            .with_loader_state(LoaderState::NotStarted);
        tracing::debug!(
            child_pid,
            %method,
            caller_suspended = plan.caller_suspended,
            debugger_wait = plan.debugger_wait,
            identity = ?plan.reporting.identity,
            "inject: begin"
        );
        let injector = injector_for(method, plan.debugger_wait);
        // A late layer's report says how long it took, counted from here.
        let loading_started = Instant::now();
        let injected = match unsafe { injector.inject(&target, plan.dll_path) } {
            Ok(injected) => injected,
            Err(error) if error.must_not_resume() => {
                // The image was changed and could not be put back, so no thread of it may run.
                tracing::error!(child_pid, %method, %error, "inject: failed, and the process must not run");
                self.report(
                    plan,
                    InitReport::Failed(format!(
                        "Loading the layer failed in a way that left this process unsafe to run \
                         ({error}), so mirrord ended it before it started."
                    )),
                );
                return Err(error.into());
            }
            Err(error) if error.is_pending() => {
                // The remote load is still running, so the layer may still come up: this is not a
                // process without mirrord, and it must not be loaded a second time.
                tracing::warn!(child_pid, %method, %error, "inject: the layer's load did not finish in time");
                if plan.on_layer_failure == LayerFailurePolicy::RunWithoutMirrord {
                    // Late, not failed: whether it comes up, fails or exits is the monitor's to
                    // see from here on.
                    self.hand_over_late(plan, &parent_events, loading_started.elapsed());
                    self.resume_after_wait(plan, LoadTiming::Immediate)?;
                    return Ok(self);
                }
                let reason = format!(
                    "Loading the layer into this process did not finish in time ({error}). It may \
                     still come up, or the process may stall on its first remote call. {}",
                    plan.reporting.log_hint()
                );
                return self.settle_failure(plan, LoadTiming::Immediate, &reason, error.into());
            }
            Err(error) => {
                tracing::error!(child_pid, %method, %error, "inject: failed");
                let reason = format!(
                    "mirrord could not load its layer into this process with {method} injection \
                     ({error})."
                );
                return self.without_layer(plan, &reason, error.into());
            }
        };

        match injected.timing {
            // The layer loads when the primary thread first runs, and that is the creator's call
            // to make. Nobody waits here, so both events have to live in the child until its
            // `DllMain` opens them. Whether the layer then comes up is in the child's layer log.
            LoadTiming::OnResume if plan.caller_suspended => {
                match parent_events.keep_alive_in_process(self.process_handle()) {
                    Ok(remote) => remote.retain(),
                    Err(error) => tracing::warn!(
                        child_pid,
                        %error,
                        "inject: the readiness events could not be kept alive in the child, so its layer reports to nobody"
                    ),
                }
                tracing::debug!(
                    child_pid,
                    "inject: layer loading queued until the creator resumes the process"
                );
                if let Some(progress) = progress.as_mut() {
                    progress.success(Some("layer loading queued"));
                }
                return Ok(self);
            }
            // The program runs from here on, while its layer comes up, and it shares the
            // launcher's console: progress is done before the program can write to it. The wait
            // below decides how the launch ends, and finishes the task again once it's ready.
            LoadTiming::OnResume => {
                if let Some(progress) = progress.as_mut() {
                    progress.success(Some("layer loading on resume"));
                }
                self.resume_main_thread()?;
            }
            LoadTiming::Immediate => {}
        }

        // A layer that waits for a debugger takes as long as attaching one does.
        let timeout_ms = (!plan.debugger_wait).then_some(LAYER_INIT_TIMEOUT_MS);
        tracing::debug!(child_pid, ?timeout_ms, "wait: begin");

        match parent_events.wait(self.process_handle(), timeout_ms) {
            Ok(InitWaitOutcome::Signaled) => {
                tracing::debug!(child_pid, "wait: signaled");
                // `mirrord up` marks a service ready on this finish, whichever way its layer loaded.
                // It's a finish, not a `print`, even when the task already finished at the
                // handoff: `json` progress drops `print`, so `up` would never see the line.
                if let Some(progress) = progress.as_mut() {
                    progress.success(Some(SESSION_READY_MESSAGE));
                }
            }
            Ok(InitWaitOutcome::Failed) => {
                // Signaled by a layer that gave up, inside `DllMain` (it stays loaded but inert,
                // with no hook enabled) or on its startup worker (the process then ends). The
                // child reports the second kind itself as well; the monitor joins the two.
                tracing::error!(
                    child_pid,
                    %method,
                    "wait: the layer reported that it could not initialize. Its layer log names the cause"
                );
                let reason = format!(
                    "The layer reported that it could not initialize. {}",
                    plan.reporting.log_hint()
                );
                let error = LayerError::ProcessSynchronization(format!(
                    "the mirrord layer failed to initialize in process {child_pid}. {}",
                    plan.reporting.log_hint()
                ));
                return self.settle_failure(plan, injected.timing, &reason, error);
            }
            Ok(InitWaitOutcome::ProcessExited) => {
                // The process is gone either way, so there is nothing to resume and nothing to
                // create again.
                let exit_code = self.exit_code();
                // A program shorter-lived than the layer's async startup never gets to send the
                // signal, and that is ordinary. One whose primary thread never ran (the layer
                // loaded before it, and nothing resumed it yet) did not get to run its program at
                // all, and a loader exit code says the loader gave up.
                if injected.timing != LoadTiming::Immediate
                    && exit_code.and_then(loader_status_name).is_none()
                {
                    tracing::debug!(
                        child_pid,
                        ?exit_code,
                        "wait: the process exited before the layer reported ready"
                    );
                    return Ok(self);
                }
                let exit = exit_code.map_or_else(
                    || "an exit code that could not be read".to_owned(),
                    |code| match loader_status_name(code) {
                        Some(name) => format!("{code:#010x} ({name})"),
                        None => format!("{code:#010x}"),
                    },
                );
                tracing::error!(child_pid, %method, %exit, "wait: the process exited before it could run its program");
                let reason = format!(
                    "This process exited with {exit} before it ran its program, while mirrord's \
                     layer was loading. A loader error usually means Windows refused a module, \
                     the layer or one it depends on (a code-integrity policy, say); otherwise the \
                     layer's startup, another DLL's initializer or an outside kill ended it. {}",
                    plan.reporting.log_hint()
                );
                self.report(plan, InitReport::Failed(reason));
                return match plan.on_layer_failure {
                    LayerFailurePolicy::Terminate => {
                        Err(LayerError::ProcessSynchronization(format!(
                            "process {child_pid} exited with {exit} while the mirrord layer was \
                             loading. {}",
                            plan.reporting.log_hint()
                        )))
                    }
                    LayerFailurePolicy::RunWithoutMirrord => Ok(self),
                };
            }
            Ok(InitWaitOutcome::TimedOut) => {
                // The layer is loaded and its hooks are live; it is only late. Nothing says it
                // failed, so under either policy that is a note, not a crash: no dialog, and the
                // session is not marked as crashed. Under `exec` the launch error says the rest.
                tracing::warn!(
                    child_pid,
                    %method,
                    "wait: the layer did not report ready within {LAYER_INIT_TIMEOUT_MS} ms"
                );
                match plan.on_layer_failure {
                    LayerFailurePolicy::Terminate => {
                        let what = format!(
                            "the layer loaded, but did not report ready within \
                             {LAYER_INIT_TIMEOUT_MS} ms. {}",
                            plan.reporting.log_hint()
                        );
                        self.report(
                            plan,
                            InitReport::SlowStart(format!(
                                "In this process {what} mirrord ended it."
                            )),
                        );
                        return Err(LayerError::ProcessSynchronization(format!(
                            "in process {child_pid} {what}"
                        )));
                    }
                    // The process keeps running, and the monitor sees how its start ends.
                    LayerFailurePolicy::RunWithoutMirrord => {
                        self.hand_over_late(plan, &parent_events, loading_started.elapsed())
                    }
                }
            }
            Err(error) => {
                tracing::error!(child_pid, %method, %error, "wait: waiting for the layer failed");
                let reason = format!(
                    "The layer loaded into this process, but mirrord could not wait for it to \
                     report ready ({error}). It may still come up. {}",
                    plan.reporting.log_hint()
                );
                return self.settle_failure(plan, injected.timing, &reason, error);
            }
        }

        // NOTE: this runs in the launcher (`mirrord exec`), not in the program's layer: on Windows
        // the launcher holds the program from outside. A held program is still at its entry
        // point here, since load-library ran the layer's startup on a thread of its own.
        if let Some(debug_hold) = plan.debug_hold.as_mut()
            && hold::hold::<Gate>(
                child_pid,
                HeldProcess {
                    image: process_image_path(self.process_handle()),
                    // This launcher created it.
                    parent_pid: Some(std::process::id()),
                    command_line: Some(debug_hold.command_line.clone()),
                },
                self.process_handle(),
                &mut debug_hold.announce_to,
            )? == HoldOutcome::ProcessExited
        {
            tracing::debug!(child_pid, "the process ended while held for a debugger");
            return Ok(self);
        }

        // Readiness and a slow start end the same way: the process was never resumed (unless
        // loading needed it), and now it is, once, unless its creator keeps it suspended.
        self.resume_after_wait(plan, injected.timing)?;
        Ok(self)
    }

    /// Settles a failure that happened after the layer was, or may have been, loaded.
    ///
    /// Reports `reason` under either policy. [`LayerFailurePolicy::Terminate`] returns `error`,
    /// and dropping `self` ends the process. [`LayerFailurePolicy::RunWithoutMirrord`] keeps it,
    /// resuming it if nothing did yet.
    fn settle_failure(
        self,
        plan: &LaunchPlan<'_>,
        timing: LoadTiming,
        reason: &str,
        error: LayerError,
    ) -> LayerResult<Self> {
        self.report(plan, InitReport::Failed(reason.to_owned()));
        match plan.on_layer_failure {
            LayerFailurePolicy::Terminate => Err(error),
            LayerFailurePolicy::RunWithoutMirrord => {
                self.resume_after_wait(plan, timing)?;
                Ok(self)
            }
        }
    }

    /// Resumes a process whose layer loaded immediately, once its wait is over.
    ///
    /// A process whose layer loads on resume was resumed before the wait, and one whose creator
    /// asked for `CREATE_SUSPENDED` is the creator's to resume.
    fn resume_after_wait(&self, plan: &LaunchPlan<'_>, timing: LoadTiming) -> LayerResult<()> {
        if timing == LoadTiming::Immediate && !plan.caller_suspended {
            self.resume_main_thread()?;
        }
        Ok(())
    }

    /// Settles a process mirrord could not load its layer into, before its primary thread ever
    /// ran.
    ///
    /// Reports under either policy. [`LayerFailurePolicy::Terminate`] returns `error`, and
    /// dropping `self` ends the process. [`LayerFailurePolicy::RunWithoutMirrord`] resumes the
    /// process, unless its creator keeps it suspended.
    fn without_layer(
        self,
        plan: &LaunchPlan<'_>,
        reason: &str,
        error: LayerError,
    ) -> LayerResult<Self> {
        match plan.on_layer_failure {
            LayerFailurePolicy::Terminate => {
                self.report(
                    plan,
                    InitReport::Failed(format!("{reason} mirrord ended the process.")),
                );
                Err(error)
            }
            LayerFailurePolicy::RunWithoutMirrord => {
                self.report(
                    plan,
                    InitReport::Failed(format!("{reason} The process runs without mirrord.")),
                );
                if !plan.caller_suspended {
                    self.resume_main_thread()?;
                }
                Ok(self)
            }
        }
    }

    /// Reports a startup problem of this process to its session's crash monitor, when it has one.
    fn report(&self, plan: &LaunchPlan<'_>, report: InitReport) {
        let Some(monitor) = plan.reporting.monitor else {
            tracing::debug!(
                child_pid = self.process_info.dwProcessId,
                "no crash monitor in the child's environment, so its startup problem is only logged"
            );
            return;
        };
        mirrord_utils_win::diagnostics::monitor::report_init_failure_for(
            monitor,
            self.process_info.dwProcessId,
            std::process::id(),
            plan.reporting.identity.launch,
            report,
        );
    }

    /// Hands a process whose layer has not reported ready yet to its session's crash monitor,
    /// which then reports how its start ends: ready, failed, or exited first.
    ///
    /// Takes the events only to be sure they are still held: the monitor opens them, and the
    /// process, by name and pid, before it acknowledges. Once this launcher lets go of them, a late
    /// layer would find no event to signal, and the pid could name another process. See #5506.
    ///
    /// # Arguments
    ///
    /// * `plan` - says where the monitor is, and what the report tells the reader.
    /// * `_events` - this child's readiness events, still held.
    /// * `waited` - how long this launcher waited, from when it began loading the layer.
    fn hand_over_late(&self, plan: &LaunchPlan<'_>, _events: &ParentInitEvents, waited: Duration) {
        self.report(
            plan,
            InitReport::Late(LateHandover {
                waited_ms: u32::try_from(waited.as_millis()).unwrap_or(u32::MAX),
                detail: plan.reporting.log_hint(),
            }),
        );
    }

    /// The process handle, borrowed from `self`.
    fn process_handle(&self) -> BorrowedHandle<'_> {
        // SAFETY: `self` owns the handle and closes it only on drop.
        unsafe { BorrowedHandle::borrow_raw(self.process_info.hProcess.cast()) }
    }

    /// The exit code of a process that has exited, when it can be read.
    fn exit_code(&self) -> Option<u32> {
        let mut code = 0;
        (unsafe { GetExitCodeProcess(self.process_info.hProcess, &mut code) } != 0).then_some(code)
    }

    /// Lifts the one suspension this launcher added.
    ///
    /// A debugger that attached during the hold may still hold a suspension of its own. Windows
    /// lifts it only once the debugger handles the attach's first event, and an IDE can release
    /// the hold before that, as Visual Studio's Native engine does.
    ///
    /// That suspension is the debugger's to lift, so it is left in place. The program runs once
    /// the debugger lets it.
    ///
    /// Without a debugger, a count other than one means something else suspended the process,
    /// and the resume fails (see [`resumed_only_ours`]).
    ///
    /// A process that already ended has nothing to resume, and that is not an error: whatever
    /// ended it (its own startup, another process) is the outcome the caller gets.
    fn resume_main_thread(&self) -> LayerResult<()> {
        let previous = unsafe { ResumeThread(self.process_info.hThread) };
        if resumed_only_ours(previous, || self.debugger_attached()) {
            match previous {
                1 => {}
                // The one suspension an attach adds.
                2 => tracing::debug!(
                    child_pid = self.process_info.dwProcessId,
                    previous,
                    "resumed; the other suspension is the attached debugger's"
                ),
                // More than an attach adds: someone else suspended the program too. Said loudly,
                // so a program that stays paused is explainable from the logs.
                _ => tracing::warn!(
                    child_pid = self.process_info.dwProcessId,
                    previous,
                    "resumed only mirrord's own suspension of the program; the other {} belong to \
                     someone else, such as the attached debugger, an antivirus or a suspend tool, \
                     and the program stays paused until they're lifted",
                    previous - 1
                ),
            }
            return Ok(());
        }
        // A process being ended stops answering for its threads before it is signaled, so an
        // unexpected answer gets a moment to turn into an exit.
        if self.exits_within(EXIT_GRACE_MS) {
            tracing::debug!(
                child_pid = self.process_info.dwProcessId,
                "the process ended before its primary thread was resumed"
            );
            return Ok(());
        }
        if previous == u32::MAX {
            return Err(LayerError::WindowsProcessCreation(
                WindowsError::last_error(),
            ));
        }
        Err(LayerError::ProcessSynchronization(format!(
            "expected one suspension before resume, got {previous}"
        )))
    }

    /// Whether a debugger is attached to the process. One that cannot be asked counts as none, so
    /// an unexpected suspension still fails the resume.
    fn debugger_attached(&self) -> bool {
        let mut attached = 0;
        // SAFETY: `hProcess` is this launcher's own open handle to the process, from its creation,
        // and `attached` is a live local the call writes once.
        let asked =
            unsafe { CheckRemoteDebuggerPresent(self.process_info.hProcess, &mut attached) } != 0;
        asked && attached != 0
    }

    /// Whether the process ends within `timeout_ms`.
    fn exits_within(&self, timeout_ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.process_info.hProcess, timeout_ms) == WAIT_OBJECT_0 }
    }

    /// Release process from management (won't be terminated on drop)
    pub fn release(mut self) -> PROCESS_INFORMATION {
        assert!(
            self.job.is_none(),
            "a process assigned to a kill-on-close job cannot be released"
        );
        self.released = true;
        self.process_info
    }

    /// Wait for process to exit and return exit code
    pub fn wait_until_exit(self) -> LayerResult<u32> {
        let exit_code = unsafe {
            let wait_result = WaitForSingleObject(self.process_info.hProcess, INFINITE);
            if wait_result != WAIT_OBJECT_0 {
                return Err(LayerError::WindowsProcessCreation(
                    WindowsError::last_error(),
                ));
            }

            let mut exit_code = 0u32;
            if GetExitCodeProcess(self.process_info.hProcess, &mut exit_code) == 0 {
                return Err(LayerError::WindowsProcessCreation(
                    WindowsError::last_error(),
                ));
            }
            exit_code
        };

        Ok(exit_code)
    }
}

impl Deref for LayerManagedProcess {
    type Target = PROCESS_INFORMATION;

    fn deref(&self) -> &Self::Target {
        &self.process_info
    }
}

impl Drop for LayerManagedProcess {
    fn drop(&mut self) {
        if self.released {
            return;
        }

        if self.terminate_on_drop {
            unsafe {
                TerminateProcess(self.process_info.hProcess, 1);
            }
        }
        unsafe {
            CloseHandle(self.process_info.hProcess);
            CloseHandle(self.process_info.hThread);
        }

        // Closing the last job handle reaps any child still in the job (KILL_ON_JOB_CLOSE).
        if let Some(job) = self.job.take() {
            unsafe {
                CloseHandle(job);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::Infallible,
        ffi::CString,
        io::{BufRead, BufReader, ErrorKind, PipeReader, PipeWriter, Write},
        net::TcpListener,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        sync::{
            Arc, Mutex,
            mpsc::{self, Receiver, Sender},
        },
        thread::JoinHandle,
    };

    use mirrord_utils_win::{
        diagnostics::monitor::{ACK_READY, Registration, read_registration},
        event::NamedEvent,
        readiness,
    };
    use rstest::rstest;
    use winapi::{
        shared::minwindef::FALSE,
        um::{
            debugapi::{ContinueDebugEvent, DebugActiveProcess, WaitForDebugEvent},
            handleapi::DuplicateHandle,
            minwinbase::{
                CREATE_PROCESS_DEBUG_EVENT, DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT,
                LOAD_DLL_DEBUG_EVENT,
            },
            processthreadsapi::{GetCurrentProcess, OpenProcess, OpenThread, SuspendThread},
            synchapi::{OpenEventA, SetEvent},
            winbase::DebugSetProcessKillOnExit,
            winnt::{
                DBG_CONTINUE, DUPLICATE_SAME_ACCESS, EVENT_MODIFY_STATE, PROCESS_ALL_ACCESS,
                PROCESS_QUERY_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE, PROCESS_VM_READ,
                SYNCHRONIZE, THREAD_SUSPEND_RESUME,
            },
        },
    };

    use super::*;

    /// The exit code the test program ends with, so an exit with it proves the program ran.
    const RAN: u32 = 7;

    /// The command line a held launch says it was created with, which its announcement names.
    const HELD_COMMAND_LINE: &str = r#""C:\Program Files\app.exe" --port 1"#;

    /// What the fake layer does once the child exists.
    #[derive(Clone, Copy)]
    enum Layer {
        /// Signals readiness, as a layer whose startup succeeded.
        Ready,
        /// Signals readiness only after the launcher's usual timeout, as a layer that waited for a
        /// debugger.
        ///
        /// Load-library only: under APC and IAT its payload loads after the resume that
        /// [`Recorder`] holds.
        LateReady,
        /// Signals failure, as a layer whose `DllMain` gave up.
        Failed,
        /// Ends the child, as a layer whose startup ended the process.
        Kills,
        /// Does nothing, not even wait for the child: for paths that never wait or never create
        /// it, and for a layer that never reports.
        Silent,
    }

    /// What the fake IDE does with a program held for its debugger.
    #[derive(Clone, Copy)]
    enum Ide {
        /// Releases it, after longer than any launcher timeout.
        Releases,
        /// Ends it, as a debugger session stopped before it started.
        Kills,
        /// Attaches a debugger and releases it before handling the attach's first event, as
        /// Visual Studio's Native engine does, so the debugger's suspension is still there when
        /// the launcher resumes. Handles the events once the launcher is done, until the program
        /// exits.
        AttachesThenReleases,
        /// Suspends it once more without attaching a debugger, then releases it.
        SuspendsThenReleases,
    }

    /// A program that outlives the readiness timeout, then ends with [`RAN`].
    const OUTLIVES_THE_WAIT: &str = "ping -n 4 127.0.0.1 > nul & exit 7";

    /// A launch of `cmd.exe /c exit 7` with a real injection of a harmless system DLL, and a
    /// thread standing in for the layer that signals the child's events.
    struct Launch {
        method: InjectionMethod,
        payload: String,
        caller_suspended: bool,
        policy: LayerFailurePolicy,
        layer: Layer,
        /// What `cmd.exe /c` runs.
        command: &'static str,
        /// `MIRRORD_LAYER_WAIT_FOR_DEBUGGER` in the child's environment.
        wait_for_debugger: Option<&'static str>,
        /// The environment the creator asks for, before the launcher adds to it.
        environment: WindowsEnv,
        /// The launching process's environment, which the launcher forwards from.
        parent: WindowsEnv,
        /// Holds the program for a debugger, and what the IDE then does.
        hold: Option<Ide>,
        /// The only rights of the process handle the creator hands back, when not all of them.
        process_access: Option<DWORD>,
    }

    struct Launched {
        method: InjectionMethod,
        result: Result<LayerManagedProcess, LaunchError>,
        /// A handle of the test's own, duplicated at creation, so the child's exit code can be
        /// read after the launcher closed its handles. `None` when nothing was created.
        process: Option<OwnedHandle>,
        creations: u32,
        /// What the launcher reported as done, which tells readiness apart from a fallback.
        progress: Vec<String>,
        /// What the launcher only printed. `json` progress drops these lines, so `mirrord up`
        /// never reads them.
        printed: Vec<String>,
        /// The environment block the launcher created the child with, empty when nothing was
        /// created.
        child_environment: WindowsEnv,
        /// The hold line the IDE read, when the launcher announced one.
        announcement: Option<String>,
    }

    impl Launched {
        /// The child's exit code, once it has exited.
        fn exit_code(&self) -> u32 {
            let method = self.method;
            let process = self
                .process
                .as_ref()
                .unwrap_or_else(|| panic!("{method}: the child was created"))
                .as_raw_handle()
                .cast();
            let mut code = 0;
            unsafe {
                assert_eq!(
                    WaitForSingleObject(process, 10_000),
                    WAIT_OBJECT_0,
                    "{method}: the child exits"
                );
                assert_ne!(
                    GetExitCodeProcess(process, &mut code),
                    0,
                    "{method}: read the exit code"
                );
            }
            code
        }
    }

    /// Keeps what the launcher reports, so a test can tell which path it took.
    ///
    /// Its first report, a success or a `print`, waits for the fake layer's thread to end: with
    /// APC and IAT the launcher reports right before resuming the program, which could otherwise
    /// exit, and the launcher drop its events, before the fake layer set its event.
    #[derive(Clone)]
    struct Recorder {
        /// Each success's message.
        finished: Arc<Mutex<Vec<String>>>,
        /// Each `print`'s text.
        printed: Arc<Mutex<Vec<String>>>,
        /// [`fake_layer`] thread --its end (nothing is sent)--> [`Recorder`]
        fake_layer_end_rx: Arc<Mutex<Option<Receiver<Infallible>>>>,
    }

    impl Recorder {
        fn new(fake_layer_end_rx: Receiver<Infallible>) -> Self {
            Self {
                finished: Default::default(),
                printed: Default::default(),
                fake_layer_end_rx: Arc::new(Mutex::new(Some(fake_layer_end_rx))),
            }
        }

        /// Adds `message` to `reports`, which is [`Self::finished`] or [`Self::printed`].
        fn report(&self, reports: &Mutex<Vec<String>>, message: &str) {
            if let Some(fake_layer_end_rx) = self
                .fake_layer_end_rx
                .lock()
                .expect("fake layer end")
                .take()
            {
                let _ = fake_layer_end_rx.recv();
            }
            reports.lock().expect("progress").push(message.to_owned());
        }
    }

    impl mirrord_progress::Progress for Recorder {
        fn subtask(&self, _: &str) -> Self {
            self.clone()
        }

        fn success(&mut self, message: Option<&str>) {
            self.report(&self.finished, message.unwrap_or_default());
        }

        fn print(&self, message: &str) {
            self.report(&self.printed, message);
        }
    }

    fn system_dll(name: &str) -> String {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_owned());
        format!(r"{root}\System32\{name}")
    }

    impl Launch {
        fn new(method: InjectionMethod, layer: Layer) -> Self {
            Self {
                method,
                payload: system_dll("version.dll"),
                caller_suspended: false,
                policy: LayerFailurePolicy::RunWithoutMirrord,
                layer,
                command: "exit 7",
                wait_for_debugger: None,
                environment: WindowsEnv::from_ordered_entries(
                    ["SystemRoot", "PATH"]
                        .into_iter()
                        .filter_map(|name| Some((name.to_owned(), std::env::var(name).ok()?))),
                ),
                parent: WindowsEnv::inherited(),
                hold: None,
                process_access: None,
            }
        }

        fn run(self) -> Launched {
            assert!(
                !matches!(self.layer, Layer::LateReady)
                    || self.method == InjectionMethod::LoadLibrary,
                "a late layer needs load-library: under {} the payload loads after a report held for it",
                self.method
            );
            let mut environment = self.environment;
            environment.set(MIRRORD_LAYER_FILE_ENV, self.payload.clone());
            // Keeps `add_mirrord_env_vars` from reaching for a layer setup these tests do not have.
            environment.set(LayerConfig::RESOLVED_CONFIG_ENV, String::new());
            if let Some(setting) = self.wait_for_debugger {
                environment.set(MIRRORD_LAYER_WAIT_FOR_DEBUGGER, setting.to_owned());
            }

            let method = self.method;
            let child_pid = Arc::new(Mutex::new(None::<u32>));
            let child_tid = Arc::new(Mutex::new(None::<u32>));
            let (fake_layer_end_tx, fake_layer_end_rx) = mpsc::channel();
            let recorder = Recorder::new(fake_layer_end_rx);
            let fake_layer = fake_layer(
                self.layer,
                &self.payload,
                Arc::clone(&child_pid),
                fake_layer_end_tx,
            );
            // The launcher announces the hold on the pipe's write end, and the IDE reads it.
            let mut ide: Option<(JoinHandle<Option<String>>, PipeWriter)> = self.hold.map(|ide| {
                let (announcements, announce_to) = std::io::pipe().expect("pipe");
                (
                    fake_ide(
                        ide,
                        announcements,
                        Arc::clone(&child_pid),
                        Arc::clone(&child_tid),
                    ),
                    announce_to,
                )
            });

            let mut creations = 0;
            let mut duplicate = None;
            let mut child_environment = None;
            let mut startup_info = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                ..unsafe { std::mem::zeroed() }
            };
            let create = |flags: DWORD, environment: LPVOID, startup_info: &mut STARTUPINFOW| {
                creations += 1;
                child_environment =
                    Some(unsafe { WindowsEnv::from_block::<u16>(environment.cast()) });
                let application = string_to_u16_buffer(system_dll("cmd.exe"));
                let mut command_line = string_to_u16_buffer(format!("cmd.exe /c {}", self.command));
                let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
                let created = unsafe {
                    CreateProcessW(
                        application.as_ptr(),
                        command_line.as_mut_ptr(),
                        ptr::null_mut(),
                        ptr::null_mut(),
                        FALSE,
                        flags,
                        environment,
                        ptr::null(),
                        startup_info,
                        &mut process_info,
                    )
                };
                if created == 0 {
                    return Err(LayerError::WindowsProcessCreation(
                        WindowsError::last_error(),
                    ));
                }
                let mut own = ptr::null_mut();
                let duplicated = unsafe {
                    DuplicateHandle(
                        GetCurrentProcess(),
                        process_info.hProcess,
                        GetCurrentProcess(),
                        &mut own,
                        0,
                        FALSE,
                        DUPLICATE_SAME_ACCESS,
                    )
                };
                assert_ne!(duplicated, 0, "duplicate the child's handle");
                duplicate = Some(unsafe { OwnedHandle::from_raw_handle(own.cast()) });
                if let Some(access) = self.process_access {
                    let mut weak = ptr::null_mut();
                    let duplicated = unsafe {
                        DuplicateHandle(
                            GetCurrentProcess(),
                            process_info.hProcess,
                            GetCurrentProcess(),
                            &mut weak,
                            access,
                            FALSE,
                            0,
                        )
                    };
                    assert_ne!(duplicated, 0, "narrow the child's handle");
                    unsafe { CloseHandle(process_info.hProcess) };
                    process_info.hProcess = weak;
                }
                *child_tid.lock().expect("tid") = Some(process_info.dwThreadId);
                *child_pid.lock().expect("pid") = Some(process_info.dwProcessId);
                Ok(process_info)
            };

            let creation_flags = if self.caller_suspended {
                CREATE_SUSPENDED
            } else {
                0
            };
            let result = LayerManagedProcess::execute_with_closure(
                &self.parent,
                Some(environment),
                self.method,
                creation_flags,
                &mut startup_info,
                create,
                false,
                self.policy,
                ide.as_mut().map(|(_, announce_to)| DebugHold {
                    announce_to: announce_to as &mut dyn Write,
                    command_line: HELD_COMMAND_LINE.to_owned(),
                }),
                Some(recorder.clone()),
            );
            let progress = recorder.finished.lock().expect("progress").clone();
            let printed = recorder.printed.lock().expect("progress").clone();
            if fake_layer.join().is_err() {
                panic!(
                    "{method}: the fake layer failed (its panic is above), and the launch returned \
                     {:?} after reporting {progress:?} and printing {printed:?}",
                    result.as_ref().map(|_| ()).map_err(ToString::to_string)
                );
            }
            // Closing the write end ends the IDE's read when nothing was announced.
            let announcement = ide.and_then(|(fake_ide, announce_to)| {
                drop(announce_to);
                fake_ide.join().expect("fake IDE")
            });

            Launched {
                method,
                result,
                process: duplicate,
                creations,
                progress,
                printed,
                child_environment: child_environment.unwrap_or_default(),
                announcement,
            }
        }
    }

    /// Plays the layer's part: waits for the child and its events, then does what `layer` says.
    ///
    /// `payload` is the DLL the launcher injects, which tells a late layer when injection is done.
    fn fake_layer(
        layer: Layer,
        payload: &str,
        child_pid: Arc<Mutex<Option<u32>>>,
        fake_layer_end_tx: Sender<Infallible>,
    ) -> JoinHandle<()> {
        // How the payload shows up in the child's module list: `...\version.dll`.
        let loaded_payload = Path::new(payload)
            .file_name()
            .map(|name| format!(r"\{}", name.to_string_lossy().to_lowercase()))
            .expect("the payload is a file");
        std::thread::spawn(move || {
            // Dropped when this thread ends, even on a panic.
            let _fake_layer_end_tx = fake_layer_end_tx;
            if let Layer::Silent = layer {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(20);
            let pid = loop {
                if let Some(pid) = *child_pid.lock().expect("pid") {
                    break pid;
                }
                assert!(Instant::now() < deadline, "the child was never created");
                std::thread::sleep(Duration::from_millis(5));
            };

            let name = match layer {
                Layer::Failed => format!("mirrord_layer_init_failed_{pid}"),
                Layer::Ready | Layer::LateReady | Layer::Kills | Layer::Silent => {
                    format!("mirrord_layer_init_{pid}")
                }
            };

            let name = CString::new(name).expect("name");
            let event = loop {
                let event = unsafe { OpenEventA(EVENT_MODIFY_STATE, FALSE, name.as_ptr()) };
                if !event.is_null() {
                    break event;
                }
                assert!(
                    Instant::now() < deadline,
                    "{name:?} never existed while this thread looked for it"
                );
                std::thread::sleep(Duration::from_millis(5));
            };

            if let Layer::Kills = layer {
                // Whether this lands during the injection or during the wait, the process is gone
                // before anything resumed it.
                let process = unsafe { OpenProcess(PROCESS_TERMINATE, FALSE, pid) };
                assert!(!process.is_null(), "open the child to end it");
                unsafe {
                    TerminateProcess(process, 42);
                    CloseHandle(process);
                    CloseHandle(event);
                }
                return;
            }

            if let Layer::LateReady = layer {
                // The launcher's timeout starts once injection is done, and injection alone can
                // outlast the timeout on a slow machine. So late is counted from the payload
                // showing up in the child, which is when its load finished.
                let process =
                    unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, FALSE, pid) };
                assert!(!process.is_null(), "open the child to watch its modules");
                while !mirrord_utils_win::modules::module_inventory(process)
                    .to_lowercase()
                    .contains(&loaded_payload)
                {
                    assert!(Instant::now() < deadline, "the payload never loaded");
                    std::thread::sleep(Duration::from_millis(5));
                }
                unsafe { CloseHandle(process) };
                std::thread::sleep(Duration::from_millis(u64::from(LAYER_INIT_TIMEOUT_MS) * 2));
            }

            unsafe {
                SetEvent(event);
                CloseHandle(event);
            }
        })
    }

    /// Plays the IDE's part for a held program: reads the hold line the launcher announces, opens
    /// the release event it names, checks the program has not run, then does what `ide` says.
    ///
    /// # Returns
    ///
    /// The hold line, or `None` when the launcher closed its end without announcing one.
    #[allow(clippy::indexing_slicing)]
    fn fake_ide(
        ide: Ide,
        announcements: PipeReader,
        child_pid: Arc<Mutex<Option<u32>>>,
        child_tid: Arc<Mutex<Option<u32>>>,
    ) -> JoinHandle<Option<String>> {
        std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(announcements)
                .read_line(&mut line)
                .expect("read the announcement");
            let announcement = line.trim_end().to_owned();
            if announcement.is_empty() {
                return None;
            }

            // Parsed the way the IDE reads it: `debug-hold {json}`.
            let hold: serde_json::Value = announcement
                .strip_prefix(hold::ANNOUNCEMENT_PREFIX)
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_else(|| panic!("not a hold line: {announcement}"));
            let pid = hold["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok())
                .expect("the announced pid is a number");
            let release = hold["release"]
                .as_str()
                .expect("the announced release is a string");
            assert_eq!(
                Some(pid),
                *child_pid.lock().expect("pid"),
                "the announced pid is the held child's"
            );

            let name = CString::new(release).expect("name");
            let event = unsafe { OpenEventA(EVENT_MODIFY_STATE, FALSE, name.as_ptr()) };
            assert!(
                !event.is_null(),
                "the announced release event exists once announced: {release}"
            );

            let process = unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, FALSE, pid) };
            assert!(!process.is_null(), "open the held child");
            match ide {
                Ide::Releases => {
                    std::thread::sleep(Duration::from_millis(u64::from(LAYER_INIT_TIMEOUT_MS) * 2));
                    assert_ne!(
                        unsafe { WaitForSingleObject(process, 0) },
                        WAIT_OBJECT_0,
                        "a held program cannot run, so it cannot have exited, and no timeout ends the hold"
                    );
                    unsafe { SetEvent(event) };
                }
                Ide::Kills => unsafe {
                    TerminateProcess(process, 42);
                },
                Ide::AttachesThenReleases => {
                    let thread = open_primary_thread(&child_tid);
                    unsafe {
                        assert_ne!(DebugActiveProcess(pid), 0, "attach a debugger");
                        // This thread is the debugger, and its end must not end the program.
                        assert_ne!(
                            DebugSetProcessKillOnExit(FALSE),
                            0,
                            "keep the program alive past the debugger thread"
                        );
                        SetEvent(event);
                    }
                    // The attach's first event stays pending until the launcher has resumed, or
                    // ended, the program, so the debugger's suspension is there when it resumes.
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while suspend_count(thread.as_raw_handle().cast()) > 1 {
                        assert!(
                            Instant::now() < deadline,
                            "the launcher neither resumed nor ended the program"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    handle_debug_events_until_exit();
                }
                Ide::SuspendsThenReleases => {
                    let thread = open_primary_thread(&child_tid);
                    unsafe {
                        assert_ne!(
                            SuspendThread(thread.as_raw_handle().cast()),
                            u32::MAX,
                            "suspend the held program once more"
                        );
                        SetEvent(event);
                    }
                }
            }
            unsafe {
                CloseHandle(process);
                CloseHandle(event);
            }
            Some(announcement)
        })
    }

    /// The created child's primary thread, with the rights to suspend and resume it.
    fn open_primary_thread(child_tid: &Mutex<Option<u32>>) -> OwnedHandle {
        let tid = child_tid
            .lock()
            .expect("tid")
            .expect("the child exists once its hold is announced");
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, FALSE, tid) };
        assert!(!thread.is_null(), "open the held program's primary thread");
        // SAFETY: a fresh handle this function owns.
        unsafe { OwnedHandle::from_raw_handle(thread.cast()) }
    }

    /// The thread's suspend count, read with a suspension that is lifted at once. A thread that
    /// is gone, or ending, reads as zero.
    fn suspend_count(thread: HANDLE) -> u32 {
        match unsafe { SuspendThread(thread) } {
            u32::MAX => 0,
            count => {
                unsafe { ResumeThread(thread) };
                count
            }
        }
    }

    /// Plays the debugger's part from here on: continues every event, until the program exits.
    fn handle_debug_events_until_exit() {
        loop {
            let mut event: DEBUG_EVENT = unsafe { std::mem::zeroed() };
            assert_ne!(
                unsafe { WaitForDebugEvent(&mut event, 10_000) },
                0,
                "the debugged program sends events until it exits"
            );
            // The image files these two events hand over are the debugger's to close.
            // SAFETY: the event code says which member of the union is filled, and each `hFile` is
            // a handle this thread owns from here on, or null.
            let file = match event.dwDebugEventCode {
                CREATE_PROCESS_DEBUG_EVENT => unsafe { event.u.CreateProcessInfo().hFile },
                LOAD_DLL_DEBUG_EVENT => unsafe { event.u.LoadDll().hFile },
                _ => std::ptr::null_mut(),
            };
            if !file.is_null() {
                drop(unsafe { OwnedHandle::from_raw_handle(file.cast()) });
            }
            unsafe { ContinueDebugEvent(event.dwProcessId, event.dwThreadId, DBG_CONTINUE) };
            if event.dwDebugEventCode == EXIT_PROCESS_DEBUG_EVENT {
                return;
            }
        }
    }

    /// An explicit environment, even one without `SystemRoot`, gets what Windows needs to start
    /// Winsock, and nothing else of this process's environment. The creator's own value, and its
    /// casing, are kept. The child's environment also names the injection method, so its own
    /// children are loaded the same way.
    #[test]
    fn an_explicit_environment_gets_only_the_system_variables() {
        let system_root = std::env::var("SystemRoot").expect("this process has a SystemRoot");
        let launched = Launch {
            environment: WindowsEnv::new(),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        assert_eq!(launched.exit_code(), RAN);
        let child = &launched.child_environment;
        assert_eq!(child.get("SystemRoot"), Some(system_root.as_str()));
        assert_eq!(child.get("PATH"), None, "this process's PATH stays out");
        assert_eq!(
            child.get(MIRRORD_INJECTION_METHOD_ENV),
            Some(InjectionMethod::LoadLibrary.to_string().as_str())
        );

        let launched = Launch {
            environment: WindowsEnv::from_ordered_entries([(
                "SYSTEMROOT".to_owned(),
                system_root.clone(),
            )]),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        assert_eq!(launched.exit_code(), RAN);
        assert!(
            launched
                .child_environment
                .iter()
                .any(|entry| entry == ("SYSTEMROOT", system_root.as_str())),
            "the creator's casing is kept"
        );
    }

    /// A child given an explicit environment still gets what its layer's setup reads from the
    /// parent's environment.
    #[test]
    fn layer_settings_are_forwarded_to_child_processes() {
        let settings = [
            (MIRRORD_LAYER_INTPROXY_ADDR, "127.0.0.1:1"),
            (MIRRORD_LAYER_TARGET_CONTAINER_PORTS, "8080"),
            (MIRRORD_FS_PREFETCH_DIR, r"C:\mirrord-forwarding-test"),
            (MIRRORD_LAYER_CRASH_REPORTING, "false"),
        ];
        let mut launch = Launch::new(InjectionMethod::LoadLibrary, Layer::Ready);
        for (name, value) in settings {
            launch.parent.set(name, value.to_owned());
        }
        let launched = launch.run();

        assert_eq!(launched.exit_code(), RAN);
        for (name, value) in settings {
            assert_eq!(
                launched.child_environment.get(name),
                Some(value),
                "{name} is forwarded"
            );
        }
    }

    /// Under `mirrord exec` the child's environment is the session's, and its values must win
    /// over the CLI's own: a relative log directory the CLI made absolute, or the proxy of an
    /// outer session in a nested `mirrord exec`.
    #[test]
    fn the_childs_own_settings_win_over_the_parents() {
        let mut launch = Launch::new(InjectionMethod::LoadLibrary, Layer::Ready);
        launch.parent.set(MIRRORD_LAYER_LOG_PATH, "logs".to_owned());
        launch
            .parent
            .set(MIRRORD_LAYER_INTPROXY_ADDR, "127.0.0.1:1".to_owned());
        launch
            .environment
            .set(MIRRORD_LAYER_LOG_PATH, r"C:\session-logs".to_owned());
        let launched = launch.run();

        assert_eq!(launched.exit_code(), RAN);
        assert_eq!(
            launched.child_environment.get(MIRRORD_LAYER_LOG_PATH),
            Some(r"C:\session-logs"),
            "the session's log directory reaches the child"
        );
        assert_eq!(
            launched.child_environment.get(MIRRORD_LAYER_INTPROXY_ADDR),
            Some("127.0.0.1:1"),
            "a setting the child's environment leaves out still comes from the parent"
        );
    }

    /// Every launch gets a launch id of its own, never the parent's, so no two processes name their
    /// layer log alike; the session id is the parent's, so the CLI finds all of the session's logs.
    #[test]
    fn each_launch_gets_its_own_launch_id_in_the_parents_session() {
        const SESSION: &str = "00000000075bcd15";
        const PARENTS_LAUNCH: &str = "0000000000003039";
        let mut launch = Launch::new(InjectionMethod::LoadLibrary, Layer::Ready);
        launch
            .parent
            .set(MIRRORD_LAYER_SESSION_ID, SESSION.to_owned());
        launch
            .parent
            .set(MIRRORD_LAYER_LAUNCH_ID, PARENTS_LAUNCH.to_owned());
        let launched = launch.run();

        assert_eq!(launched.exit_code(), RAN);
        assert_eq!(
            launched.child_environment.get(MIRRORD_LAYER_SESSION_ID),
            Some(SESSION),
            "the child is in its parent's session"
        );
        let launch_id = launched.child_environment.get(MIRRORD_LAYER_LAUNCH_ID);
        assert!(
            launch_id.is_some_and(|id| id != PARENTS_LAUNCH && id.parse::<LaunchId>().is_ok()),
            "a fresh launch id, not the parent's: {launch_id:?}"
        );
    }

    /// Resumes a child left suspended for its creator.
    ///
    /// # Returns
    ///
    /// The suspension count before the resume.
    fn resume(process: &LayerManagedProcess) -> u32 {
        unsafe { ResumeThread(process.hThread) }
    }

    #[test]
    fn a_ready_layer_resumes_the_program_once() {
        // A layer that loads on resume finishes progress before the program runs, and finishes
        // it again with its readiness, which is what `mirrord up` waits for.
        for (method, reported) in [
            (InjectionMethod::LoadLibrary, &["Ready!"][..]),
            (InjectionMethod::Apc, &["layer loading on resume", "Ready!"]),
            (InjectionMethod::Iat, &["layer loading on resume", "Ready!"]),
        ] {
            let launched = Launch::new(method, Layer::Ready).run();
            assert_eq!(
                launched.progress, reported,
                "{method}: the layer was injected"
            );
            assert_eq!(launched.creations, 1, "{method}");
            assert!(
                launched.result.is_ok(),
                "{method}: launch: {:?}",
                launched.result.as_ref().err().map(ToString::to_string)
            );
            assert_eq!(launched.exit_code(), RAN, "{method}");
        }
    }

    /// A layer that loads on resume reports `Ready!` as a finish, after the one at the handoff,
    /// never as a `print`: `json` progress drops `print`, so `mirrord up` would never count the
    /// session ready.
    #[rstest]
    // The layer loads when the APC queued on the primary thread runs.
    #[case::apc(InjectionMethod::Apc)]
    // The layer loads as an import of the patched image.
    #[case::iat(InjectionMethod::Iat)]
    fn a_layer_loaded_on_resume_reports_ready_as_a_finish(#[case] method: InjectionMethod) {
        let launched = Launch::new(method, Layer::Ready).run();
        assert_eq!(
            launched.progress.last().map(String::as_str),
            Some(SESSION_READY_MESSAGE),
            "{method}: readiness finishes the task, which every line mode prints"
        );
        assert!(
            launched.printed.is_empty(),
            "{method}: nothing is left to `print`, which `json` drops: {:?}",
            launched.printed
        );
        assert_eq!(launched.exit_code(), RAN, "{method}");
    }

    #[test]
    fn a_failed_layer_runs_the_program_once_without_mirrord() {
        for method in [InjectionMethod::LoadLibrary, InjectionMethod::Apc] {
            let launched = Launch::new(method, Layer::Failed).run();
            assert!(
                launched.result.is_ok(),
                "{method}: a failed layer is not a failed launch: {:?}",
                launched.result.as_ref().err().map(ToString::to_string)
            );
            assert_eq!(launched.creations, 1, "{method}");
            assert_eq!(launched.exit_code(), RAN, "{method}");
        }
    }

    #[test]
    fn a_failed_layer_ends_the_program_when_the_launcher_says_so() {
        let launched = Launch {
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Failed)
        }
        .run();
        assert_eq!(launched.creations, 1);
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            error.created,
            "the process existed, so it must not be created again"
        );
        assert!(
            error.to_string().contains("failed to initialize"),
            "the layer's failure, not the injection's: {error}"
        );
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    /// A process whose primary thread never ran exited while the layer was loading. Under the
    /// hook it is handed back as it is, and under `exec` it is an error, not an exit code.
    #[test]
    fn a_process_that_exits_before_resume_is_reported() {
        let launched = Launch::new(InjectionMethod::LoadLibrary, Layer::Kills).run();
        assert_eq!(launched.creations, 1);
        assert!(launched.result.is_ok(), "an exit is not a failed launch");
        assert_eq!(launched.exit_code(), 42);

        let launched = Launch {
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Kills)
        }
        .run();
        assert_eq!(launched.creations, 1);
        // Depending on when the kill lands, the injection or the wait sees it; either way the
        // launcher answers with an error rather than the exit code.
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(error.created);
        assert_eq!(launched.exit_code(), 42);
    }

    #[test]
    fn a_failed_injection_runs_the_program_once_without_mirrord() {
        // An existing file that is not a DLL: creation succeeds and injection fails after it.
        let launched = Launch {
            payload: system_dll("drivers\\etc\\hosts"),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        assert!(
            launched.result.is_ok(),
            "a failed injection is not a failed launch"
        );
        assert_eq!(launched.creations, 1);
        assert_eq!(launched.exit_code(), RAN);
    }

    #[test]
    fn a_failed_injection_ends_the_program_when_the_launcher_says_so() {
        let launched = Launch {
            payload: system_dll("drivers\\etc\\hosts"),
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(error.created);
        assert_eq!(launched.creations, 1);
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    #[test]
    fn a_caller_suspended_child_stays_suspended() {
        // Ready, a failed layer, and a failed injection all hand back the one suspension the
        // creator asked for, and the program runs when the creator resumes it.
        for (layer, payload) in [
            (Layer::Ready, system_dll("version.dll")),
            (Layer::Failed, system_dll("version.dll")),
            (Layer::Silent, system_dll("drivers\\etc\\hosts")),
        ] {
            let launched = Launch {
                caller_suspended: true,
                payload,
                ..Launch::new(InjectionMethod::LoadLibrary, layer)
            }
            .run();
            if let Layer::Ready = layer {
                assert_eq!(launched.progress, ["Ready!"]);
            }
            let process = launched.result.as_ref().expect("launch");
            assert_eq!(resume(process), 1, "exactly the creator's suspension");
            assert_eq!(launched.exit_code(), RAN);
        }
    }

    /// A layer that loaded but never reported, into a process whose primary thread never ran:
    /// the process is not created again, and runs once, or is ended when the launcher says so.
    #[test]
    fn a_silent_layer_before_resume_times_out_without_a_second_creation() {
        let launched = Launch::new(InjectionMethod::LoadLibrary, Layer::Silent).run();
        assert_eq!(launched.creations, 1);
        assert!(launched.progress.is_empty(), "never reported ready");
        assert!(launched.result.is_ok(), "a timeout is not a failed launch");
        assert_eq!(launched.exit_code(), RAN);

        let launched = Launch {
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        assert_eq!(launched.creations, 1);
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            error.created,
            "the process existed, so it must not be created again"
        );
        assert!(
            error.error.to_string().contains("did not report ready"),
            "{error}"
        );
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    /// A layer that never reported, in a process that is already running: it is left running,
    /// not ended and not created again.
    #[test]
    fn a_silent_layer_after_resume_leaves_the_program_running() {
        let launched = Launch {
            command: OUTLIVES_THE_WAIT,
            ..Launch::new(InjectionMethod::Apc, Layer::Silent)
        }
        .run();
        assert_eq!(launched.creations, 1);
        assert_eq!(
            launched.progress,
            ["layer loading on resume"],
            "done before the program ran, and not again"
        );
        assert!(launched.result.is_ok(), "a timeout is not a failed launch");
        assert_eq!(launched.exit_code(), RAN, "the program ran to its end");
    }

    /// A layer waiting for a debugger reports ready whenever one attaches, so the launcher waits
    /// for it past its usual timeout, but only for the child the setting names.
    #[test]
    fn a_layer_waiting_for_a_debugger_has_no_timeout() {
        let launched = Launch {
            wait_for_debugger: Some("CMD"),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::LateReady)
        }
        .run();
        assert_eq!(launched.progress, ["Ready!"], "waited for the late layer");
        assert_eq!(launched.exit_code(), RAN);

        let launched = Launch {
            wait_for_debugger: Some("python"),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::LateReady)
        }
        .run();
        assert!(
            launched.progress.is_empty(),
            "another program's setting keeps the timeout"
        );
        assert_eq!(launched.exit_code(), RAN);
    }

    /// Loading happens on the creator's resume, so nobody waits, and the events must survive in
    /// the child until its layer opens them.
    #[test]
    fn a_caller_suspended_child_keeps_the_events_for_its_layer() {
        let launched = Launch {
            caller_suspended: true,
            ..Launch::new(InjectionMethod::Apc, Layer::Silent)
        }
        .run();
        assert_eq!(launched.progress, ["layer loading queued"]);
        let process = launched.result.as_ref().expect("launch");

        let name =
            CString::new(format!("mirrord_layer_init_{}", process.dwProcessId)).expect("name");
        let event = unsafe { OpenEventA(SYNCHRONIZE, FALSE, name.as_ptr()) };
        assert!(
            !event.is_null(),
            "the child holds the readiness event after the launcher let go"
        );
        unsafe { CloseHandle(event) };

        assert_eq!(resume(process), 1, "exactly the creator's suspension");
        assert_eq!(launched.exit_code(), RAN);
    }

    /// A program held for a debugger stays at its entry point, past any launcher timeout, until
    /// the IDE sets its release event, and then runs once.
    #[test]
    #[allow(clippy::indexing_slicing)]
    fn a_held_program_runs_once_after_its_release() {
        let launched = Launch {
            hold: Some(Ide::Releases),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        let process = launched.result.as_ref().expect("launch");
        assert_eq!(launched.progress, ["Ready!"], "ready before the hold");
        assert_eq!(launched.creations, 1);
        let pid = process.dwProcessId;
        let announcement = launched.announcement.as_deref().expect("announced");
        let hold: serde_json::Value = announcement
            .strip_prefix(hold::ANNOUNCEMENT_PREFIX)
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_else(|| panic!("not a hold line: {announcement}"));
        assert_eq!(hold["trigger"], "process", "{announcement}");
        assert_eq!(hold["pid"], pid, "the held program: {announcement}");
        assert!(
            hold["release"].as_str().is_some_and(
                |release| release.starts_with(&format!(r"Local\mirrord-debug-release-{pid}-"))
            ),
            "the IDE finds the program's release event in the same line: {announcement}"
        );
        assert_eq!(
            hold["command_line"], HELD_COMMAND_LINE,
            "the IDE shows what was held: {announcement}"
        );
        assert_eq!(
            hold["parent_pid"],
            std::process::id(),
            "the launcher created it: {announcement}"
        );
        assert_eq!(launched.exit_code(), RAN);
    }

    /// A held program waits for as long as attaching takes, so it must not outlive a launcher
    /// stopped meanwhile. One that cannot be bound to a kill-on-close job is ended, never held.
    #[test]
    fn a_held_program_that_cannot_be_bound_to_a_job_is_ended() {
        let launched = Launch {
            hold: Some(Ide::Releases),
            // Windows puts a process in a job only through a handle with `PROCESS_SET_QUOTA`.
            process_access: Some(PROCESS_ALL_ACCESS & !PROCESS_SET_QUOTA),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            matches!(error.error, LayerError::DebugHoldWithoutJob(_)),
            "the job, not a later step, failed: {error}"
        );
        assert!(
            error.created,
            "the process existed, so it must not be created again"
        );
        assert_eq!(
            launched.announcement, None,
            "never held, so never announced"
        );
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    /// Resuming a program its creator keeps suspended is the creator's call, so no IDE can release
    /// it. The hold is refused before anything is created, instead of being dropped.
    #[test]
    fn a_caller_suspended_program_cannot_be_held() {
        let launched = Launch {
            caller_suspended: true,
            hold: Some(Ide::Releases),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            matches!(error.error, LayerError::DebugHoldCallerSuspended),
            "{error}"
        );
        assert!(!error.created, "nothing was created, so it may be retried");
        assert_eq!(launched.creations, 0, "refused before creating anything");
        assert_eq!(
            launched.announcement, None,
            "never held, so never announced"
        );
    }

    /// A layer waiting for a debugger reports ready only once one attaches, and the IDE attaches
    /// only once the hold is announced after that, so the two would wait on each other forever.
    /// The launch is refused before the layer is loaded, and the program never runs.
    #[test]
    fn a_held_program_whose_layer_waits_for_a_debugger_is_refused() {
        let launched = Launch {
            wait_for_debugger: Some("CMD"),
            hold: Some(Ide::Releases),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        }
        .run();
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            matches!(
                &error.error,
                LayerError::DebugHoldWithDebuggerWait { setting, program }
                    if setting == "CMD" && program.eq_ignore_ascii_case("cmd")
            ),
            "{error}"
        );
        assert!(
            error.created,
            "the process existed, so it must not be created again"
        );
        assert!(launched.progress.is_empty(), "the layer never came up");
        assert_eq!(
            launched.announcement, None,
            "never held, so never announced"
        );
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    /// The setting names the processes whose layer waits. One naming another program, such as a
    /// child the held one starts, leaves the hold alone.
    #[test]
    fn a_debugger_wait_for_another_program_does_not_block_the_hold() {
        let launched = Launch {
            wait_for_debugger: Some("python"),
            hold: Some(Ide::Releases),
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        assert!(
            launched.result.is_ok(),
            "launch: {:?}",
            launched.result.as_ref().err()
        );
        assert!(launched.announcement.is_some(), "held and announced");
        assert_eq!(launched.exit_code(), RAN);
    }

    /// The hold needs the layer up before the program runs, so it loads with load-library even
    /// when another method is set. The program's own children still get the method that is set.
    #[test]
    fn a_held_program_loads_its_layer_before_it_runs_whatever_the_method() {
        let launched = Launch {
            hold: Some(Ide::Releases),
            ..Launch::new(InjectionMethod::Apc, Layer::Ready)
        }
        .run();
        assert_eq!(
            launched.progress,
            ["Ready!"],
            "ready while still suspended, not loading on resume"
        );
        assert_eq!(
            launched.child_environment.get(MIRRORD_INJECTION_METHOD_ENV),
            Some(InjectionMethod::Apc.to_string().as_str())
        );
        assert_eq!(launched.exit_code(), RAN);
    }

    /// A debugger attached at the hold still holds its own suspension when the IDE releases the
    /// program. The launcher lifts only its own, and the program runs once the debugger lets it.
    /// The program outlives the grace a failed resume waits for an exit, as a service does.
    #[test]
    fn a_held_program_runs_once_its_debugger_lets_it() {
        let launched = Launch {
            hold: Some(Ide::AttachesThenReleases),
            command: OUTLIVES_THE_WAIT,
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        assert!(
            launched.result.is_ok(),
            "launch: {:?}",
            launched.result.as_ref().err()
        );
        assert_eq!(launched.exit_code(), RAN, "the program ran to its end");
    }

    /// An extra suspension with no debugger to lift it would leave the program suspended forever,
    /// so it fails the launch, and the program never runs.
    #[test]
    fn a_held_program_suspended_again_without_a_debugger_is_ended() {
        let launched = Launch {
            hold: Some(Ide::SuspendsThenReleases),
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        let error = launched.result.as_ref().err().expect("the launch fails");
        assert!(
            error
                .to_string()
                .contains("expected one suspension before resume, got 2"),
            "{error}"
        );
        assert_ne!(launched.exit_code(), RAN, "the program never ran");
    }

    /// The suspensions a resume may find beyond the launcher's own are a debugger's, and only
    /// while one is attached.
    ///
    /// Each case is the count `ResumeThread` found before lifting one, whether a debugger is
    /// attached, and what the resume made of it.
    #[rstest]
    // Only the launcher's suspension: the program runs.
    #[case::only_ours(1, Debugger::Detached, Resume::LiftedOnlyOurs)]
    // Only the launcher's, under a debugger that has already lifted its own: the program runs.
    #[case::only_ours_while_debugged(1, Debugger::Attached, Resume::LiftedOnlyOurs)]
    // The launcher's plus the attach's: the debugger lifts its own after its first event.
    #[case::the_debuggers_left_to_it(2, Debugger::Attached, Resume::LiftedOnlyOurs)]
    // A second suspension with no debugger to explain it: something else suspended the process.
    #[case::unexplained_second_suspension(2, Debugger::Detached, Resume::Failed)]
    // The thread was already running, so the launcher's suspension is gone.
    #[case::already_running(0, Debugger::Attached, Resume::Failed)]
    // `ResumeThread` itself failed (it returns `u32::MAX`), so nothing was lifted.
    #[case::resume_failed(u32::MAX, Debugger::Attached, Resume::Failed)]
    fn only_a_debugger_explains_more_than_one_suspension(
        #[case] previous: u32,
        #[case] debugger: Debugger,
        #[case] expected: Resume,
    ) {
        let resume = if resumed_only_ours(previous, || debugger == Debugger::Attached) {
            Resume::LiftedOnlyOurs
        } else {
            Resume::Failed
        };

        assert_eq!(resume, expected, "{previous} suspension(s), {debugger:?}");
    }

    /// Whether a debugger is attached to the held program when it's resumed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Debugger {
        Attached,
        Detached,
    }

    /// What a resume made of the suspensions it found.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Resume {
        /// It lifted the launcher's suspension, and any left belong to the debugger.
        LiftedOnlyOurs,
        /// The count can't be explained, so the launch fails.
        Failed,
    }

    /// A program ended while held is not resumed, and its exit is the launch's outcome, not an
    /// error.
    #[test]
    fn a_program_ended_while_held_is_handed_back_as_it_is() {
        let launched = Launch {
            hold: Some(Ide::Kills),
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Ready)
        }
        .run();
        assert!(
            launched.result.is_ok(),
            "launch: {:?}",
            launched.result.as_ref().err()
        );
        assert_eq!(launched.exit_code(), 42, "the program never ran");
    }

    /// What [`fake_monitor`] took.
    struct Taken {
        registration: Registration,
        /// Whether both of the child's readiness events could still be opened when the
        /// registration arrived, before the ack: what the real monitor needs to take a late child
        /// over.
        events_open: bool,
    }

    /// A crash monitor that takes one registration and acknowledges it.
    ///
    /// # Returns
    ///
    /// The monitor's address, and its thread, which hands over what it took, or `None` when
    /// nothing arrived in time.
    fn fake_monitor() -> (String, JoinHandle<Option<Taken>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("address").to_string();
        let monitor = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return None;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("accept: {error}"),
                }
            };
            stream.set_nonblocking(false).expect("blocking");
            let registration = read_registration(&mut stream).expect("registration");
            let events_open = [
                readiness::ready_event_name(registration.pid),
                readiness::failed_event_name(registration.pid),
            ]
            .iter()
            .all(|name| matches!(NamedEvent::open(name), Ok(Some(_))));
            stream.write_all(&[ACK_READY]).expect("ack");
            Some(Taken {
                registration,
                events_open,
            })
        });
        (address, monitor)
    }

    /// A layer that is only late under `exec`, which ends the program, is a slow start: no crash
    /// and no dialog. The launcher finds the monitor in the environment it gave the child.
    #[test]
    fn a_readiness_timeout_that_ends_the_program_is_a_slow_start() {
        let (address, monitor) = fake_monitor();
        let mut launch = Launch {
            policy: LayerFailurePolicy::Terminate,
            ..Launch::new(InjectionMethod::LoadLibrary, Layer::Silent)
        };
        launch
            .environment
            .set(MIRRORD_LAYER_CRASH_MONITOR_ADDR, address);
        let launched = launch.run();
        assert_eq!(launched.creations, 1);

        let taken = monitor
            .join()
            .expect("monitor")
            .expect("the launcher reported to the monitor");
        match taken.registration.init_report {
            Some(InitReport::SlowStart(reason)) => {
                assert!(reason.contains("mirrord ended it"), "{reason}")
            }
            report => panic!("filed {report:?}"),
        }
    }

    /// A late layer in a program that keeps running is not a failure: the launcher hands the
    /// child to the monitor, with its readiness events still open, so the monitor can tell how
    /// its start ends, and the program runs once.
    ///
    /// The cases are the two times a layer loads: before the program runs, or as it starts (IAT
    /// loads as APC does). A load-library load that outlasts stork's own wait takes the same
    /// hand-over. No test here holds a load that long: the payload is a system DLL whose load is
    /// over at once.
    #[rstest]
    // The program runs only once the wait is over, so it can end at once.
    #[case::before_the_program_runs(InjectionMethod::LoadLibrary, "exit 7")]
    // The program runs during the wait, so it has to outlive it.
    #[case::as_the_program_starts(InjectionMethod::Apc, OUTLIVES_THE_WAIT)]
    fn a_late_layer_is_handed_to_the_monitor(
        #[case] method: InjectionMethod,
        #[case] command: &'static str,
    ) {
        let (address, monitor) = fake_monitor();
        let mut launch = Launch {
            command,
            ..Launch::new(method, Layer::Silent)
        };
        launch
            .environment
            .set(MIRRORD_LAYER_CRASH_MONITOR_ADDR, address);
        let launched = launch.run();

        let taken = monitor
            .join()
            .expect("monitor")
            .expect("the launcher reported to the monitor");
        assert!(
            launched.result.is_ok(),
            "{method}: a late layer is not a failed launch: {:?}",
            launched.result.as_ref().err()
        );
        match &taken.registration.init_report {
            Some(InitReport::Late(late)) => assert!(
                late.waited_ms >= LAYER_INIT_TIMEOUT_MS,
                "{method}: the launcher waited its whole timeout first: {late:?}"
            ),
            report => panic!("{method}: handed over nothing, but filed {report:?}"),
        }
        assert!(
            taken.events_open,
            "{method}: the launcher still held the events when the monitor took the child over"
        );
        assert_eq!(
            taken.registration.launch,
            launched
                .child_environment
                .get(MIRRORD_LAYER_LAUNCH_ID)
                .and_then(|launch| launch.parse().ok()),
            "{method}: the hand-over names the child's launch"
        );
        assert_eq!(launched.creations, 1);
        assert_eq!(launched.exit_code(), RAN, "{method}: the program ran once");
    }

    /// Each exit code the loader ends a process with, as `GetExitCodeProcess` reports it, reads
    /// as its own `NTSTATUS` name. The codes are the ones `ntstatus.h` documents.
    #[rstest]
    #[case::invalid_image_format(0xC000_007B, "STATUS_INVALID_IMAGE_FORMAT")]
    #[case::dll_not_found(0xC000_0135, "STATUS_DLL_NOT_FOUND")]
    #[case::ordinal_not_found(0xC000_0138, "STATUS_ORDINAL_NOT_FOUND")]
    #[case::entrypoint_not_found(0xC000_0139, "STATUS_ENTRYPOINT_NOT_FOUND")]
    #[case::dll_init_failed(0xC000_0142, "STATUS_DLL_INIT_FAILED")]
    #[case::invalid_image_hash(0xC000_0428, "STATUS_INVALID_IMAGE_HASH")]
    fn a_loader_exit_code_is_named_after_its_status(#[case] exit_code: u32, #[case] name: &str) {
        assert_eq!(
            loader_status_name(exit_code),
            Some(name),
            "{exit_code:#x} is a loader failure"
        );
    }

    /// An exit code the loader doesn't use has no loader name, so a program's own failure isn't
    /// blamed on loading.
    #[test]
    fn an_ordinary_exit_code_has_no_loader_name() {
        assert_eq!(loader_status_name(1), None);
    }
}
