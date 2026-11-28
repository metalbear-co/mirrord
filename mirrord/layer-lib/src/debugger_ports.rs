use std::{
    env,
    ffi::OsStr,
    fmt, fs, io, mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::RangeInclusive,
    path::Path,
    str::FromStr,
};

use http::Uri;

/// Environment variable used to tell the layer that it should dynamically detect the local
/// port used by the given debugger. Value passed through this variable should parse into
/// [`DebuggerType`]. Used when injecting the layer through IDE, because the debugger port is chosen
/// dynamically.
///
/// When a debugger port is detected this way, the layer removes this variable and sets
/// [`MIRRORD_IGNORE_DEBUGGER_PORTS_ENV`] for child processes.
pub const MIRRORD_DETECT_DEBUGGER_PORT_ENV: &str = "MIRRORD_DETECT_DEBUGGER_PORT";

/// Environment variable used to tell the layer that it should ignore certain local ports that may
/// be used by the debugger. Used when injecting the layer through IDE. This setting will be ignored
/// if the layer successfully detects the port at runtime, see [`MIRRORD_DETECT_DEBUGGER_PORT_ENV`].
///
/// Value passed through this variable can represent a single port like '12233', a range of ports
/// like '12233-13000' or multiple individual ports like '12233,13344,14455'
pub const MIRRORD_IGNORE_DEBUGGER_PORTS_ENV: &str = "MIRRORD_IGNORE_DEBUGGER_PORTS";

/// Environment variable set by JetBrains IDEs, holding the port the IDE itself listens on for the
/// debugger handshake. The debugged process connects *out* to it, so that connection must stay
/// local rather than being routed to the cluster.
///
/// Read directly because guessing does not work. The IntelliJ plugin passes a hardcoded
/// `MIRRORD_IGNORE_DEBUGGER_PORTS=35000-65535`, but this is an ephemeral port, and the Linux
/// ephemeral range starts at 32768 -- so roughly 8% of runs picked a port below the range and the
/// debugger silently failed to attach with `ECONNRESET`. Detection through
/// [`MIRRORD_DETECT_DEBUGGER_PORT_ENV`] does not cover it either: for Node the IDE sets
/// `NODE_OPTIONS=--require .../debugConnector.js` rather than `--inspect`, and the port it would
/// find is the *inspector* port, not this one.
pub const JB_IDE_PORT_ENV: &str = "JB_IDE_PORT";

/// The default port used by node's --inspect debugger from the
/// [node documentation](https://nodejs.org/en/learn/getting-started/debugging#enable-inspector)
pub const NODE_INSPECTOR_DEFAULT_PORT: u16 = 9229;

/// Type of debugger which is used to run the user's processes.
/// Determines the way we parse the command line arguments the debugger's port.
/// Logic of processing the arguments is based on examples taken from the IDEs.
#[derive(Debug, Clone, Copy)]
pub enum DebuggerType {
    /// An implementation of the [Debug Adapter Protocol](https://microsoft.github.io/debug-adapter-protocol/) for Python 3.
    /// Used in VS Code.
    ///
    /// Command used to invoke this debugger looked like either:
    /// `/path/to/python -X frozen_modules=off /path/to/vscode/extensions/debugpy --connect
    /// 127.0.0.1:57141 --configure-qt none --adapter-access-token
    /// c2d745556a5a571d09dbf9c14af2898b3d6c174597d6b7198d9d30c105d5ab24 /path/to/script.py`
    ///
    /// or in older versions:
    /// `/path/to/python /path/to/vscode/extensions/debugpy --connect
    /// 127.0.0.1:57141 --configure-qt none --adapter-access-token
    /// c2d745556a5a571d09dbf9c14af2898b3d6c174597d6b7198d9d30c105d5ab24 /path/to/script.py`
    ///
    /// Port would not be extracted from a command like `/path/to/python /path/to/script.py ...`
    /// (debugger name missing) or `/path/to/python /path/to/vscode/extensions/debugpy
    /// /path/to/script.py` (socket missing).
    DebugPy,
    /// Used in PyCharm.
    ///
    /// Command used to invoke this debugger looks like
    /// `/path/to/python /path/to/pycharm/plugins/pydevd.py --multiprocess --qt-support=auto
    /// --client 127.0.0.1 --port 32845 --file /path/to/script.py`
    ///
    /// The script is searched for anywhere in the arguments, not at a fixed position. Recent
    /// PyCharm builds insert interpreter options first, for example
    /// `/path/to/python -X pycache_prefix=/tmp/... /path/to/pydevd.py --client 127.0.0.1
    /// --port 33533 --file ...`, which put `-X` where the script used to be.
    ///
    /// Port is not extracted from a command like `/path/to/python /path/to/script.py ...`
    /// (debugger name missing) or `/path/to/pycharm/plugins/pydevd.py ...` (python invocation
    /// missing) or `/path/to/python /path/to/pycharm/plugins/pydevd.py --client 127.0.0.1 ...`
    /// (port missing).
    PyDevD,
    /// Used in Rider.
    ///
    /// Command used to invoke this debugger looked like
    /// `/path/to/rider/lib/ReSharperHost/linux-x64/dotnet/dotnet exec
    /// /path/to/rider/lib/ReSharperHost/JetBrains.Debugger.Worker.exe --mode=client
    /// --frontend-port=36977 ...`.
    ///
    /// Port would not be extracted from a command like
    /// `/some/executable exec /path/to/rider/lib/ReSharperHost/JetBrains.Debugger.Worker.exe
    /// --mode=client --frontend-port=36977 ...` (dotnet executable missing) or
    /// `/path/to/rider/lib/ ReSharperHost/linux-x64/dotnet/dotnet exec --mode=client
    /// --frontend-port=36977 ...` (debugger missing) or
    /// `/path/to/rider/lib/ReSharperHost/linux-x64/dotnet/dotnet exec /path/to/rider/lib/
    /// ReSharperHost/JetBrains.Debugger.Worker.exe --mode=client ...` (port missing).
    ReSharper,
    /// Used in both VSCode and IDEA when debugging java applications.
    ///
    /// Command on VSCode and macOS looks like
    /// /Users/meee/Library/Java/JavaVirtualMachines/corretto-17.0.4.1/Contents/Home/bin/java
    /// -agentlib:jdwp=transport=dt_socket,server=n,susp end=y,address=localhost:54898
    /// @/var/folders/2h/fn_s1t8n0cqfc9x71yq845m40000gn/T/cp_dikq30ybalqwcehe333w2xxhd.argfile
    /// com.example.demo.DemoApplication
    JavaAgent,
    /// Used in node applications, the flags `--inspect`, `--inspect-brk` and `--inspect-wait`
    /// invoke the inspector (`--inspect-port` only sets the port). They're taken from all of:
    ///
    /// 1. The NODE_OPTIONS env var: "--require=/Path/to/thing --inspect-publish-uid=http
    ///    --max-old-space-size=9216 --enable-source-maps --inspect=9994"
    ///
    /// 2. The command line when `argv[0]` is node: `/path/to/node -r /path/to/register
    ///    --inspect=localhost:9229 dist/main.js`
    ///
    /// 3. The NODE_INSPECTOR_INFO env var: {"ipcAddress":"/Path/to/thing","pid":"75321",...
    ///    "inspectorURL":"ws://127.0.0.1:9229/8decd19b-8ea8-45f4-bf72-095ddbdad103"}
    NodeInspector,
}

