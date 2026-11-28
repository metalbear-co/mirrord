use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    net::{AddrParseError, SocketAddr},
    ops::Not,
    sync::OnceLock,
};

use itertools::Itertools;
use mirrord_config::{
    LayerConfig, MIRRORD_LAYER_INTPROXY_ADDR, MIRRORD_LAYER_TARGET_CONTAINER_PORTS,
    experimental::ExperimentalConfig,
    feature::{
        env::EnvConfig,
        fs::{FsConfig, FsModeConfig, PREFETCH_TIMEOUT_DEFAULT, READONLY_FILE_BUFFER_DEFAULT},
        network::{
            NetworkConfig,
            incoming::{
                IncomingConfig, IncomingMode as ConfigIncomingMode,
                http_filter::HttpFilterParseError,
            },
            outgoing::OutgoingConfig,
        },
    },
    target::Target,
};
use mirrord_intproxy_protocol::PortSubscription;
use mirrord_protocol::{
    Port,
    tcp::{HttpFilter, MirrorType, StealType},
};
use regex::RegexSet;

use crate::{
    debugger_ports::DebuggerPorts,
    file::{
        filter::{FileFilter, InvalidPatterns},
        mapper::FileRemapper,
    },
    socket::{OutgoingSelector, dns_selector::DnsSelector},
    trace_only::{is_trace_only_mode, modify_config_for_trace_only},
};

// note: pub only for doc purposes, please use setup() in code
pub static SETUP: OnceLock<LayerSetup> = OnceLock::new();

pub fn setup() -> &'static LayerSetup {
    SETUP.get().expect("layer is not initialized")
}

