use std::{
    ffi::OsString,
    fmt::{self, Display},
};

use mirrord_config::LayerConfig;
use mirrord_intproxy_protocol::ProcessInfo;
use mirrord_layer_lib::{error::LayerError, skip};
use tracing::trace;

/// Credentials of the process the layer is injected into.
#[derive(Debug)]
pub struct ExecuteArgs {
    /// Executable file name, for example `x86_64-linux-gnu-ld.bfd`.
    exec_name: String,
    /// Last part of the process name as seen in the arguments, for example `ld` extracted from
    /// `/usr/bin/ld`.
    invoked_as: String,
    /// Executable arguments
    pub(crate) args: Vec<OsString>,
}

impl ExecuteArgs {
    /// Creates a new instance of this struct using [`std::env::current_exe`] and
    /// [`std::env::args`].
    pub(crate) fn from_env() -> Result<Self, LayerError> {
        let exec_name = std::env::current_exe()
            .ok()
            .and_then(|arg| {
                arg.file_name()
                    .and_then(|os_str| os_str.to_str())
                    .map(String::from)
            })
            .ok_or(LayerError::NoProcessFound)?;

        let args = std::env::args_os().collect();
        let invoked_as = std::env::args()
            .next()
            .as_ref()
            .and_then(|arg| arg.rsplit('/').next())
            .ok_or(LayerError::NoProcessFound)?
            .to_owned();

        Ok(Self {
            exec_name,
            invoked_as,
            args,
        })
    }

    #[cfg(target_os = "macos")]
    pub fn ends_with(&self, suffix: &str) -> bool {
        self.exec_name.ends_with(suffix) || self.invoked_as.ends_with(suffix)
    }

    /// Determine the [`LoadType`] for this process.
    pub fn load_type(&self, config: &LayerConfig) -> LoadType {
        if skip::should_load_with(&self.exec_name, &self.invoked_as, config) {
            trace!("Loading into process: {self}.");
            LoadType::Full
        } else {
            #[cfg(target_os = "macos")]
            if sip::is_sip_only(self, config.skip_extra_build_tools.as_deref()) {
                trace!("Loading into process: {self}, but only hooking exec/spawn.");
                return LoadType::SIPOnly;
            }

            trace!("Not loading into process: {self}.");
            LoadType::Skip
        }
    }

    pub(crate) fn to_process_info(&self, config: &LayerConfig) -> ProcessInfo {
        ProcessInfo {
            pid: nix::unistd::getpid().as_raw(),
            parent_pid: nix::unistd::getppid().as_raw(),
            name: self.exec_name.clone(),
            cmdline: self
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().to_string())
                .collect(),
            loaded: matches!(self.load_type(config), LoadType::Full),
        }
    }
}

impl Display for ExecuteArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} invoked as {}", self.exec_name, self.invoked_as)
    }
}

/// For processes that spawn other processes and also specified in `MIRRORD_SKIP_PROCESSES` list we
/// should patch sip for the spawned instances, curretly limiting to list from
/// `SIP_ONLY_PROCESSES`
#[cfg(target_os = "macos")]
mod sip {
    use std::{collections::HashSet, sync::LazyLock};

    use super::*;

    static SIP_ONLY_PROCESSES: LazyLock<HashSet<&str>> =
        LazyLock::new(|| HashSet::from(["sh", "bash", "env", "go", "dlv"]));

    pub fn is_sip_only(
        given_process: &ExecuteArgs,
        skip_extra_build_tools: Option<&[String]>,
    ) -> bool {
        skip::is_build_tool(
            &given_process.exec_name,
            &given_process.invoked_as,
            skip_extra_build_tools,
        ) || SIP_ONLY_PROCESSES.contains(given_process.exec_name.as_str())
            || SIP_ONLY_PROCESSES.contains(given_process.invoked_as.as_str())
    }
}

/// Load Type of mirrord-layer
pub enum LoadType {
    /// Mirrord is loaded fully and layer should connect to agent
    Full,

    /// Only load sip patch required hooks
    #[cfg(target_os = "macos")]
    SIPOnly,

    /// Skip on current process, make only a dummy connection to the internal proxy (to prevent
    /// timeouts)
    Skip,
}