impl FromStr for DebuggerType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "debugpy" => Ok(Self::DebugPy),
            "pydevd" => Ok(Self::PyDevD),
            "resharper" => Ok(Self::ReSharper),
            "javaagent" => Ok(Self::JavaAgent),
            "nodeinspector" => Ok(Self::NodeInspector),
            _ => Err(format!("invalid debugger type: {s}")),
        }
    }
}

impl fmt::Display for DebuggerType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                DebuggerType::DebugPy => "debugpy",
                DebuggerType::PyDevD => "pydevd",
                DebuggerType::ReSharper => "resharper",
                DebuggerType::JavaAgent => "javaagent",
                DebuggerType::NodeInspector => "nodeinspector",
            }
        )
    }
}

impl DebuggerType {
    /// Retrieves the port used by debugger of this type from the command.
    /// May return multiple ports when using the inspect flags with node.
    /// Also returns the value to set into MIRRORD_DETECT_DEBUGGER_PORT_ENV, if any
    fn get_ports<F: FnMut(&str) -> Option<String>>(
        self,
        args: &[String],
        mut get_env: F,
    ) -> (Vec<u16>, Option<DebuggerType>) {
        let ports = match self {
            Self::DebugPy => {
                let is_python = args
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default()
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .starts_with("py");
                let runs_debugpy = if args.get(1).map(String::as_str).unwrap_or_default().starts_with("-X") {
                    args.get(3).map(String::as_str).unwrap_or_default().ends_with("debugpy") // newer args layout
                } else {
                    args.get(1).map(String::as_str).unwrap_or_default().ends_with("debugpy") // older args layout
                };

                if is_python && runs_debugpy {
                    args.windows(2).find_map(|window| match window {
                        [opt, val] if opt == "--connect" => val.parse::<SocketAddr>().ok(),
                        _ => None,
                    })
                } else {
                    None
                }
                .into_iter()
                .collect::<Vec<_>>()
            }
            Self::PyDevD => {
                let is_python = args
                    .first()
                    .map(String::as_str)
                    .unwrap_or_default()
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
                    .starts_with("py");
                // Search every argument because PyCharm can place interpreter options such as
                // `-X pycache_prefix=...` before the debugger script.
                let runs_pydevd = args
                    .iter()
                    .skip(1)
                    .any(|arg| arg.rsplit('/').next().unwrap_or_default().contains("pydevd"));

                if is_python && runs_pydevd {
                    let client = args.windows(2).find_map(|window| match window {
                        [opt, val] if opt == "--client" => val.parse::<IpAddr>().ok(),
                        _ => None,
                    });
                    let port = args.windows(2).find_map(|window| match window {
                        [opt, val] if opt == "--port" => val.parse::<u16>().ok(),
                        _ => None,
                    });

                    if let (Some(client), Some(port)) = (client, port) {
                        SocketAddr::new(client, port).into()
                    } else {
                        None
                    }
                } else {
                    None
                }
                .into_iter()
                .collect::<Vec<_>>()
            }
            Self::ReSharper => {
                let is_dotnet = args.first().map(String::as_str).unwrap_or_default().ends_with("dotnet");
                let runs_debugger = args.get(2).map(String::as_str).unwrap_or_default().contains("Debugger");

                if is_dotnet && runs_debugger {
                    args.iter()
                        .find_map(|arg| arg.strip_prefix("--frontend-port="))
                        .and_then(|port| port.parse::<u16>().ok())
                        .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                } else {
                    None
                }
                .into_iter()
                .collect::<Vec<_>>()
            }
            Self::JavaAgent => {
                let is_java = args.first().map(String::as_str).is_some_and(is_java_launcher);

                if is_java {
                    args.iter()
                        .find_map(|arg| arg.strip_prefix("-agentlib:jdwp=transport=dt_socket"))
                        .and_then(|agent_lib_args| {
                            agent_lib_args
                                .split(',')
                                .find_map(|arg| arg.strip_prefix("address="))
                        })
                        .and_then(|full_address| full_address.split(':').next_back())
                        .and_then(|port| port.parse::<u16>().ok())
                        .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
                } else {
                    None
                }
                .into_iter()
                .collect::<Vec<_>>()
            }
            Self::NodeInspector => {
                let options = get_env("NODE_OPTIONS").unwrap_or_default();

                // Flags passed directly to node, e.g. `node --inspect=localhost:9229 main.js`.
                let args: &[String] = match args.split_first() {
                    Some((arg0, rest)) if is_node_executable(arg0) => rest,
                    _ => &[],
                };

                // NODE_OPTIONS goes first because node reads it before the command line. The
                // order matters: when the port is set more than once, the last one wins.
                let from_flags = node_inspector_port(
                    options
                        .split_ascii_whitespace()
                        .chain(args.iter().map(String::as_str)),
                );

                // Set by VS Code's js-debug for its watchdog process, which connects to the
                // inspector of the process being debugged.
                let from_info = get_env("NODE_INSPECTOR_INFO")
                    .and_then(|value| node_inspector_info_port(&value));

                from_flags
                    .into_iter()
                    .chain(from_info)
                    .map(|port| SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port))
                    .collect::<Vec<_>>()
            }
        }.iter().filter_map(|addr| match addr.ip() {
            IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST) => Some(addr.port()),
            other => {
                tracing::debug!(
                    "Debugger uses a remote socket address {other}! This case is not yet handled properly.",
                );
                None
            }
        })
        .collect::<Vec<u16>>();

        let next_type = match self {
            // node may require several rounds of port ignoring when used in the VSCode plugin
            DebuggerType::NodeInspector => Some(DebuggerType::NodeInspector),
            _ => None,
        };
        (ports, next_type)
    }
}