/// Why [`LayerSetup`] could not be built from the resolved configuration.
///
/// The CLI does not check every part of the configuration (the file and unix stream patterns,
/// for one), so a typo can reach the layer. Each message names the setting and the reason, because
/// a layer that fails here often has nothing but this one line to show for it.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("invalid `feature.network.outgoing.unix_streams` regex set: {0}")]
    UnixStreams(#[source] regex::Error),
    #[error("invalid file filter regex set in {0}")]
    FileFilter(#[source] InvalidPatterns),
    #[error("invalid `feature.fs.mapping` pattern: {0}")]
    FileMapping(#[source] regex::Error),
    #[error("invalid `feature.network.outgoing.filter`: {0}")]
    OutgoingFilter(#[from] crate::socket::OutgoingFilterError),
    #[error("invalid `feature.network.dns.filter`: {0}")]
    DnsFilter(#[from] crate::socket::dns_selector::DnsFilterError),
    #[error("missing internal proxy address in {MIRRORD_LAYER_INTPROXY_ADDR}")]
    MissingProxyAddress,
    #[error("malformed internal proxy address {address:?}")]
    MalformedProxyAddress {
        address: String,
        #[source]
        source: AddrParseError,
    },
    #[error("invalid `feature.network.incoming.http_filter`: {0}")]
    HttpFilter(#[source] HttpFilterParseError),
    #[error("the layer setup is already initialized")]
    AlreadyInitialized,
}

/// Initialized LayerSetup from LayerConfig.
///
/// # Panics
///
/// When [`try_init_layer_setup`] fails. For a layer that has nowhere to report the failure; the
/// Windows layer calls [`try_init_layer_setup`] instead, because a panic inside `DllMain` ends the
/// target process.
pub fn init_layer_setup(config: LayerConfig, sip_only: bool) {
    if let Err(error) = try_init_layer_setup(config, sip_only) {
        panic!("layer setup failed: {error}");
    }
}

/// Initialized LayerSetup from LayerConfig, reporting what went wrong instead of panicking.
pub fn try_init_layer_setup(config: LayerConfig, sip_only: bool) -> Result<(), SetupError> {
    try_init_layer_setup_with_debugger_ports(config, sip_only, DebuggerPorts::from_env())
}

/// Initializes the setup like [`try_init_layer_setup`], but with the given ports of the debuggers.
/// A layer that doesn't detect the debuggers from its own process, like the seccomp layer, should
/// call this (see [`DebuggerPorts::from_env_and_command`]).
pub fn try_init_layer_setup_with_debugger_ports(
    mut config: LayerConfig,
    sip_only: bool,
    debugger_ports: DebuggerPorts,
) -> Result<(), SetupError> {
    // Check if we're in trace only mode (no agent)
    let trace_only = is_trace_only_mode();

    if sip_only {
        // we need to hook file access to patch path to our temp bin.
        config.feature.fs = FsConfig {
            mode: FsModeConfig::Local,
            read_write: None,
            read_only: None,
            local: None,
            not_found: None,
            mapping: None,
            readonly_file_buffer: READONLY_FILE_BUFFER_DEFAULT,
            prefetch: None,
            prefetch_timeout: PREFETCH_TIMEOUT_DEFAULT,
        };
    } else {
        if config.target.path.is_none() && config.feature.fs.mode.ne(&FsModeConfig::Local) {
            // Use localwithoverrides on targetless regardless of user config, unless fs-mode is
            // already set to local.
            config.feature.fs.mode = FsModeConfig::LocalWithOverrides;
        }

        // Disable all features that require the agent
        if trace_only {
            modify_config_for_trace_only(&mut config);
        }
    }

    // init setup
    let local_hostname = sip_only || trace_only || !config.feature.hostname;
    let state = LayerSetup::new(config, debugger_ports, local_hostname)?;
    SETUP.set(state).map_err(|_| SetupError::AlreadyInitialized)
}
/// Complete layer setup.
/// Contains [`LayerConfig`] and derived from it structs, which are used in multiple places across
/// the layer.
#[derive(Debug)]
pub struct LayerSetup {
    config: LayerConfig,
    file_filter: FileFilter,
    file_remapper: FileRemapper,
    /// The copies the file hooks serve in place of remote files, for `feature.fs.prefetch`.
    #[cfg(unix)]
    prefetched_files: crate::file::prefetched::PrefetchedFiles,
    debugger_ports: DebuggerPorts,
    remote_unix_streams: RegexSet,
    outgoing_selector: OutgoingSelector,
    dns_selector: DnsSelector,
    proxy_address: SocketAddr,
    incoming_mode: IncomingMode,
    /// Ports declared by the target container, see [`MIRRORD_LAYER_TARGET_CONTAINER_PORTS`].
    ///
    /// Empty when we do not know them.
    target_container_ports: BTreeSet<Port>,
    local_hostname: bool,
    // to be used on macOS to restore env on execv
    #[cfg(target_os = "macos")]
    env_backup: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

impl LayerSetup {
    pub fn new(
        mut config: LayerConfig,
        debugger_ports: DebuggerPorts,
        local_hostname: bool,
    ) -> Result<Self, SetupError> {
        let file_filter =
            FileFilter::try_new(config.feature.fs.clone()).map_err(SetupError::FileFilter)?;
        let file_remapper =
            FileRemapper::try_new(config.feature.fs.mapping.clone().unwrap_or_default())
                .map_err(SetupError::FileMapping)?;
        #[cfg(unix)]
        let prefetched_files = crate::file::prefetched::PrefetchedFiles::new(
            std::env::var_os(mirrord_config::MIRRORD_FS_PREFETCH_DIR).map(std::path::PathBuf::from),
            config.feature.fs.prefetch.as_deref().unwrap_or_default(),
        );

        let remote_unix_streams = config
            .feature
            .network
            .outgoing
            .unix_streams
            .as_deref()
            .map(RegexSet::new)
            .transpose()
            .map_err(SetupError::UnixStreams)?
            .unwrap_or_default();

        let outgoing_selector = OutgoingSelector::new(&config.feature.network.outgoing)?;

        let dns_selector = DnsSelector::try_from(&config.feature.network.dns)?;

        let proxy_address = std::env::var(MIRRORD_LAYER_INTPROXY_ADDR)
            .map_err(|_| SetupError::MissingProxyAddress)?;
        let proxy_address = proxy_address.parse::<SocketAddr>().map_err(|source| {
            SetupError::MalformedProxyAddress {
                address: proxy_address,
                source,
            }
        })?;

        let shared_session_key = config.shared_session_key().map(str::to_owned);
        let incoming_mode = IncomingMode::new(
            &mut config.feature.network.incoming,
            shared_session_key.as_deref(),
        )?;
        // The configuration holds the values of `feature.env.override`, which can be secrets, and
        // the layer's log file goes into crash bundles, so it is only logged at trace.
        tracing::info!(?incoming_mode, "incoming has changed");
        tracing::trace!(?config, "layer configuration");

        let target_container_ports = std::env::var(MIRRORD_LAYER_TARGET_CONTAINER_PORTS)
            .unwrap_or_default()
            .split(',')
            .filter_map(|port| port.trim().parse().ok())
            .collect();

        // Only this process is held or reports `Ready!`, so children must never get these. The
        // layer removes them once it has started (its `ready` module), for the same reason.
        //
        // The names of these variables are UTF-8, but a value may not be, like an inherited
        // `DYLD_INSERT_LIBRARIES` with a path that isn't UTF-8, which the CLI appends the layer to.
        #[cfg(target_os = "macos")]
        let env_backup = std::env::vars_os()
            .filter(|(k, _)| {
                k.to_str().is_some_and(|k| {
                    (k.starts_with("MIRRORD_") || k == "DYLD_INSERT_LIBRARIES")
                        && k != mirrord_config::MIRRORD_LAYER_READY
                        && k != mirrord_config::MIRRORD_LAYER_DEBUG_HOLD
                })
            })
            .collect();

        Ok(Self {
            config,
            file_filter,
            file_remapper,
            #[cfg(unix)]
            prefetched_files,
            debugger_ports,
            remote_unix_streams,
            outgoing_selector,
            dns_selector,
            proxy_address,
            incoming_mode,
            target_container_ports,
            local_hostname,
            #[cfg(target_os = "macos")]
            env_backup,
        })
    }

    pub fn layer_config(&self) -> &LayerConfig {
        &self.config
    }

    pub fn env_config(&self) -> &EnvConfig {
        &self.config.feature.env
    }

    pub fn fs_config(&self) -> &FsConfig {
        &self.config.feature.fs
    }

    pub fn file_filter(&self) -> &FileFilter {
        &self.file_filter
    }

    pub fn file_remapper(&self) -> &FileRemapper {
        &self.file_remapper
    }

    #[cfg(unix)]
    pub fn prefetched_files(&self) -> &crate::file::prefetched::PrefetchedFiles {
        &self.prefetched_files
    }

    pub fn network_config(&self) -> &NetworkConfig {
        &self.config.feature.network
    }

    pub fn incoming_config(&self) -> &IncomingConfig {
        &self.network_config().incoming
    }

    pub fn outgoing_config(&self) -> &OutgoingConfig {
        &self.network_config().outgoing
    }

    pub fn experimental(&self) -> &ExperimentalConfig {
        &self.config.experimental
    }

    pub fn remote_dns_enabled(&self) -> bool {
        self.config.feature.network.dns.enabled
    }

    pub fn targetless(&self) -> bool {
        self.config
            .target
            .path
            .as_ref()
            .map(|path| matches!(path, Target::Targetless))
            .unwrap_or(true)
    }

    #[cfg(target_os = "macos")]
    pub fn sip_binaries(&self) -> Vec<String> {
        self.config
            .sip_binaries
            .as_deref()
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    pub fn skip_patch_binaries(&self) -> Vec<String> {
        self.config.skip_sip.to_vec()
    }

    pub fn is_debugger_port(&self, addr: &SocketAddr) -> bool {
        self.debugger_ports.contains(addr)
    }

    /// Whether a connection to `address` stays local because of its port, whatever
    /// `feature.network.outgoing.filter` says. This is the case for port 0, and for a port of a
    /// debugger (see [`Self::is_debugger_port`]) except 50000 and 50001, which sidecar containers
    /// commonly use.
    pub fn ignores_outgoing_port(&self, address: &SocketAddr) -> bool {
        address.port() == 0
            || (!matches!(address.port(), 50000 | 50001) && self.is_debugger_port(address))
    }

    /// Whether binding a socket to `address` keeps the socket out of the incoming traffic, so that
    /// `listen` subscribes no port, unless `feature.network.incoming.listen_ports` lists the port.
    ///
    /// A bind is ignored when `ignore_localhost` is on and the address is a loopback one, when the
    /// port is a debugger's (see [`Self::is_debugger_port`]), or when `ignore_ports` lists the
    /// port. A bind of a TCP socket (`tcp`) is also ignored when the port is 0, or when `ports` is
    /// set and doesn't list the port that `port_mapping` maps the port to.
    pub fn ignores_incoming_bind(&self, address: &SocketAddr, tcp: bool) -> bool {
        let incoming = self.incoming_config();
        let port = address.port();
        let remote_port = incoming
            .port_mapping
            .get_by_left(&port)
            .copied()
            .unwrap_or(port);
        let ignored_tcp_port = port == 0
            || incoming
                .ports
                .as_ref()
                .is_some_and(|ports| !ports.contains(&remote_port));

        (incoming.ignore_localhost && address.ip().is_loopback())
            || (tcp && ignored_tcp_port)
            || self.is_debugger_port(address)
            || incoming.ignore_ports.contains(&port)
    }

    /// Whether the layer handles the incoming traffic: the incoming mode isn't `off`, and the run
    /// has a target. No service exposes a targetless agent, so a targetless run keeps its
    /// listeners local.
    pub fn handles_incoming(&self) -> bool {
        !self.incoming_config().mode.is_off() && !self.targetless()
    }

    pub fn outgoing_selector(&self) -> &OutgoingSelector {
        &self.outgoing_selector
    }

    pub fn dns_selector(&self) -> &DnsSelector {
        &self.dns_selector
    }

    pub fn remote_unix_streams(&self) -> &RegexSet {
        &self.remote_unix_streams
    }

    pub fn proxy_address(&self) -> SocketAddr {
        self.proxy_address
    }

    pub fn incoming_mode(&self) -> &IncomingMode {
        &self.incoming_mode
    }

    /// Prints to stderr, not `tracing`: the layer logs nothing unless `MIRRORD_LOG` is set.
    pub fn warn_if_port_not_in_target(&self, local_port: Port, remote_port: Port) {
        let Some(warning) = self.port_not_in_target(local_port, remote_port) else {
            return;
        };

        // Reached from the `listen` hook, so this must not touch Rust's thread state on Windows.
        crate::logging::report_to_stderr(format_args!("mirrord: {warning}"));
    }

    /// The warning to show when a listener on `local_port` subscribed the target's port
    /// `remote_port`, and the target container doesn't declare `remote_port`. Returns [`None`]
    /// when the container declares the port, or when the container's ports aren't known.
    pub fn port_not_in_target(
        &self,
        local_port: Port,
        remote_port: Port,
    ) -> Option<PortNotInTarget<'_>> {
        let example_port = *self.target_container_ports.first()?;
        // The Windows layer subscribes also sockets bound to port 0. For these, the OS picks the
        // local port, so we cannot suggest a correct `port_mapping`.
        if local_port == 0 || self.target_container_ports.contains(&remote_port) {
            return None;
        }

        Some(PortNotInTarget {
            local_port,
            remote_port,
            example_port,
            declared_ports: &self.target_container_ports,
        })
    }

    pub fn local_hostname(&self) -> bool {
        self.local_hostname
    }

    #[cfg(target_os = "macos")]
    pub fn env_backup(&self) -> &[(std::ffi::OsString, std::ffi::OsString)] {
        &self.env_backup
    }

    // Hook control methods for configuration-based hook enablement

    /// Check if file system hooks should be enabled based on configuration
    pub fn fs_hooks_enabled(&self) -> bool {
        !matches!(self.config.feature.fs.mode, FsModeConfig::Local)
    }

    /// Check if socket hooks should be enabled based on configuration
    pub fn socket_hooks_enabled(&self) -> bool {
        self.config.feature.network.incoming.mode != ConfigIncomingMode::Off
            || self.outgoing_config().tcp
            || self.outgoing_config().udp
    }

    /// Check if DNS hooks should be enabled based on configuration
    pub fn dns_hooks_enabled(&self) -> bool {
        self.remote_dns_enabled()
    }

    /// Check if process hooks should be enabled (always true for Windows)
    #[cfg(windows)]
    pub fn process_hooks_enabled(&self) -> bool {
        // Process hooks always needed for Windows DLL injection
        true
    }
}

/// The warning about a subscribed port that the target container doesn't declare, see
/// [`LayerSetup::port_not_in_target`]. Its [`Display`](fmt::Display) is the message, without the
/// `mirrord: ` prefix.
#[derive(Debug)]
pub struct PortNotInTarget<'a> {
    local_port: Port,
    remote_port: Port,
    example_port: Port,
    declared_ports: &'a BTreeSet<Port>,
}

impl fmt::Display for PortNotInTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            local_port,
            remote_port,
            example_port,
            declared_ports,
        } = self;
        write!(
            f,
            "your application listens on port {local_port}, so mirrord subscribed to port \
            {remote_port} of the target. The target container does not declare port \
            {remote_port}, it declares only these ports: {}. Traffic may not reach your \
            application. If the target container uses a different port than your application, \
            set `feature.network.incoming.port_mapping` in the mirrord config, for example: \
            `[[{local_port}, {example_port}]]`.",
            declared_ports.iter().format(", ")
        )
    }
}

/// Settings for handling HTTP feature.
#[derive(Debug)]
pub struct HttpSettings {
    /// The HTTP filter to use.
    pub filter: HttpFilter,
    /// Ports to filter HTTP on. `None` means we filter on all ports.
    pub ports: Option<HashSet<Port>>,
}

#[derive(Debug)]
pub struct IncomingMode {
    pub steal: bool,
    pub http_settings: Option<HttpSettings>,
}

impl IncomingMode {
    /// Creates a new instance from the given [`IncomingConfig`].
    /// # Params
    ///
    /// * `config` - [`IncomingConfig`] is taken as `&mut` due to `add_probe_ports_to_http_ports`.
    /// * `shared_session_key` - [`LayerConfig::shared_session_key`], which the filter matches in
    ///   addition to the configured one.
    pub fn new(
        config: &mut IncomingConfig,
        shared_session_key: Option<&str>,
    ) -> Result<Self, SetupError> {
        let http_settings = (config.http_filter.is_filter_set() || shared_session_key.is_some())
            .then(|| {
                let ports = config
                    .http_filter
                    .ports
                    .as_ref()
                    .cloned()
                    .map(HashSet::from);

                let filter = match shared_session_key {
                    Some(key) => config.http_filter.for_shared_session(key),
                    None => config.http_filter.as_protocol_http_filter(),
                }
                .map_err(SetupError::HttpFilter)?;

                Ok::<_, SetupError>(HttpSettings { filter, ports })
            })
            .transpose()?;

        Ok(Self {
            steal: config.is_steal(),
            http_settings,
        })
    }

    /// Returns [`PortSubscription`] request to be used for the given port.
    pub fn subscription(&self, port: Port) -> PortSubscription {
        if self.steal {
            let steal_type = match &self.http_settings {
                None => StealType::All(port),
                Some(settings) => {
                    if settings
                        .ports
                        .as_ref()
                        .is_some_and(|p| p.contains(&port).not())
                    {
                        StealType::All(port)
                    } else {
                        StealType::FilteredHttpEx(port, settings.filter.clone())
                    }
                }
            };
            PortSubscription::Steal(steal_type)
        } else {
            let mirror_type = match &self.http_settings {
                None => MirrorType::All(port),
                Some(settings) => {
                    if settings
                        .ports
                        .as_ref()
                        .is_some_and(|p| p.contains(&port).not())
                    {
                        MirrorType::All(port)
                    } else {
                        MirrorType::FilteredHttp(port, settings.filter.clone())
                    }
                }
            };
            PortSubscription::Mirror(mirror_type)
        }
    }
}

/// Helper trait for network hook decisions
#[cfg(windows)]
pub trait NetworkHookConfig {
    fn requires_incoming_hooks(&self) -> bool;
    fn requires_outgoing_hooks(&self) -> bool;
    fn requires_tcp_hooks(&self) -> bool;
    fn requires_udp_hooks(&self) -> bool;
}

#[cfg(windows)]
impl NetworkHookConfig for NetworkConfig {
    fn requires_incoming_hooks(&self) -> bool {
        self.incoming.mode != ConfigIncomingMode::Off
    }

    fn requires_outgoing_hooks(&self) -> bool {
        self.outgoing.tcp || self.outgoing.udp
    }

    fn requires_tcp_hooks(&self) -> bool {
        self.outgoing.tcp
    }

    fn requires_udp_hooks(&self) -> bool {
        self.outgoing.udp
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mirrord_config::{config::ConfigContext, util::VecOrSingle};

    use super::*;

    fn default_config() -> LayerConfig {
        LayerConfig::resolve(&mut ConfigContext::default()).expect("the default config resolves")
    }

    /// The Windows layer builds its setup inside `DllMain`, where a panic cannot be recovered
    /// from cleanly, so a bad pattern in an inherited configuration has to come back as an error.
    #[test]
    fn an_invalid_pattern_is_an_error_not_a_panic() {
        let mut config = default_config();
        config.feature.fs.read_write = Some(VecOrSingle::Single("(unclosed".to_owned()));
        let result = LayerSetup::new(config, DebuggerPorts::from_env(), false);
        assert!(
            matches!(result, Err(SetupError::FileFilter(_))),
            "{result:?}"
        );
        let message = result.err().unwrap().to_string();
        assert!(
            message.contains("feature.fs.read_write") && message.contains("unclosed group"),
            "the message names the list and the reason: {message}"
        );

        let mut config = default_config();
        config.feature.fs.mapping =
            Some(HashMap::from([("(unclosed".to_owned(), "/tmp".to_owned())]));
        let result = LayerSetup::new(config, DebuggerPorts::from_env(), false);
        assert!(
            matches!(result, Err(SetupError::FileMapping(_))),
            "{result:?}"
        );
        let message = result.err().unwrap().to_string();
        assert!(
            message.contains("feature.fs.mapping") && message.contains("unclosed group"),
            "the message names the list and the reason: {message}"
        );
    }
}
