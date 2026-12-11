use mirrord_config_derive::MirrordConfig;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    config::source::MirrordConfigSource,
    logfile_path::{Intproxy, LogDestinationConfig},
};

/// Environment variable we use to notify the internal proxy that it runs in a sidecar container.
///
/// If the internal proxy runs as a sidecar container, this variable should be set to `true`.
///
/// This affects how the internal proxy reads the [`LayerConfig`](crate::LayerConfig)
/// and handles logs.
pub const MIRRORD_INTPROXY_CONTAINER_MODE_ENV: &str = "MIRRORD_INTPROXY_CONTAINER_MODE";

/// Filter directive for the kube client's request lines: `requesting` when a request goes out and
/// `stream closed` when its response ends, each inside a span with the method and URL.
///
/// On Windows the log files keep them by default, because they are what tells time spent getting
/// credentials apart from time spent waiting on the cluster.
pub const KUBE_REQUESTS_LOG_DIRECTIVE: &str = "kube_client::client::builder=debug";

/// [`InternalProxyConfig::log_level`] when the user sets none: on Windows it also keeps the kube
/// client's request lines ([`KUBE_REQUESTS_LOG_DIRECTIVE`]).
fn default_log_level() -> String {
    if cfg!(windows) {
        format!("mirrord=info,{KUBE_REQUESTS_LOG_DIRECTIVE},warn")
    } else {
        "mirrord=info,warn".to_owned()
    }
}

/// Configuration for the internal proxy mirrord spawns for each local mirrord session
/// that local layers use to connect to the remote agent
///
/// This is seldom used, but if you get `ConnectionRefused` errors, you might
/// want to increase the timeouts a bit.
///
/// ```json
/// {
///   "internal_proxy": {
///     "start_idle_timeout": 30,
///     "idle_timeout": 5
///   }
/// }
/// ```
#[derive(MirrordConfig, Clone, Debug, Serialize, Deserialize, PartialEq)]
#[config(map_to = "InternalProxyFileConfig", derive = "JsonSchema, Serialize")]
#[cfg_attr(test, config(derive = "PartialEq"))]
pub struct InternalProxyConfig {
    /// ### internal_proxy.start_idle_timeout {#internal_proxy-start_idle_timeout}
    ///
    /// How much time to wait for the first connection to the proxy in seconds.
    ///
    /// Defaults to 60. When an IDE extension starts mirrord, the proxy instead waits for the
    /// first connection for as long as the session lasts, since the IDE may build the
    /// application before starting it.
    ///
    /// Common cases would be running with dlv or any other debugger, which sets a breakpoint
    /// on process execution, delaying the layer startup and connection to proxy.
    ///
    /// ```json
    /// {
    ///   "internal_proxy": {
    ///     "start_idle_timeout": 60
    ///   }
    /// }
    /// ```
    pub start_idle_timeout: Option<u64>,

    /// ### internal_proxy.idle_timeout {#internal_proxy-idle_timeout}
    ///
    /// How much time to wait while we don't have any active connections before exiting.
    ///
    /// Common cases would be running a chain of processes that skip using the layer
    /// and don't connect to the proxy.
    ///
    /// ```json
    /// {
    ///   "internal_proxy": {
    ///     "idle_timeout": 30
    ///   }
    /// }
    /// ```
    #[config(default = 5)]
    pub idle_timeout: u64,

    /// <!--${internal}-->
    ///
    /// Sometimes the cpu is too busy with other tasks and the internal proxy sockets end
    /// up timing out. It's set at a ridiculous high value to prevent this from happening
    /// when a user hits a breakpoint while debugging, and stays stopped for a while, which
    /// sometimes results in mirrord not working when they resume.
    ///
    /// ```json
    /// {
    ///   "internal_proxy": {
    ///     "socket_timeout": 31536000
    ///   }
    /// }
    /// ```
    #[config(default = 31536000)]
    pub socket_timeout: u64,

    /// ### internal_proxy.ping_interval {#internal_proxy-ping_interval}
    ///
    /// How often the internal proxy should ping the agent connection, in seconds.
    ///
    /// Smaller values detect dropped operator connections faster, at the cost of more frequent
    /// ping traffic.
    ///
    /// ```json
    /// {
    ///   "internal_proxy": {
    ///     "ping_interval": 5
    ///   }
    /// }
    /// ```
    #[config(default = 30)]
    pub ping_interval: u64,

    /// ### internal_proxy.log_level {#internal_proxy-log_level}
    ///
    /// Set the log level for the internal proxy.
    ///
    /// The value should follow the RUST_LOG convention (i.e `mirrord=trace`).
    ///
    /// Defaults to `mirrord=info,warn`, and on Windows to
    /// `mirrord=info,kube_client::client::builder=debug,warn`. The kube client's `debug` lines say
    /// when each request to the cluster goes out and when its response ends, with the request's
    /// method and URL.
    #[config(default = default_log_level())]
    pub log_level: String,

    /// ### internal_proxy.log_destination {#internal_proxy-log_destination}
    ///
    /// Set the log destination for the internal proxy.
    ///
    /// 1. If the provided path ends with a separator (`/` on UNIX, `\` on Windows), it will be
    ///    treated as a path to directory where the log file should be created.
    /// 2. Otherwise, if the path exists, mirrord will check if it's a directory or not.
    /// 3. Otherwise, it will be treated as a path to the log file.
    ///
    /// mirrord will auto create all parent directories.
    ///
    /// Defaults to a randomized path inside the temporary directory.
    #[config(default, nested)]
    pub log_destination: LogDestinationConfig<Intproxy>,

    /// ### internal_proxy.json_log {#internal_proxy-json_log}
    ///
    /// Whether the proxy should output logs in JSON format. If false, logs are output in
    /// human-readable format.
    ///
    /// Defaults to true.
    #[config(default = true)]
    pub json_log: bool,

    /// ### internal_proxy.process_logging_interval {#internal_proxy-process_logging_interval}
    ///
    /// How often to log information about connected processes in seconds.
    ///
    /// This feature logs details about processes that are currently connected to the internal
    /// proxy, including their PID, process name, command line, and connection status.
    ///
    /// ```json
    /// {
    ///   "internal_proxy": {
    ///     "process_logging_interval": 60
    ///   }
    /// }
    /// ```
    #[config(default = 60)]
    pub process_logging_interval: u64,
}

impl InternalProxyConfig {
    /// [`Self::start_idle_timeout`] when it is unset and no IDE extension started mirrord.
    pub const DEFAULT_START_IDLE_TIMEOUT: u64 = 60;

    /// Makes an unset [`Self::start_idle_timeout`] wait for the first connection for as long as
    /// the session lasts.
    pub fn wait_indefinitely_by_default(&mut self) {
        self.start_idle_timeout.get_or_insert(u64::MAX);
    }
}