fn is_node_executable(arg0: &str) -> bool {
    let file_name = arg0.rsplit(['/', '\\']).next().unwrap_or(arg0);
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);

    stem.eq_ignore_ascii_case("node")
}

/// Port of the node inspector enabled by the given node flags, if any.
///
/// Only when one of `INSPECT_FLAGS` is found, inspector is enabled. Setting `--inspect-port` alone
/// takes no effect.
///
/// If inspect flag value does not contain port number, we use default node inspector port
/// unless the port is set separately by `--inspect-port`.
///
/// If port is set more then once in `flags`, the last one is taken.
fn node_inspector_port<'a>(flags: impl IntoIterator<Item = &'a str>) -> Option<u16> {
    const INSPECT_FLAGS: [&str; 3] = ["--inspect", "--inspect-brk", "--inspect-wait"];

    let mut enabled = false;
    let mut port = NODE_INSPECTOR_DEFAULT_PORT;

    let mut flags = flags.into_iter();
    while let Some(flag) = flags.next() {
        let (name, address) = match flag.split_once('=') {
            Some((name, address)) => (name, Some(address)),
            // `--inspect-port` can take the next argument as its value
            None if flag == "--inspect-port" => (flag, flags.next()),
            None => (flag, None),
        };

        if INSPECT_FLAGS.contains(&name) {
            enabled = true;
        } else if name != "--inspect-port" {
            continue;
        }

        if let Some(address_port) = address.and_then(node_inspect_address_port) {
            port = address_port;
        }
    }

    (enabled && port != 0).then_some(port)
}

/// Port of a node inspector flag's `[host:]port` value, following node's `SplitHostPort`:
/// `9229`, `localhost:9229` and `[::1]:9229` give their port, and a value with only a host,
/// e.g. `localhost` or `[::1]`, gives the default port.
fn node_inspect_address_port(address: &str) -> Option<u16> {
    match address.rsplit_once(':') {
        Some((_, port)) if !address.ends_with(']') => port.parse().ok(),
        _ if address.bytes().all(|b| b.is_ascii_digit()) => address.parse().ok(),
        _ => Some(NODE_INSPECTOR_DEFAULT_PORT),
    }
}

/// Port of the `inspectorURL` in the JSON value of the `NODE_INSPECTOR_INFO` env var.
fn node_inspector_info_port(info: &str) -> Option<u16> {
    serde_json::from_str::<serde_json::Value>(info)
        .ok()?
        .get("inspectorURL")?
        .as_str()?
        .parse::<Uri>()
        .ok()?
        .port_u16()
}

/// Whether `arg0` (a process's `argv[0]`) is the Java launcher.
fn is_java_launcher(arg0: &str) -> bool {
    let normalized = arg0.replace('\\', "/");
    let path = Path::new(&normalized)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_ascii_lowercase);

    matches!(path.as_deref(), Some("java" | "javaw"))
}

/// Expand Java `@argfile` tokens in a command line into the arguments they hold.
///
/// The JVM accepts `@<path>` argument files (JEP 293): each is replaced by the
/// tokens it contains. `mirrord pitm` forwards every JVM arg through such a file,
/// so the `-agentlib:jdwp=...` token the [`DebuggerType::JavaAgent`] detector
/// needs is not on `argv` — it lives inside the argfile. We expand one level (the
/// JVM does not recurse `@` inside an argfile either) so detection can see it.
fn expand_java_argfiles(args: &[String]) -> Vec<String> {
    expand_java_argfiles_with(args, |path| fs::read(path))
}

/// [`expand_java_argfiles`] with the file read injected, for testing. A token
/// whose file cannot be read is kept verbatim rather than dropped.
fn expand_java_argfiles_with<R>(args: &[String], read: R) -> Vec<String>
where
    R: Fn(&str) -> io::Result<Vec<u8>>,
{
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        match arg.strip_prefix('@') {
            Some(path) => match read(path) {
                // Before JDK 18, Java reads argument files using the platform charset. Decode
                // lossily so a non-UTF-8 application argument cannot hide the ASCII JDWP option.
                Ok(contents) => out.extend(tokenize_argfile(&String::from_utf8_lossy(&contents))),
                Err(error) => {
                    tracing::debug!(%error, path, "Failed to read Java @argfile; keeping token verbatim");
                    out.push(arg.clone());
                }
            },
            None => out.push(arg.clone()),
        }
    }
    out
}

/// Tokenize the contents of a Java `@argfile` (JEP 293 subset).
///
/// Tokens are whitespace-separated. A token may be wrapped in single or double
/// quotes to include whitespace; inside quotes the escapes `\n \r \t \f`, an
/// escaped quote, and `\\` are recognised. A `#` at a token boundary starts an
/// end-of-line comment. This is the subset needed to recover a
/// `-agentlib:jdwp=...` entry; line-continuation is not implemented.
fn tokenize_argfile(contents: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = contents.chars();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => match c {
                '\\' => match chars.next() {
                    Some('n') => current.push('\n'),
                    Some('r') => current.push('\r'),
                    Some('t') => current.push('\t'),
                    Some('f') => current.push('\u{0c}'),
                    Some(other) => current.push(other),
                    None => {}
                },
                _ if c == q => quote = None,
                _ => current.push(c),
            },
            None => match c {
                '\'' | '"' => {
                    in_token = true;
                    quote = Some(c);
                }
                '#' if !in_token => {
                    for n in chars.by_ref() {
                        if n == '\n' {
                            break;
                        }
                    }
                }
                _ if c.is_whitespace() => {
                    if in_token {
                        tokens.push(mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    in_token = true;
                    current.push(c);
                }
            },
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Local ports used by the debugger running the process.
/// These should be ignored by the layer.
#[derive(Clone, Debug)]
pub enum DebuggerPorts {
    Single(u16),
    FixedRange(RangeInclusive<u16>),
    Combination(Vec<DebuggerPorts>),
    None,
}

impl FromStr for DebuggerPorts {
    type Err = std::convert::Infallible;

    /// Parses [`DebuggerPorts`] from a string.
    /// The string should look like one of:
    /// 1. `<port>`
    /// 2. `<port1>-<port2>`
    /// 3. Comma-separated sequence of previous two variants
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let vec = s
            .split(',')
            .filter_map(|entry| {
                let chunks = entry
                    .split('-')
                    .map(u16::from_str)
                    .collect::<Result<Vec<_>, _>>()
                    .ok();

                match chunks.as_deref() {
                    Some(&[p]) => Some(Self::Single(p)),
                    Some(&[p1, p2]) if p1 <= p2 => Some(Self::FixedRange(p1..=p2)),
                    _ => {
                        tracing::debug!(
                            full_variable = s,
                            entry,
                            "Failed to decode debugger ports entry from {} env variable",
                            MIRRORD_IGNORE_DEBUGGER_PORTS_ENV,
                        );
                        None
                    }
                }
            })
            .collect::<Vec<_>>();

        let result = match vec.len() {
            0 => Self::None,
            1 => vec.into_iter().next().unwrap(),
            _ => Self::Combination(vec),
        };

        Ok(result)
    }
}

impl fmt::Display for DebuggerPorts {
    /// Writes [`DebuggerPorts`] into the given [`fmt::Formatter`],
    /// using format recognized by [`FromStr`] implementation.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Single(port) => port.fmt(f),
            Self::FixedRange(range) => write!(f, "{}-{}", range.start(), range.end()),
            Self::Combination(vec) => {
                let value = vec
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",");
                f.write_str(&value)
            }
            Self::None => Ok(()),
        }
    }
}

impl DebuggerPorts {
    /// Create a new instance of this enum based on the environment variables
    /// ([`MIRRORD_DETECT_DEBUGGER_PORT_ENV`] and [`MIRRORD_IGNORE_DEBUGGER_PORTS_ENV`]) and command
    /// line arguments.
    ///
    /// Log errors (like malformed env variables) but do not panic.
    pub fn from_env() -> Self {
        Self::from_env_and_command(env::args_os())
    }

    /// Creates an instance like [`Self::from_env`], but from the arguments of `command`, a program
    /// and its arguments, instead of the command line of the current process. A process that runs
    /// the program, like the supervisor of the seccomp layer, should call this.
    pub fn from_env_and_command(command: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Self {
        // Applies to both paths below: a JetBrains IDE port is always worth ignoring, whether or
        // not a debugger type was detected.
        let jetbrains = env::var(JB_IDE_PORT_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<u16>().ok())
            .map(Self::Single);

        let (detected, next) = match env::var(MIRRORD_DETECT_DEBUGGER_PORT_ENV)
            .ok()
            .and_then(|s| {
                DebuggerType::from_str(&s)
                    .inspect_err(|error| {
                        tracing::debug!(
                            error,
                            "Failed to decode debugger type from {} env variable",
                            MIRRORD_DETECT_DEBUGGER_PORT_ENV,
                        )
                    })
                    .ok()
            }) {
            Some(debugger) => {
                // Not `args`, which panics on an argument that is not valid Unicode.
                let mut args = command
                    .into_iter()
                    .map(|argument| argument.as_ref().to_string_lossy().into_owned())
                    .collect::<Vec<_>>();
                // Only the Java launcher hides its args behind an `@argfile`; expanding
                // for the other debugger types would shift their positional parsing.
                if matches!(debugger, DebuggerType::JavaAgent) {
                    args = expand_java_argfiles(&args);
                }
                debugger.get_ports(&args, |name| std::env::var(name).ok())
            }
            None => (vec![], None),
        };
        if !detected.is_empty() {
            let mut dbg_ports = detected
                .iter()
                .map(|&port| Some(Self::Single(port)))
                .collect::<Vec<_>>();
            if let Ok(existing) = env::var(MIRRORD_IGNORE_DEBUGGER_PORTS_ENV) {
                dbg_ports.push(DebuggerPorts::from_str(&existing).ok());
            }
            dbg_ports.push(jetbrains);
            let dbg_ports = dbg_ports.into_iter().flatten().collect::<Vec<_>>();
            let dbg_port = Self::Combination(dbg_ports);
            // TODO: Audit that the environment access only happens in single-threaded code.
            unsafe { env::set_var(MIRRORD_IGNORE_DEBUGGER_PORTS_ENV, dbg_port.to_string()) };

            if let Some(next_type) = next {
                // TODO: Audit that the environment access only happens in single-threaded code.
                unsafe { env::set_var(MIRRORD_DETECT_DEBUGGER_PORT_ENV, next_type.to_string()) };
            } else {
                // TODO: Audit that the environment access only happens in single-threaded code.
                unsafe { env::remove_var(MIRRORD_DETECT_DEBUGGER_PORT_ENV) };
            }
            return dbg_port;
        }

        // IGNORE_DEBUGGER_PORTS may have a combination of single, multiple or ranges of ports
        // separated by a comma they need to be parsed individually
        let configured = env::var(MIRRORD_IGNORE_DEBUGGER_PORTS_ENV)
            .ok()
            .and_then(|s| Self::from_str(&s).ok());

        Self::combine(jetbrains, configured)
    }

    /// Merges the JetBrains IDE port with whatever was configured explicitly.
    ///
    /// Separate from [`Self::from_env`] so the rule can be tested without touching process
    /// environment variables, which are global and race across parallel tests.
    fn combine(jetbrains: Option<Self>, configured: Option<Self>) -> Self {
        match (jetbrains, configured) {
            (Some(jb), Some(configured)) => Self::Combination(vec![jb, configured]),
            (Some(jb), None) => jb,
            (None, Some(configured)) => configured,
            (None, None) => Self::None,
        }
    }

    /// Return whether the given [SocketAddr] is used by the debugger.
    pub fn contains(&self, addr: &SocketAddr) -> bool {
        let is_localhost = matches!(
            addr.ip(),
            IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
        );
        if !is_localhost {
            return false;
        }

        match self {
            Self::Single(port) => port == &addr.port(),
            Self::FixedRange(range) => range.contains(&addr.port()),
            Self::Combination(vec) => vec.iter().any(|ports| ports.contains(addr)),
            Self::None => false,
        }
    }
}

#[cfg(test)]
mod test {
    use std::net::{Ipv4Addr, SocketAddr};

    use rstest::rstest;

    use super::*;
    #[rstest]
    #[case(
        "/home/user/path/to/venv/bin/python /home/user/.vscode/extensions/ms-python.python-2023.6.1/pythonFiles/lib/python/debugpy/adapter/../../debugpy/launcher/../../debugpy --connect 127.0.0.1:57141 --configure-qt none --adapter-access-token c2d745556a5a571d09dbf9c14af2898b3d6c174597d6b7198d9d30c105d5ab24 /home/user/path/to/script.py"
    )]
    #[case(
        "/home/user/path/to/venv/bin/python -X frozen_modules=off /home/user/.vscode/extensions/ms-python.python-2023.6.1/pythonFiles/lib/python/debugpy/adapter/../../debugpy/launcher/../../debugpy --connect 127.0.0.1:57141 --configure-qt none --adapter-access-token c2d745556a5a571d09dbf9c14af2898b3d6c174597d6b7198d9d30c105d5ab24 /home/user/path/to/script.py"
    )]
    fn detect_debugpy_port(#[case] command: &str) {
        let debugger = DebuggerType::DebugPy;

        assert_eq!(
            debugger
                .get_ports(
                    &command
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |_| None
                )
                .0,
            vec![57141],
        )
    }

    #[test]
    fn detect_pydevd_port() {
        let debugger = DebuggerType::PyDevD;
        let command = "/path/to/python /path/to/pycharm/plugins/pydevd.py --multiprocess --qt-support=auto --client 127.0.0.1 --port 32845 --file /path/to/script.py";

        assert_eq!(
            debugger
                .get_ports(
                    &command
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |_| None
                )
                .0,
            vec![32845],
        )
    }

    /// PyCharm 2026.1 passes `-X pycache_prefix=...` before the script, so the argument
    /// after the interpreter is `-X` rather than `pydevd.py`.
    ///
    /// This exact command line comes from a CI run where the debugger never attached: the
    /// port went undetected, fell back to the configured range, and 33181 sat below its
    /// 35000 lower bound, so the layer proxied the debugger's own loopback connection.
    #[test]
    fn detect_pydevd_port_with_interpreter_options() {
        let debugger = DebuggerType::PyDevD;
        let command = "/home/runner/.cache/pypoetry/virtualenvs/pythonproject-Tb1I1bzG-py3.12/bin/python \
                       -X pycache_prefix=/tmp/launcher14843882467824183881/system17923689320808336199/cpython-cache \
                       /tmp/launcher14843882467824183881/pycharm-2026.1/plugins/python-ce/helpers/pydev/pydevd.py \
                       --multiprocess --qt-support=auto --client 127.0.0.1 --port 33181 \
                       --file /home/runner/work/mirrord-intellij/mirrord-intellij/test-workspace/app.py";

        assert_eq!(
            debugger
                .get_ports(
                    &command
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |_| None
                )
                .0,
            vec![33181],
        )
    }

    #[test]
    fn detect_resharper_port() {
        let debugger = DebuggerType::ReSharper;
        let command = "/path/to/rider/lib/ReSharperHost/linux-x64/dotnet/dotnet exec /path/to/rider/lib/ReSharperHost/JetBrains.Debugger.Worker.exe --mode=client --frontend-port=40905 --plugins=/path/to/rider/plugins/rider-unity/dotnetDebuggerWorker;/path/to/rider/plugins/dpa/DotFiles/JetBrains.DPA.DebugInjector.dll --etw-collect-flags=2 --backend-pid=222222 --handle=333";

        assert_eq!(
            debugger
                .get_ports(
                    &command
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |_| None
                )
                .0,
            vec![40905]
        )
    }

    #[rstest]
    // macOS + IntelliJ IDEA
    #[case(
        "/Library/Java/JavaVirtualMachines/jdk-18.0.1.1.jdk/Contents/Home/bin/java -agentlib:jdwp=transport=dt_socket,address=127.0.0.1:54898,suspend=y,server=n -XX:TieredStopAtLevel=1 -Dspring.output.ansi.enabled=always -Dcom.sun.management.jmxremote -Dspring.jmx.enabled=true -Dspring.liveBeansView.mbeanDomain -Dspring.application.admin.enabled=true -Dmanagement.endpoints.jmx.exposure.include=* -javaagent:/Users/aviramhassan/Library/Caches/JetBrains/IntelliJIdea2023.1/captureAgent/debugger-agent.jar -Dfile.encoding=UTF-8 -Dsun.stdout.encoding=UTF-8 -Dsun.stderr.encoding=UTF-8 -classpath /Users/aviramhassan/Code/springdemo/demo/build/classes/java/main:/Users/aviramhassan/Code/springdemo/demo/build/resources/main:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-starter-web/3.0.4/6a7405b436c6943f056cdbab587fe48bdc2b4911/spring-boot-starter-web-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-starter-json/3.0.4/5ddf427d011646fe787fdaa1b8edc4a4eebd48d5/spring-boot-starter-json-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-starter/3.0.4/8f957a8bc9d70c0ca922406c6e23cb3db5d48109/spring-boot-starter-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-starter-tomcat/3.0.4/40babd5ca3db46adf7c59b70ca2e6f2a528b558c/spring-boot-starter-tomcat-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-webmvc/6.0.6/302580efc981ad6797a85814ea0996e2149bb420/spring-webmvc-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-web/6.0.6/2916961032e54aaeb534a290530b7b69e297bfcc/spring-web-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.datatype/jackson-datatype-jsr310/2.14.2/796518148a385b2728d44886cc0f8852eb8eeb53/jackson-datatype-jsr310-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.module/jackson-module-parameter-names/2.14.2/2b6c19b3d99dda02915515df879ab9e23fed3864/jackson-module-parameter-names-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.datatype/jackson-datatype-jdk8/2.14.2/2f3c71211b6ea7a978eba33574d7135d536e07fb/jackson-datatype-jdk8-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-databind/2.14.2/1e71fddbc80bb86f71a6345ac1e8ab8a00e7134/jackson-databind-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-autoconfigure/3.0.4/7eb11bff0f965807f1088da20bc169bff27d284/spring-boot-autoconfigure-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot/3.0.4/27e5fceb2faf8ec399df70a2ff4e626a3423ae35/spring-boot-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-starter-logging/3.0.4/31b32774c6ec2eceb3f75bdef7ddd8afd7059255/spring-boot-starter-logging-3.0.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/jakarta.annotation/jakarta.annotation-api/2.1.1/48b9bda22b091b1f48b13af03fe36db3be6e1ae3/jakarta.annotation-api-2.1.1.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-core/6.0.6/8a2845e0945923a9ebf3e9ef0649a28b6eeeac43/spring-core-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.yaml/snakeyaml/1.33/2cd0a87ff7df953f810c344bdf2fe3340b954c69/snakeyaml-1.33.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-websocket/10.1.5/14529cbd593571dc9029272ddc9166b5ef113fc2/tomcat-embed-websocket-10.1.5.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-core/10.1.5/21417d3ef8189e2af05aae0a765ad9204d7211b5/tomcat-embed-core-10.1.5.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-el/10.1.5/c125df13af42a0fc0cd342370449b1276181e2a1/tomcat-embed-el-10.1.5.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-context/6.0.6/fbd2b7c23adb2ec2f7ca601b3e7d79ae10e342a/spring-context-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-aop/6.0.6/c95dc800fdce470519b7135272e64d4606fc8428/spring-aop-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-beans/6.0.6/48ea4ba141146b3acaad0c7df80d2a06afeb95fd/spring-beans-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-expression/6.0.6/2006ee0e1be8380f05c29deb52a97d3a1e6812d7/spring-expression-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/io.micrometer/micrometer-observation/1.10.4/96aa92ad7a18c2451c429348c0167eb08a988d4e/micrometer-observation-1.10.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-annotations/2.14.2/a7aae9525864930723e3453ab799521fdfd9d873/jackson-annotations-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-core/2.14.2/f804090e6399ce0cf78242db086017512dd71fcc/jackson-core-2.14.2.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/ch.qos.logback/logback-classic/1.4.5/28e7dc0b208d6c3f15beefd73976e064b4ecfa9b/logback-classic-1.4.5.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.apache.logging.log4j/log4j-to-slf4j/2.19.0/30f4812e43172ecca5041da2cb6b965cc4777c19/log4j-to-slf4j-2.19.0.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.slf4j/jul-to-slf4j/2.0.6/c4d348977a83a0bfcf42fd6fd1fee6e7904f1a0c/jul-to-slf4j-2.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.springframework/spring-jcl/6.0.6/f13cd8a561e71fb65c63201113d766fcd7a2b06f/spring-jcl-6.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/io.micrometer/micrometer-commons/1.10.4/a5db33c573c8755e70388f204e83000dc359b63d/micrometer-commons-1.10.4.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/ch.qos.logback/logback-core/1.4.5/e9bb2ea70f84401314da4300343b0a246c8954da/logback-core-1.4.5.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.slf4j/slf4j-api/2.0.6/88c40d8b4f33326f19a7d3c0aaf2c7e8721d4953/slf4j-api-2.0.6.jar:/Users/aviramhassan/.gradle/caches/modules-2/files-2.1/org.apache.logging.log4j/log4j-api/2.19.0/ea1b37f38c327596b216542bc636cfdc0b8036fa/log4j-api-2.19.0.jar:/Applications/IntelliJ IDEA.app/Contents/lib/idea_rt.jar com.example.demo.DemoApplication"
    )]
    // macOS + VSCode
    #[case(
        "/Users/me/Library/Java/JavaVirtualMachines/corretto-17.0.4.1/Contents/Home/bin/java -agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=localhost:54898 @/var/folders/2h/fn_s1t8n0cqfc9x71yq845m40000gn/T/cp_dikq30ybalqwcehe333w2xxhd.argfile com.example.demo.DemoApplication"
    )]
    // Linux + IntelliJ IDEA
    #[case(
        "/home/woot/.jdks/corretto-17.0.7/bin/java -agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:54898 -XX:TieredStopAtLevel=1 -Dfile.encoding=UTF-8 -Duser.country=US -Duser.language=en -Duser.variant -cp /home/woot/Downloads/demo/demo/build/classes/java/main:/home/woot/Downloads/demo/demo/build/resources/main:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-webmvc/6.0.6/302580efc981ad6797a85814ea0996e2149bb420/spring-webmvc-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-web/6.0.6/2916961032e54aaeb534a290530b7b69e297bfcc/spring-web-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot-autoconfigure/3.0.4/7eb11bff0f965807f1088da20bc169bff27d284/spring-boot-autoconfigure-3.0.4.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework.boot/spring-boot/3.0.4/27e5fceb2faf8ec399df70a2ff4e626a3423ae35/spring-boot-3.0.4.jar:/home/woot/.gradle/caches/modules-2/files-2.1/jakarta.annotation/jakarta.annotation-api/2.1.1/48b9bda22b091b1f48b13af03fe36db3be6e1ae3/jakarta.annotation-api-2.1.1.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-context/6.0.6/fbd2b7c23adb2ec2f7ca601b3e7d79ae10e342a/spring-context-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-aop/6.0.6/c95dc800fdce470519b7135272e64d4606fc8428/spring-aop-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-beans/6.0.6/48ea4ba141146b3acaad0c7df80d2a06afeb95fd/spring-beans-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-expression/6.0.6/2006ee0e1be8380f05c29deb52a97d3a1e6812d7/spring-expression-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-core/6.0.6/8a2845e0945923a9ebf3e9ef0649a28b6eeeac43/spring-core-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.yaml/snakeyaml/1.33/2cd0a87ff7df953f810c344bdf2fe3340b954c69/snakeyaml-1.33.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.datatype/jackson-datatype-jsr310/2.14.2/796518148a385b2728d44886cc0f8852eb8eeb53/jackson-datatype-jsr310-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.module/jackson-module-parameter-names/2.14.2/2b6c19b3d99dda02915515df879ab9e23fed3864/jackson-module-parameter-names-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-annotations/2.14.2/a7aae9525864930723e3453ab799521fdfd9d873/jackson-annotations-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-core/2.14.2/f804090e6399ce0cf78242db086017512dd71fcc/jackson-core-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.datatype/jackson-datatype-jdk8/2.14.2/2f3c71211b6ea7a978eba33574d7135d536e07fb/jackson-datatype-jdk8-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/com.fasterxml.jackson.core/jackson-databind/2.14.2/1e71fddbc80bb86f71a6345ac1e8ab8a00e7134/jackson-databind-2.14.2.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-websocket/10.1.5/14529cbd593571dc9029272ddc9166b5ef113fc2/tomcat-embed-websocket-10.1.5.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-core/10.1.5/21417d3ef8189e2af05aae0a765ad9204d7211b5/tomcat-embed-core-10.1.5.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.apache.tomcat.embed/tomcat-embed-el/10.1.5/c125df13af42a0fc0cd342370449b1276181e2a1/tomcat-embed-el-10.1.5.jar:/home/woot/.gradle/caches/modules-2/files-2.1/io.micrometer/micrometer-observation/1.10.4/96aa92ad7a18c2451c429348c0167eb08a988d4e/micrometer-observation-1.10.4.jar:/home/woot/.gradle/caches/modules-2/files-2.1/ch.qos.logback/logback-classic/1.4.5/28e7dc0b208d6c3f15beefd73976e064b4ecfa9b/logback-classic-1.4.5.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.apache.logging.log4j/log4j-to-slf4j/2.19.0/30f4812e43172ecca5041da2cb6b965cc4777c19/log4j-to-slf4j-2.19.0.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.slf4j/jul-to-slf4j/2.0.6/c4d348977a83a0bfcf42fd6fd1fee6e7904f1a0c/jul-to-slf4j-2.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.springframework/spring-jcl/6.0.6/f13cd8a561e71fb65c63201113d766fcd7a2b06f/spring-jcl-6.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/io.micrometer/micrometer-commons/1.10.4/a5db33c573c8755e70388f204e83000dc359b63d/micrometer-commons-1.10.4.jar:/home/woot/.gradle/caches/modules-2/files-2.1/ch.qos.logback/logback-core/1.4.5/e9bb2ea70f84401314da4300343b0a246c8954da/logback-core-1.4.5.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.slf4j/slf4j-api/2.0.6/88c40d8b4f33326f19a7d3c0aaf2c7e8721d4953/slf4j-api-2.0.6.jar:/home/woot/.gradle/caches/modules-2/files-2.1/org.apache.logging.log4j/log4j-api/2.19.0/ea1b37f38c327596b216542bc636cfdc0b8036fa/log4j-api-2.19.0.jar com.example.demo.DemoApplication"
    )]
    fn detect_javaagent_port(#[case] command_line: &str) {
        let debugger = DebuggerType::JavaAgent;

        assert_eq!(
            debugger
                .get_ports(
                    &command_line
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |_| None
                )
                .0,
            vec![54898]
        )
    }

    #[rstest]
    #[case("java", true)]
    #[case("javaw", true)]
    #[case("java.exe", true)]
    #[case("JAVA.EXE", true)]
    #[case("javaw.exe", true)]
    #[case("/usr/lib/jvm/temurin-21/bin/java", true)]
    #[case(r"C:\Users\me\.jdks\jdk-21\bin\java.exe", true)]
    #[case("javac", false)]
    #[case("javaws", false)]
    #[case("mirrord", false)]
    fn java_launcher_detection(#[case] arg0: &str, #[case] expected: bool) {
        assert_eq!(is_java_launcher(arg0), expected);
    }

    #[rstest]
    #[case("node", true)]
    #[case("NODE.EXE", true)]
    #[case("/usr/local/bin/node", true)]
    #[case(r"C:\Program Files\nodejs\node.exe", true)]
    #[case("nodemon", false)]
    #[case(r"C:\tools\nodemon.exe", false)]
    fn node_executable_detection(#[case] arg0: &str, #[case] expected: bool) {
        assert_eq!(is_node_executable(arg0), expected);
    }

    // Windows: pitm spawns `java.exe`; the old `ends_with("java")` check missed it.
    #[test]
    fn detect_javaagent_port_windows_java_exe() {
        let args = [
            r"C:\Users\me\.jdks\jdk-21\bin\java.exe",
            "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:5005",
            "com.example.Main",
        ]
        .iter()
        .map(|&s| s.to_owned())
        .collect::<Vec<_>>();
        assert_eq!(
            DebuggerType::JavaAgent.get_ports(&args, |_| None).0,
            vec![5005]
        );
    }

    #[test]
    fn tokenize_argfile_splits_and_unquotes() {
        let tokens = tokenize_argfile(
            "-Xmx512m\n-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:29964\n-cp \"C:/a b/x.jar\"",
        );
        assert!(tokens.contains(&"-Xmx512m".to_owned()));
        assert!(
            tokens.contains(
                &"-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:29964"
                    .to_owned()
            )
        );
        assert!(tokens.contains(&"-cp".to_owned()));
        // quotes stripped, embedded space preserved
        assert!(tokens.contains(&"C:/a b/x.jar".to_owned()));
    }

    #[test]
    fn tokenize_argfile_honors_comments() {
        assert_eq!(
            tokenize_argfile("# full-line comment\n-Dfoo=bar\n-Dbaz=qux # eol comment\n"),
            vec!["-Dfoo=bar".to_owned(), "-Dbaz=qux".to_owned()]
        );
    }

    // The real Windows/pitm shape: java.exe + an @argfile that holds the jdwp arg.
    #[test]
    fn expand_argfile_recovers_jdwp_port() {
        let args = [
            r"C:\jdks\jdk-21\bin\java.exe",
            "@C:/tmp/mirrord.args",
            "com.example.Main",
        ]
        .iter()
        .map(|&s| s.to_owned())
        .collect::<Vec<_>>();
        let expanded = expand_java_argfiles_with(&args, |path| {
            assert_eq!(path, "C:/tmp/mirrord.args");
            Ok(
                "-agentlib:jdwp=transport=dt_socket,server=n,suspend=y,address=127.0.0.1:29964\n-cp\nfoo.jar"
                    .as_bytes()
                    .to_vec(),
            )
        });
        assert_eq!(
            DebuggerType::JavaAgent.get_ports(&expanded, |_| None).0,
            vec![29964]
        );
    }

    #[test]
    fn expand_non_utf8_argfile_recovers_jdwp_port() {
        let args = ["java.exe".to_owned(), "@C:/tmp/mirrord.args".to_owned()];
        let expanded = expand_java_argfiles_with(&args, |_| {
            Ok(
                b"-Duser.name=Jos\xe9\n-agentlib:jdwp=transport=dt_socket,address=*:5005\n"
                    .to_vec(),
            )
        });

        assert_eq!(
            DebuggerType::JavaAgent.get_ports(&expanded, |_| None).0,
            vec![5005]
        );
    }

    #[test]
    fn expand_argfile_keeps_token_when_unreadable() {
        let args = ["java.exe".to_owned(), "@missing.args".to_owned()];
        let expanded = expand_java_argfiles_with(&args, |_| {
            Err(io::Error::new(io::ErrorKind::NotFound, "nope"))
        });
        assert_eq!(expanded, args.to_vec());
    }

    #[rstest]
    #[case(("NODE_OPTIONS", Some("--require=/path --inspect-publish-uid=http --inspect=9994")), vec![9994])]
    #[case(("NODE_OPTIONS", Some("--require=/path --inspect-publish-uid=http --inspect")), vec![9229])]
    #[case(("NODE_OPTIONS", Some("--require=/path --inspect-publish-uid=http --inspect=9994 --inspect-brk=9001")), vec![9001])]
    #[case(("NODE_OPTIONS", Some("--require=/path --inspect-port=3000")), vec![])]
    fn detect_nodeinspector_port(#[case] env: (&str, Option<&str>), #[case] ports: Vec<u16>) {
        let debugger = DebuggerType::NodeInspector;
        let command = "/Path/to/node /Path/to/node/v20.17.0/bin/npx next dev";

        assert_eq!(
            debugger
                .get_ports(
                    &command
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                    |name| {
                        if name == env.0 {
                            env.1.map(str::to_owned)
                        } else {
                            None
                        }
                    }
                )
                .0,
            ports
        )
    }

    #[rstest]
    #[case("/usr/local/bin/node -r /path/to/register --inspect=localhost:9229 dist/main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect-brk=[::1]:9230 main.js", vec![9230])]
    #[case("/usr/local/bin/node --inspect main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect=0 main.js", vec![])]
    #[case("/usr/local/bin/node --inspect-port=3000 main.js", vec![])]
    #[case("/usr/local/bin/node --inspect --inspect-port=9230 main.js", vec![9230])]
    #[case("/usr/local/bin/node --inspect-port=localhost:9230 --inspect-brk main.js", vec![9230])]
    #[case("/usr/local/bin/node --inspect --inspect-port=0 main.js", vec![])]
    #[case("/usr/local/bin/node --inspect=9229 --inspect-port=9230 main.js", vec![9230])]
    #[case("/usr/local/bin/node --inspect-port=9230 --inspect=9229 main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect --inspect-port 9230 main.js", vec![9230])]
    #[case("/usr/local/bin/node --inspect=localhost main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect-port=9230 --inspect=localhost main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect-port=9230 --inspect=[::1] main.js", vec![9229])]
    #[case("/usr/local/bin/node --inspect-publish-uid=http main.js", vec![])]
    #[case("/usr/local/bin/myapp --inspect=9230", vec![])]
    fn detect_nodeinspector_port_from_args(#[case] command: &str, #[case] ports: Vec<u16>) {
        let args = command
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();

        assert_eq!(
            DebuggerType::NodeInspector.get_ports(&args, |_| None).0,
            ports
        );
    }

    #[rstest]
    #[case("--inspect", vec![9230])]
    #[case("--inspect=9229", vec![9230])]
    fn detect_nodeinspector_port_from_options_and_args(
        #[case] options: &str,
        #[case] ports: Vec<u16>,
    ) {
        let args = ["/usr/local/bin/node", "--inspect-port=9230", "main.js"].map(str::to_owned);

        assert_eq!(
            DebuggerType::NodeInspector
                .get_ports(&args, |name| {
                    (name == "NODE_OPTIONS").then(|| options.to_owned())
                })
                .0,
            ports
        );
    }

    #[rstest]
    #[case(
        r#"{"ipcAddress":"/tmp/node-cdp.sock","pid":"75321","scriptName":"/path/to/main.js","inspectorURL":"ws://127.0.0.1:9229/8decd19b-8ea8-45f4-bf72-095ddbdad103","waitForDebugger":true}"#,
        vec![9229]
    )]
    #[case(r#"{"ipcAddress":"/tmp/node-cdp.sock","pid":"75321"}"#, vec![])]
    #[case("not json", vec![])]
    fn detect_nodeinspector_port_from_inspector_info(#[case] info: &str, #[case] ports: Vec<u16>) {
        let args = [
            "/usr/local/bin/node".to_owned(),
            "/path/to/watchdog.js".to_owned(),
        ];

        assert_eq!(
            DebuggerType::NodeInspector
                .get_ports(&args, |name| {
                    (name == "NODE_INSPECTOR_INFO").then(|| info.to_owned())
                })
                .0,
            ports
        );
    }

    #[test]
    fn debugger_ports_contain() {
        assert!(DebuggerPorts::Single(1337).contains(&"127.0.0.1:1337".parse().unwrap()));
        assert!(!DebuggerPorts::Single(1337).contains(&"127.0.0.1:1338".parse().unwrap()));
        assert!(!DebuggerPorts::Single(1337).contains(&"8.8.8.8:1337".parse().unwrap()));

        assert!(
            DebuggerPorts::FixedRange(45000..=50000).contains(&"127.0.0.1:47888".parse().unwrap())
        );
        assert!(
            !DebuggerPorts::FixedRange(45000..=50000).contains(&"127.0.0.1:80".parse().unwrap())
        );
        assert!(
            !DebuggerPorts::FixedRange(45000..=50000).contains(&"8.8.8.8:47888".parse().unwrap())
        );

        let ports = vec![DebuggerPorts::Single(1337), DebuggerPorts::Single(1338)];
        assert!(
            DebuggerPorts::Combination(ports.clone()).contains(&"127.0.0.1:1337".parse().unwrap())
        );
        assert!(!DebuggerPorts::Combination(ports).contains(&"127.0.0.1:1340".parse().unwrap()));

        assert!(!DebuggerPorts::None.contains(&"127.0.0.1:1337".parse().unwrap()));
    }

    /// The plugin's hardcoded range. Kept here verbatim so these cases describe the real setup.
    fn plugin_range() -> DebuggerPorts {
        DebuggerPorts::FixedRange(35000..=65535)
    }

    fn local(port: u16) -> SocketAddr {
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)
    }

    /// The regression this fix exists for.
    ///
    /// `JB_IDE_PORT` is an ephemeral port, and the Linux ephemeral range starts at 32768, so the
    /// plugin's `35000-65535` misses about 8% of it. Both values below were observed in real
    /// sessions where the debugger failed to attach with `ECONNRESET`.
    #[rstest]
    #[case(33055)]
    #[case(34085)]
    fn jetbrains_port_below_the_configured_range_is_ignored(#[case] ide_port: u16) {
        let ports =
            DebuggerPorts::combine(Some(DebuggerPorts::Single(ide_port)), Some(plugin_range()));

        assert!(
            ports.contains(&local(ide_port)),
            "JB_IDE_PORT {ide_port} must be treated as a debugger port even though it is \
             below the configured range"
        );
    }

    #[test]
    fn the_configured_range_still_applies_when_a_jetbrains_port_is_present() {
        let ports =
            DebuggerPorts::combine(Some(DebuggerPorts::Single(33055)), Some(plugin_range()));

        assert!(ports.contains(&local(40000)), "range must not be lost");
        assert!(
            !ports.contains(&local(1234)),
            "unrelated port must not match"
        );
    }

    #[test]
    fn a_jetbrains_port_alone_is_enough() {
        let ports = DebuggerPorts::combine(Some(DebuggerPorts::Single(33055)), None);

        assert!(ports.contains(&local(33055)));
        assert!(!ports.contains(&local(33056)));
    }

    #[test]
    fn nothing_configured_matches_nothing() {
        let ports = DebuggerPorts::combine(None, None);

        assert!(!ports.contains(&local(33055)));
    }

    /// Documents an existing limit rather than a new one: only loopback addresses are considered.
    /// It holds for JetBrains because the IDE sets `JB_IDE_HOST=localhost`.
    #[test]
    fn a_non_loopback_address_is_never_a_debugger_port() {
        let ports = DebuggerPorts::combine(Some(DebuggerPorts::Single(33055)), None);
        let remote = SocketAddr::new(Ipv4Addr::new(10, 0, 0, 5).into(), 33055);

        assert!(!ports.contains(&remote));
    }
}
