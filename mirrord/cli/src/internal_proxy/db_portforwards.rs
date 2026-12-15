use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    iter,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
};

use mirrord_config::{
    LayerConfig,
    feature::database_branches::{
        ConnectionSource, DatabaseBranchConfig, DatabaseBranchesConfig, ParamSource,
        RedisBranchConfig, SingleOrVec, TargetEnvironmentVariableSource, extract_pattern_param,
        strip_jdbc_prefix,
    },
};
use mirrord_intproxy::agent_conn::AgentConnection;
use mirrord_operator::client::database_branches::resolve_branch_id;
use mirrord_progress::NullProgress;
use mirrord_protocol::{ClientMessage, DaemonMessage, GetEnvVarsRequest, ResponseError};
use thiserror::Error;
use url::Url;

use crate::{
    config::RemoteAddr,
    db_branches::{Portforward, PortforwardSession, portforward_session_dir},
    ui::UiCliError,
};

#[derive(Debug, Error)]
pub(crate) enum SetupError {
    #[error("error response from agent: {0}")]
    AgentError(#[from] ResponseError),

    #[error("unexpected message received from agent: {0:?}")]
    UnexpectedAgentMessage(Box<DaemonMessage>),

    #[error("agent connection dropped unexpectedly")]
    AgentConnectionDropped,

    #[error("failed to attach DB branch port forward to the local daemon: {0}")]
    Daemon(#[from] UiCliError),

    #[error("failed to create portforward directory: {0}")]
    CreateDir(std::io::Error),

    #[error("failed to serialize portforward session: {0}")]
    Serialize(#[from] serde_json::Error),

    #[error("failed to write portforward session file: {0}")]
    WriteFile(std::io::Error),
}

/// One connection param read back from the target's environment - which the operator has
/// already rewritten to point at the branch. `pattern` carries a `value_pattern` source's
/// regex: the param then lives in a span of the value (the same span the operator
/// substituted), not the value whole.
#[derive(PartialEq, Eq, Hash, Debug, Clone)]
struct ParamVar {
    variable: String,
    pattern: Option<String>,
}

impl ParamVar {
    fn from_source(source: &ParamSource) -> Option<Self> {
        Some(Self {
            variable: source.as_variable()?.to_owned(),
            pattern: source.value_pattern().map(str::to_owned),
        })
    }

    fn plain(variable: String) -> Self {
        Self {
            variable,
            pattern: None,
        }
    }

    /// The param's current value, or `None` (with a warning) when the var is absent or the
    /// pattern finds nothing in it - the forward is skipped then, like any unresolvable one.
    fn resolve<'v>(&self, vars: &'v HashMap<String, String>, param_name: &str) -> Option<&'v str> {
        let value = vars.get(&self.variable)?;
        let Some(pattern) = &self.pattern else {
            return Some(value);
        };
        let extracted = extract_pattern_param(value, pattern, param_name);
        if extracted.is_none() {
            tracing::warn!(
                env_var = %self.variable,
                %param_name,
                "db branch connection pattern did not match the env var value, \
                 portforward will not be made"
            );
        }
        extracted
    }
}

#[derive(PartialEq, Eq, Hash, Debug, Clone)]
struct Envs {
    url: Option<ParamVar>,
    host: Option<ParamVar>,
    /// `None` when `url` supplies the port, or when the host variable carries `host:port`
    /// (Spanner's `SPANNER_EMULATOR_HOST`) and its value is split.
    port: Option<ParamVar>,
    user: Option<ParamVar>,
    password: Option<ParamVar>,
    database: Option<ParamVar>,
    scheme: Option<&'static str>,
}

impl Envs {
    fn variables(&self) -> Vec<String> {
        self.url
            .iter()
            .map(|param| param.variable.clone())
            .chain(
                [
                    self.host.as_ref(),
                    self.port.as_ref(),
                    self.user.as_ref(),
                    self.password.as_ref(),
                    self.database.as_ref(),
                ]
                .into_iter()
                .flatten()
                .map(|param| param.variable.clone()),
            )
            .collect()
    }
}

#[derive(PartialEq, Eq, Hash, Debug)]
struct Pf {
    envs: Envs,
    db_id: String,
    /// Overrides for the connection string's query pairs: `Some` replaces the pair, `None`
    /// removes it. Needed because [`ConnInfo::ReplaceInUrl`] keeps the source URL's query
    /// verbatim, so a source-only param (pg's `sslmode=require`, mongo's IAM
    /// `authMechanism`/`authSource`) would be demanded from the branch too.
    query_overrides: BTreeMap<String, Option<String>>,
}

enum ConnInfo {
    /// The original URL with host:port to be replaced with local address.
    ReplaceInUrl {
        url: Url,
        /// The `jdbc:` prefix stripped before parsing, restored when the string is built. A
        /// JDBC driver rejects the bare scheme.
        prefix: String,
        query_overrides: BTreeMap<String, Option<String>>,
    },
    /// All params available to build a URL from scratch.
    BuildUrl {
        scheme: &'static str,
        user: String,
        password: String,
        database: Option<String>,
        query_overrides: BTreeMap<String, Option<String>>,
    },
    /// ADO.NET-style connection string for MSSQL.
    BuildMssql {
        user: String,
        password: String,
        database: Option<String>,
    },
    /// Fall back to just the socket address.
    HostPort,
}

struct PortMapping {
    db_id: String,
    conn_info: ConnInfo,
}

/// Applies `overrides` to the URL's query pairs: a `Some` value replaces the pair (appending
/// it when the URL does not carry the key yet), a `None` removes it. Existing occurrences of
/// an overridden key are dropped so a driver reading either the first or the last occurrence
/// sees the override. A no-op on an empty map, keeping untouched URLs byte-identical.
fn apply_query_overrides(url: &mut Url, overrides: &BTreeMap<String, Option<String>>) {
    if overrides.is_empty() {
        return;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| !overrides.contains_key(key.as_ref()))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let pairs: Vec<(&str, &str)> = kept
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .chain(
            overrides
                .iter()
                .filter_map(|(key, value)| Some((key.as_str(), value.as_deref()?))),
        )
        .collect();
    if pairs.is_empty() {
        url.set_query(None);
        return;
    }
    let mut serializer = url.query_pairs_mut();
    serializer.clear();
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
}

impl ConnInfo {
    fn connection_string(&self, local: SocketAddr) -> String {
        match self {
            ConnInfo::ReplaceInUrl {
                url,
                prefix,
                query_overrides,
            } => {
                let mut url = url.clone();
                let host = match local.ip() {
                    IpAddr::V4(v4) => v4.to_string(),
                    IpAddr::V6(v6) => format!("[{v6}]"),
                };
                if url.set_host(Some(&host)).is_ok() && url.set_port(Some(local.port())).is_ok() {
                    apply_query_overrides(&mut url, query_overrides);
                    format!("{prefix}{url}")
                } else {
                    local.to_string()
                }
            }
            ConnInfo::BuildUrl {
                scheme,
                user,
                password,
                database,
                query_overrides,
            } => {
                let mut url = Url::parse(&format!("{scheme}://localhost"))
                    .expect("static database scheme forms a valid URL");
                let host = match local.ip() {
                    IpAddr::V4(v4) => v4.to_string(),
                    IpAddr::V6(v6) => format!("[{v6}]"),
                };
                url.set_host(Some(&host))
                    .expect("local IP address is a valid URL host");
                url.set_port(Some(local.port()))
                    .expect("hierarchical URL supports port");
                url.set_username(user)
                    .expect("hierarchical URL supports username");
                url.set_password(Some(password))
                    .expect("hierarchical URL supports password");
                if let Some(db) = database {
                    url.set_path(&format!("/{db}"));
                }
                apply_query_overrides(&mut url, query_overrides);
                // The branch root user lives in `admin`, so the built URL must always say so -
                // guaranteed after the overrides so a removal cannot strip it.
                if *scheme == "mongodb" && !url.query_pairs().any(|(key, _)| key == "authSource") {
                    url.query_pairs_mut().append_pair("authSource", "admin");
                }
                url.to_string()
            }
            ConnInfo::BuildMssql {
                user,
                password,
                database,
            } => {
                let host = match local.ip() {
                    IpAddr::V4(v4) => v4.to_string(),
                    IpAddr::V6(v6) => format!("[{v6}]"),
                };
                let mut conn = format!(
                    "Server={host},{};User Id={user};Password={password}",
                    local.port()
                );
                if let Some(db) = database {
                    write!(conn, ";Database={db}").expect("writing to a String cannot fail");
                }
                conn.push(';');
                conn
            }
            ConnInfo::HostPort => local.to_string(),
        }
    }
}

fn extract_portforward_configs(config: &DatabaseBranchesConfig, key: &str) -> HashSet<Pf> {
    let mut portforwards = HashSet::new();

    for branch in config.iter() {
        // Spanner redirects through a single `host:port` env var (`SPANNER_EMULATOR_HOST`) rather
        // than the shared `database.connection` block. It reuses the params path with no
        // separate port var: `port: None` tells the resolver to split the host var's value, and
        // the absent scheme makes it write the branch address back as a bare `host:port`.
        if let DatabaseBranchConfig::Spanner(db) = branch {
            let db_id = resolve_branch_id(&db.base.id, key, &NullProgress).into();
            portforwards.insert(Pf {
                envs: Envs {
                    url: None,
                    host: Some(ParamVar::plain(db.emulator_host.clone())),
                    port: None,
                    user: None,
                    password: None,
                    database: None,
                    scheme: None,
                },
                db_id,
                query_overrides: BTreeMap::new(),
            });
            continue;
        }

        let scheme = match branch {
            DatabaseBranchConfig::Clickhouse(_) => Some("clickhouse"),
            // CockroachDB is PostgreSQL-wire-compatible and the app keeps its PostgreSQL driver,
            // which rejects a `cockroachdb://` scheme, so the branch URL uses `postgresql`.
            DatabaseBranchConfig::Cockroachdb(_) | DatabaseBranchConfig::Pg(_) => {
                Some("postgresql")
            }
            DatabaseBranchConfig::Dynamodb(_) => Some("dynamodb"),
            DatabaseBranchConfig::Mongodb(_) => Some("mongodb"),
            DatabaseBranchConfig::Mysql(_) => Some("mysql"),
            DatabaseBranchConfig::Mariadb(_) => Some("mariadb"),
            DatabaseBranchConfig::Mssql(_) => Some("mssql"),
            DatabaseBranchConfig::Redis(db) => match &**db {
                RedisBranchConfig::Local(_) => continue,
                RedisBranchConfig::Remote(_) => Some("redis"),
            },
            // mirrord knows nothing about a generic branch's protocol, so the portforward
            // address is rendered as a bare `host:port` (no scheme), like Spanner's.
            DatabaseBranchConfig::Generic(_) => None,
            // An S3 branch is a bucket in the provider's cloud, a turbopuffer branch a
            // namespace in turbopuffer's. There's nothing to forward to.
            DatabaseBranchConfig::S3(_) | DatabaseBranchConfig::Turbopuffer(_) => continue,
            DatabaseBranchConfig::Spanner(_) => unreachable!("handled above"),
        };
        let (Some(base), Some(database)) = (branch.base(), branch.database()) else {
            continue;
        };
        let db_id: String = resolve_branch_id(&base.id, key, &NullProgress).into();
        let query_overrides = match branch {
            DatabaseBranchConfig::Pg(db) => db
                .query_params
                .iter()
                .map(|(key, value)| (key.clone(), Some(value.clone())))
                .collect(),
            // Under MONGODB-AWS the source URL carries IAM-only auth params the password-auth
            // branch pod cannot serve, and no userinfo to pair a SCRAM mechanism with (the
            // IAM role is the Mongo user, not the URL). There are no branch credentials to
            // substitute here (they travel only on the session channel), so the params are
            // removed: the string parses and connects, and the user supplies credentials.
            DatabaseBranchConfig::Mongodb(db) if db.iam_auth.is_some() => BTreeMap::from([
                ("authSource".to_owned(), None),
                ("authMechanism".to_owned(), None),
                ("authMechanismProperties".to_owned(), None),
            ]),
            _ => BTreeMap::new(),
        };

        // The additional databases of a PostgreSQL branch live on the same branch pod, so
        // their connections share its forward and each gets its own connection string.
        let connections = iter::once(&database.connection).chain(
            branch
                .pg_additional_databases()
                .iter()
                .filter_map(|additional| additional.connection.as_ref()),
        );
        for connection in connections {
            let Some(envs) = connection_envs(connection, scheme) else {
                continue;
            };
            portforwards.insert(Pf {
                envs,
                db_id: db_id.clone(),
                query_overrides: query_overrides.clone(),
            });
        }
    }

    portforwards
}

/// The env vars a forward reads one connection's address and credentials from, or `None`
/// when the CLI cannot read them off the target (secret and secret-manager sources).
fn connection_envs(connection: &ConnectionSource, scheme: Option<&'static str>) -> Option<Envs> {
    let envs = match connection {
        ConnectionSource::Url { url } => match url {
            TargetEnvironmentVariableSource::Env { variable, .. }
            | TargetEnvironmentVariableSource::EnvFrom { variable, .. } => Envs {
                url: Some(ParamVar::plain(variable.clone())),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme,
            },
            TargetEnvironmentVariableSource::Secret { .. }
            | TargetEnvironmentVariableSource::GcpSecretManager { .. }
            | TargetEnvironmentVariableSource::AwsSecretsManager { .. }
            | TargetEnvironmentVariableSource::AwsSsmParameter { .. } => return None,
        },
        ConnectionSource::FlatUrl { url, .. } => Envs {
            url: Some(ParamVar::plain(url.first()?.clone())),
            host: None,
            port: None,
            user: None,
            password: None,
            database: None,
            scheme,
        },
        ConnectionSource::Params(config) => {
            let first = |sources: &Option<SingleOrVec<ParamSource>>| {
                ParamVar::from_source(sources.as_ref()?.first()?)
            };

            // Sources the CLI cannot read off the target (`configmap`, `secret`, the
            // secret managers) yield no variable, exactly as they do in URL mode.
            let url = first(&config.params.url);

            let host = first(&config.params.host);
            let port = first(&config.params.port);

            // Without a URL to fall back on, the address has to come from the params.
            if url.is_none() && (host.is_none() || port.is_none()) {
                return None;
            }

            Envs {
                url,
                host,
                port,
                user: first(&config.params.user),
                password: first(&config.params.password),
                database: first(&config.params.database),
                scheme,
            }
        }
    };
    Some(envs)
}

/// Resolves every forward to the branch address it reaches, grouped by that address: the
/// databases of one branch pod share its address, so they share one forward and each keeps
/// its own connection string.
fn resolve_port_mappings(
    portforwards: HashSet<Pf>,
    vars: &HashMap<String, String>,
) -> HashMap<(RemoteAddr, u16), Vec<PortMapping>> {
    let resolved = portforwards.into_iter().filter_map(|pf| -> Option<_> {
        let Pf {
            envs,
            db_id,
            query_overrides,
        } = pf;
        let Envs {
            url,
            host,
            port,
            user,
            password,
            database,
            scheme,
        } = envs;

        let mut url_prefix = String::new();
        let mut url = match url {
            Some(param) => Some({
                let raw = param.resolve(vars, "url")?;
                let stripped = strip_jdbc_prefix(raw);
                url_prefix = raw[..raw.len() - stripped.len()].to_owned();

                stripped
                    .parse::<Url>()
                    .inspect_err(|e| {
                        tracing::warn!(
                            ?e,
                            env_var = %param.variable,
                            "failed to parse url for db branch connection string, \
                             portforward will not be made"
                        );
                    })
                    .ok()?
            }),
            None => None,
        };

        let to_remote = |value: &str| {
            value
                .parse()
                .map_or_else(|_| RemoteAddr::Hostname(value.to_owned()), RemoteAddr::Ip)
        };

        let resolved_port: Option<u16> = match &port {
            Some(param) => Some(
                param
                    .resolve(vars, "port")?
                    .parse()
                    .inspect_err(|e| {
                        tracing::warn!(
                            env_var = %param.variable,
                            ?e,
                            "failed to parse u16 from db branch port env var, \
                             portforward will not be made"
                        );
                    })
                    .ok()?,
            ),
            None => None,
        };

        let (remote_host, port_val) = match (&url, &host) {
            // Host and port share one var as `host:port`; split on the last colon so IPv6
            // hosts (which contain colons) still parse.
            (None, Some(host)) if resolved_port.is_none() => {
                let value = host.resolve(vars, "host")?;
                let (host_str, port_str) = value.rsplit_once(':')?;
                let port_val: u16 = port_str
                    .parse()
                    .inspect_err(|e| {
                        tracing::warn!(
                            env_var = %host.variable,
                            ?e,
                            "failed to parse port from db branch host:port env var, \
                             portforward will not be made"
                        );
                    })
                    .ok()?;

                (to_remote(host_str), port_val)
            }
            _ => {
                let host_val = match &host {
                    Some(host) => host.resolve(vars, "host")?.to_owned(),
                    None => url.as_ref()?.host_str()?.to_owned(),
                };
                let port_val = match resolved_port {
                    Some(port) => port,
                    None => url.as_ref()?.port()?,
                };

                (to_remote(&host_val), port_val)
            }
        };

        let user = user.and_then(|param| param.resolve(vars, "user").map(str::to_owned));
        let password =
            password.and_then(|param| param.resolve(vars, "password").map(str::to_owned));
        let database =
            database.and_then(|param| param.resolve(vars, "database").map(str::to_owned));

        let conn_info = match &mut url {
            // The source URL is kept whole so its query params and scheme survive; only
            // what a param resolved is written over it.
            Some(url) => {
                if let Some(database) = &database {
                    url.set_path(database);
                }
                if let Some(user) = &user {
                    let _ = url.set_username(user);
                }
                if let Some(password) = &password {
                    let _ = url.set_password(Some(password));
                }

                ConnInfo::ReplaceInUrl {
                    url: url.clone(),
                    prefix: url_prefix,
                    query_overrides,
                }
            }
            None => scheme.zip(user).zip(password).map_or(
                ConnInfo::HostPort,
                |((scheme, user), password)| {
                    if scheme == "mssql" {
                        ConnInfo::BuildMssql {
                            user,
                            password,
                            database,
                        }
                    } else {
                        ConnInfo::BuildUrl {
                            scheme,
                            user,
                            password,
                            database,
                            query_overrides,
                        }
                    }
                },
            ),
        };

        let (host, port) = (remote_host, port_val);

        Some(((host, port), PortMapping { db_id, conn_info }))
    });

    let mut mappings: HashMap<(RemoteAddr, u16), Vec<PortMapping>> = HashMap::new();
    for (address, mapping) in resolved {
        mappings.entry(address).or_default().push(mapping);
    }
    mappings
}

fn remote_host(remote: &RemoteAddr) -> String {
    match remote {
        RemoteAddr::Ip(ip) => ip.to_string(),
        RemoteAddr::Hostname(host) => host.clone(),
    }
}

struct PortforwardFileGuard {
    path: PathBuf,
}

impl Drop for PortforwardFileGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            tracing::warn!(
                ?err,
                path = %self.path.display(),
                "failed to remove portforward session file"
            );
        }
    }
}

/// Resolves this session's DB branch connections and attaches them to daemon-owned forwards.
///
/// The intproxy reads the target's original database environment through `conn`, resolves each
/// configured branch endpoint, asks the local daemon to create or reuse a matching forward, and
/// rewrites the resulting connection strings with the daemon's local addresses. It publishes those
/// strings in the per-process file consumed by `mirrord db-branches connections`, but it does not
/// own or run the forwarding tasks.
///
/// `operator_session_id` identifies the remote operator session and is shown by the connections
/// command. `local_session_id` identifies this intproxy to the local daemon and acts as its claim
/// on each shared forward.
pub(super) async fn setup(
    config: &LayerConfig,
    conn: &mut AgentConnection,
    operator_session_id: u64,
    local_session_id: &str,
    key: &str,
    connect_info: mirrord_intproxy::agent_conn::AgentConnectInfo,
    daemon: &crate::ui::DaemonClient,
) -> Result<(), SetupError> {
    let portforwards = extract_portforward_configs(&config.feature.db_branches, key);

    let env_vars_select = portforwards
        .iter()
        .flat_map(|pf| pf.envs.variables())
        .collect();

    conn.connection
        .send(ClientMessage::GetEnvVarsRequest(GetEnvVarsRequest {
            env_vars_filter: Default::default(),
            env_vars_select,
        }))
        .await;

    let vars = match conn.connection.recv().await {
        Some(DaemonMessage::GetEnvVarsResponse(Ok(env_vars))) => env_vars,
        Some(DaemonMessage::GetEnvVarsResponse(Err(err))) => {
            return Err(SetupError::AgentError(err));
        }
        Some(other) => return Err(SetupError::UnexpectedAgentMessage(Box::new(other))),
        None => return Err(SetupError::AgentConnectionDropped),
    };

    let port_mappings = resolve_port_mappings(portforwards, &vars);
    let mut portforward_mappings = Vec::with_capacity(port_mappings.len());

    for ((remote, port), mappings) in port_mappings {
        let Some(db_id) = mappings.first().map(|mapping| mapping.db_id.clone()) else {
            continue;
        };
        let remote_host = remote_host(&remote);
        let response = daemon
            .attach_db_portforward(&crate::ui::db_portforwards::DbPortForwardAttachRequest {
                session_id: local_session_id.to_owned(),
                identity: crate::ui::db_portforwards::DbPortForwardIdentity {
                    kube_context: config.kube_context.clone(),
                    namespace: config.target.namespace.clone(),
                    db_id,
                    remote_host,
                    remote_port: port,
                },
                config: Box::new(config.clone()),
                connect_info: connect_info.clone(),
            })
            .await
            .map_err(SetupError::Daemon)?;

        portforward_mappings.extend(mappings.into_iter().map(|mapping| Portforward {
            db_id: mapping.db_id,
            connection_string: mapping.conn_info.connection_string(response.local),
        }));
    }

    let pf_guard = {
        let session = PortforwardSession {
            portforwards: portforward_mappings,
            key: key.to_owned(),
            session_id: operator_session_id,
        };

        let pf_dir = portforward_session_dir();
        tokio::fs::create_dir_all(&pf_dir)
            .await
            .map_err(SetupError::CreateDir)?;

        let pf_path = pf_dir.join(format!("{}.json", std::process::id()));
        let json = serde_json::to_vec(&session)?;
        tokio::fs::write(&pf_path, json)
            .await
            .map_err(SetupError::WriteFile)?;

        PortforwardFileGuard { path: pf_path }
    };

    tokio::spawn(async move {
        let _pf_guard = pf_guard;
        std::future::pending::<()>().await;
    });

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use mirrord_config::feature::database_branches::{
        BranchBaseConfig, CockroachdbBranchConfig, ConnectionParamsConfig, ConnectionParamsVars,
        ConnectionSource, DatabaseBranchConfig, DatabaseBranchesConfig, DatabaseSourceConfig,
        MysqlBranchConfig, ParamSource, PgAdditionalDatabaseConfig, PgBranchConfig,
        TargetEnvironmentVariableSource,
    };

    use super::*;
    use crate::config::RemoteAddr;
    fn base(id: Option<&str>) -> BranchBaseConfig {
        BranchBaseConfig {
            id: id.map(str::to_owned),
            ttl_secs: Some(300),
            ..Default::default()
        }
    }

    fn database(connection: ConnectionSource) -> DatabaseSourceConfig {
        DatabaseSourceConfig {
            name: None,
            connection,
        }
    }

    fn mysql(id: Option<&str>, conn: ConnectionSource) -> DatabaseBranchConfig {
        DatabaseBranchConfig::Mysql(Box::new(MysqlBranchConfig {
            base: base(id),
            pod: Default::default(),
            database: database(conn),
            copy: Default::default(),
            iam_auth: None,
            migrations: None,
        }))
    }

    fn cockroachdb(id: Option<&str>, conn: ConnectionSource) -> DatabaseBranchConfig {
        DatabaseBranchConfig::Cockroachdb(Box::new(CockroachdbBranchConfig {
            base: base(id),
            pod: Default::default(),
            database: database(conn),
            copy: Default::default(),
            migrations: None,
        }))
    }

    fn url_env(var: &str) -> ConnectionSource {
        ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::Env {
                container: None,
                variable: var.to_owned(),
                value: None,
            },
        }
    }

    fn var(name: &str) -> ParamVar {
        ParamVar::plain(name.to_owned())
    }

    fn pattern_var(name: &str, pattern: &str) -> ParamVar {
        ParamVar {
            variable: name.to_owned(),
            pattern: Some(pattern.to_owned()),
        }
    }

    // --- extract_portforward_configs ---

    #[test]
    fn extract_url_env() {
        let config = DatabaseBranchesConfig::Inline(vec![mysql(Some("db1"), url_env("DB_URL"))]);
        let result = extract_portforward_configs(&config, "key");

        assert_eq!(result.len(), 1);
        let pf = result.into_iter().next().unwrap();
        assert_eq!(
            pf.envs,
            Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: Some("mysql"),
            }
        );
        assert_eq!(pf.db_id, "db1");
    }

    #[test]
    fn extract_url_secret_skipped() {
        let conn = ConnectionSource::Url {
            url: TargetEnvironmentVariableSource::Secret {
                name: "db-secret".to_owned(),
                key: "url".to_owned(),
                env_var_name: None,
            },
        };
        let config = DatabaseBranchesConfig::Inline(vec![mysql(Some("db3"), conn)]);
        assert!(extract_portforward_configs(&config, "key").is_empty());
    }

    #[test]
    fn extract_params_all_variables() {
        let conn = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(ParamSource::Variable("H".to_owned()).into()),
                port: Some(ParamSource::Variable("P".to_owned()).into()),
                user: Some(ParamSource::Variable("U".to_owned()).into()),
                password: Some(ParamSource::Variable("PW".to_owned()).into()),
                database: Some(ParamSource::Variable("DB".to_owned()).into()),
                extra: Default::default(),
            },
        }));
        let config = DatabaseBranchesConfig::Inline(vec![mysql(Some("db5"), conn)]);
        let result = extract_portforward_configs(&config, "key");

        assert_eq!(result.len(), 1);
        let pf = result.into_iter().next().unwrap();
        assert_eq!(
            pf.envs,
            Envs {
                url: None,
                host: Some(var("H")),
                port: Some(var("P")),
                user: Some(var("U")),
                password: Some(var("PW")),
                database: Some(var("DB")),
                scheme: Some("mysql"),
            }
        );
    }

    /// CockroachDB is PostgreSQL-wire-compatible, so its params-based branch renders a
    /// `postgresql` scheme rather than a `cockroachdb` one the app's PG driver would reject.
    #[test]
    fn extract_cockroachdb_params_uses_postgresql_scheme() {
        let conn = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(ParamSource::Variable("H".to_owned()).into()),
                port: Some(ParamSource::Variable("P".to_owned()).into()),
                user: Some(ParamSource::Variable("U".to_owned()).into()),
                password: Some(ParamSource::Variable("PW".to_owned()).into()),
                database: Some(ParamSource::Variable("DB".to_owned()).into()),
                extra: Default::default(),
            },
        }));
        let config = DatabaseBranchesConfig::Inline(vec![cockroachdb(Some("crdb1"), conn)]);
        let result = extract_portforward_configs(&config, "key");

        assert_eq!(result.len(), 1);
        let pf = result.into_iter().next().unwrap();
        assert_eq!(
            pf.envs,
            Envs {
                url: None,
                host: Some(var("H")),
                port: Some(var("P")),
                user: Some(var("U")),
                password: Some(var("PW")),
                database: Some(var("DB")),
                scheme: Some("postgresql"),
            }
        );
    }

    /// The recommended CockroachDB setup keeps the whole connection string in one env var and
    /// carves host and port out of it with `value_pattern` params. Those params must still
    /// produce a portforward - dropping them leaves the branch invisible to
    /// `mirrord db-branches connections` even though the branch itself is up.
    #[test]
    fn extract_cockroachdb_pattern_params_carries_the_patterns() {
        let conn = ConnectionSource::Params(Box::new(ConnectionParamsConfig {
            source_type: None,
            params: ConnectionParamsVars {
                url: None,
                host: Some(
                    ParamSource::Pattern {
                        env_var_name: "COCKROACH_URL".to_owned(),
                        value_pattern: "@(?P<host>[^:/]+)".to_owned(),
                    }
                    .into(),
                ),
                port: Some(
                    ParamSource::Pattern {
                        env_var_name: "COCKROACH_URL".to_owned(),
                        value_pattern: ":(?P<port>[0-9]+)/".to_owned(),
                    }
                    .into(),
                ),
                user: None,
                password: None,
                database: None,
                extra: Default::default(),
            },
        }));
        let config = DatabaseBranchesConfig::Inline(vec![cockroachdb(Some("crdb2"), conn)]);
        let result = extract_portforward_configs(&config, "key");

        assert_eq!(result.len(), 1);
        let pf = result.into_iter().next().unwrap();
        assert_eq!(
            pf.envs,
            Envs {
                url: None,
                host: Some(pattern_var("COCKROACH_URL", "@(?P<host>[^:/]+)")),
                port: Some(pattern_var("COCKROACH_URL", ":(?P<port>[0-9]+)/")),
                user: None,
                password: None,
                database: None,
                scheme: Some("postgresql"),
            }
        );
    }

    // --- resolve_port_mappings ---

    #[test]
    fn resolve_url_happy_path() {
        let pf = Pf {
            envs: Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: None,
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([(
            "DB_URL".to_owned(),
            "postgresql://user:pass@db.example.com:5432/mydb".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        assert_eq!(result.len(), 1);
        let key = (RemoteAddr::Hostname("db.example.com".to_owned()), 5432);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .unwrap();
        assert_eq!(mapping.db_id, "branch-1");
        assert!(matches!(mapping.conn_info, ConnInfo::ReplaceInUrl { .. }));
    }

    /// A `url` param need not carry every component - a port or database declared beside it
    /// wins, the same way it does when the operator builds the source connection. Without
    /// this the forward is dropped outright, because a portless URL has nothing to bind.
    #[test]
    fn resolve_url_takes_port_and_database_from_declared_params() {
        let pf = Pf {
            envs: Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: Some(var("DB_PORT")),
                user: None,
                password: None,
                database: Some(var("DB_NAME")),
                scheme: None,
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([
            (
                "DB_URL".to_owned(),
                "mysql://user:pass@db.example.com/from_url".to_owned(),
            ),
            ("DB_PORT".to_owned(), "3307".to_owned()),
            ("DB_NAME".to_owned(), "from_param".to_owned()),
        ]);

        let result = resolve_port_mappings([pf].into(), &vars);

        let key = (RemoteAddr::Hostname("db.example.com".to_owned()), 3307);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .expect("declared port should be used");
        let ConnInfo::ReplaceInUrl { url, .. } = &mapping.conn_info else {
            panic!("expected ReplaceInUrl, got {:?}", mapping.db_id);
        };
        assert_eq!(url.path(), "/from_param");
    }

    /// A `user` or `password` declared beside a `url` wins over the credentials the URL itself
    /// carries, like every other component.
    #[test]
    fn resolve_url_takes_credentials_from_declared_params() {
        let pf = Pf {
            envs: Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: None,
                user: Some(var("DB_USER")),
                password: Some(var("DB_PASS")),
                database: None,
                scheme: Some("mysql"),
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([
            (
                "DB_URL".to_owned(),
                "mysql://url_user:url_pass@db.example.com:3306/appdb".to_owned(),
            ),
            ("DB_USER".to_owned(), "param_user".to_owned()),
            ("DB_PASS".to_owned(), "param_pass".to_owned()),
        ]);

        let result = resolve_port_mappings([pf].into(), &vars);

        let key = (RemoteAddr::Hostname("db.example.com".to_owned()), 3306);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .expect("forward should be made");
        let ConnInfo::ReplaceInUrl { url, .. } = &mapping.conn_info else {
            panic!("expected ReplaceInUrl");
        };
        assert_eq!(url.username(), "param_user");
        assert_eq!(url.password(), Some("param_pass"));
        assert_eq!(
            url.path(),
            "/appdb",
            "database should still come from the url"
        );
    }

    /// The operator hands the app back its own URL shape, so a JDBC app's redirect env var
    /// carries a `jdbc:` prefix. Parsed raw it yields no host at all and the forward vanishes
    /// with no warning, because `Url::parse` succeeds on a cannot-be-a-base URL.
    #[test]
    fn resolve_url_reads_a_jdbc_prefixed_value() {
        let pf = Pf {
            envs: Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: Some("mysql"),
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([(
            "DB_URL".to_owned(),
            "jdbc:mysql://db.example.com:3306/app_db?useSSL=false".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        let key = (RemoteAddr::Hostname("db.example.com".to_owned()), 3306);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .expect("a jdbc url must produce a forward");
        let local = "127.0.0.1:5000".parse().unwrap();
        let published = mapping.conn_info.connection_string(local);
        // A connection string can carry credentials, so the failure message reports only
        // whether the expected prefix is there, never the string itself.
        let expected = "jdbc:mysql://127.0.0.1:5000";

        assert!(
            published.starts_with(expected),
            "the published string must start with `{expected}`, which a jdbc driver needs"
        );
    }

    /// A `url` param carries a `value_pattern` like every other slot: the URL lives in a span
    /// of a larger value, and the operator rewrites that same span. Parsing the whole value
    /// would fail and drop the forward.
    #[test]
    fn resolve_url_extracts_from_a_pattern_source() {
        let pf = Pf {
            envs: Envs {
                url: Some(pattern_var("APP_CONN", "url=(?P<url>[^;]+)")),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: Some("mysql"),
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([(
            "APP_CONN".to_owned(),
            "driver=mysql;url=mysql://db.example.com:3306/app_db;pool=10".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        assert!(
            result.contains_key(&(RemoteAddr::Hostname("db.example.com".to_owned()), 3306)),
            "pattern-sourced url should resolve"
        );
    }

    /// The URL still supplies what no param overrides.
    #[test]
    fn resolve_url_keeps_its_own_port_without_an_override() {
        let pf = Pf {
            envs: Envs {
                url: Some(ParamVar::plain("DB_URL".to_owned())),
                host: None,
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: None,
            },
            db_id: "branch-1".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([(
            "DB_URL".to_owned(),
            "mysql://user:pass@db.example.com:3306/appdb".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        assert!(
            result.contains_key(&(RemoteAddr::Hostname("db.example.com".to_owned()), 3306)),
            "url port should be used when nothing overrides it"
        );
    }

    #[test]
    fn resolve_params_build_url() {
        let pf = Pf {
            envs: Envs {
                url: None,
                host: Some(var("H")),
                port: Some(var("P")),
                user: Some(var("U")),
                password: Some(var("PW")),
                database: Some(var("DB")),
                scheme: Some("postgresql"),
            },
            db_id: "branch-2".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([
            ("H".to_owned(), "db.host.com".to_owned()),
            ("P".to_owned(), "5432".to_owned()),
            ("U".to_owned(), "admin".to_owned()),
            ("PW".to_owned(), "secret".to_owned()),
            ("DB".to_owned(), "mydb".to_owned()),
        ]);

        let result = resolve_port_mappings([pf].into(), &vars);

        assert_eq!(result.len(), 1);
        let key = (RemoteAddr::Hostname("db.host.com".to_owned()), 5432);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .unwrap();
        assert_eq!(mapping.db_id, "branch-2");
        assert!(matches!(
            mapping.conn_info,
            ConnInfo::BuildUrl {
                scheme: "postgresql",
                ..
            }
        ));
    }

    #[test]
    fn resolve_params_mssql_build() {
        let pf = Pf {
            envs: Envs {
                url: None,
                host: Some(var("H")),
                port: Some(var("P")),
                user: Some(var("U")),
                password: Some(var("PW")),
                database: None,
                scheme: Some("mssql"),
            },
            db_id: "mssql-branch".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([
            ("H".to_owned(), "10.0.0.5".to_owned()),
            ("P".to_owned(), "1433".to_owned()),
            ("U".to_owned(), "sa".to_owned()),
            ("PW".to_owned(), "pass".to_owned()),
        ]);

        let result = resolve_port_mappings([pf].into(), &vars);

        let key = (RemoteAddr::Ip("10.0.0.5".parse().unwrap()), 1433);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .unwrap();
        assert!(matches!(mapping.conn_info, ConnInfo::BuildMssql { .. }));
    }

    #[test]
    fn resolve_combined_host_port() {
        let pf = Pf {
            envs: Envs {
                url: None,
                host: Some(var("SPANNER_EMULATOR_HOST")),
                port: None,
                user: None,
                password: None,
                database: None,
                scheme: None,
            },
            db_id: "spanner-branch".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([(
            "SPANNER_EMULATOR_HOST".to_owned(),
            "10.0.0.9:9010".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        let key = (RemoteAddr::Ip("10.0.0.9".parse().unwrap()), 9010);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .unwrap();
        assert_eq!(mapping.db_id, "spanner-branch");
        assert!(matches!(mapping.conn_info, ConnInfo::HostPort));
    }

    /// `value_pattern` params carve host and port out of a URL-shaped env var. The operator
    /// substitutes exactly those spans with the branch address before the var reaches the
    /// portforward setup, so resolution must read them back through the same patterns - a
    /// value like this one can never parse as a bare host or a bare port.
    #[test]
    fn resolve_pattern_params_extracts_from_rewritten_url() {
        let pf = Pf {
            envs: Envs {
                url: None,
                host: Some(pattern_var("COCKROACH_URL", "@(?P<host>[^:/]+)")),
                port: Some(pattern_var("COCKROACH_URL", ":(?P<port>[0-9]+)/")),
                user: None,
                password: None,
                database: None,
                scheme: Some("postgresql"),
            },
            db_id: "crdb-branch".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        // The operator has already swapped the source address for the branch pod's.
        let vars = HashMap::from([(
            "COCKROACH_URL".to_owned(),
            "postgresql://root@10.244.1.7:26257/defaultdb?sslmode=disable".to_owned(),
        )]);

        let result = resolve_port_mappings([pf].into(), &vars);

        assert_eq!(result.len(), 1);
        let key = (RemoteAddr::Ip("10.244.1.7".parse().unwrap()), 26257);
        let mapping = result
            .get(&key)
            .and_then(|mappings| mappings.first())
            .unwrap();
        assert_eq!(mapping.db_id, "crdb-branch");
        // No user/password params, so the local string falls back to a bare address.
        assert!(matches!(mapping.conn_info, ConnInfo::HostPort));
    }

    /// A pattern that finds nothing in the value must skip the forward, not panic or
    /// forward to a half-parsed address.
    #[test]
    fn resolve_pattern_params_without_a_match_skips_the_forward() {
        let pf = Pf {
            envs: Envs {
                url: None,
                host: Some(pattern_var("COCKROACH_URL", "@(?P<host>[^:/]+)")),
                port: Some(pattern_var("COCKROACH_URL", ":(?P<port>[0-9]+)/")),
                user: None,
                password: None,
                database: None,
                scheme: Some("postgresql"),
            },
            db_id: "crdb-branch".to_owned(),
            query_overrides: BTreeMap::new(),
        };
        let vars = HashMap::from([("COCKROACH_URL".to_owned(), "not a url".to_owned())]);

        assert!(resolve_port_mappings([pf].into(), &vars).is_empty());
    }

    // --- query param overrides ---

    fn pg(id: Option<&str>, conn: ConnectionSource) -> DatabaseBranchConfig {
        DatabaseBranchConfig::Pg(Box::new(PgBranchConfig {
            base: base(id),
            pod: Default::default(),
            database: database(conn),
            copy: Default::default(),
            connection_settings: Default::default(),
            query_params: BTreeMap::from([("sslmode".to_owned(), "disable".to_owned())]),
            iam_auth: None,
            migrations: None,
            additional_databases: Vec::new(),
        }))
    }

    #[test]
    fn extract_pg_captures_query_params() {
        let config = DatabaseBranchesConfig::Inline(vec![pg(Some("db1"), url_env("DB_URL"))]);
        let result = extract_portforward_configs(&config, "key");

        let pf = result.into_iter().next().unwrap();
        assert_eq!(
            pf.query_overrides,
            BTreeMap::from([("sslmode".to_owned(), Some("disable".to_owned()))])
        );
    }

    /// The additional databases of a pg branch sit on the branch's own pod: each connection
    /// is listed with its own database, and all of them go through the one forward that
    /// the pod's address gets.
    #[test]
    fn pg_additional_databases_share_the_branch_forward() {
        let DatabaseBranchConfig::Pg(mut branch) = pg(Some("db1"), url_env("DB_URL")) else {
            unreachable!("pg() builds a pg branch");
        };
        branch.additional_databases = vec![
            PgAdditionalDatabaseConfig {
                name: "analytics".to_owned(),
                connection: Some(url_env("ANALYTICS_URL")),
                copy: Default::default(),
            },
            PgAdditionalDatabaseConfig {
                name: "audit".to_owned(),
                connection: None,
                copy: Default::default(),
            },
        ];
        let config = DatabaseBranchesConfig::Inline(vec![DatabaseBranchConfig::Pg(branch)]);

        let portforwards = extract_portforward_configs(&config, "key");
        assert_eq!(
            portforwards.len(),
            2,
            "one forward per connection: {portforwards:?}"
        );
        assert!(portforwards.iter().all(|pf| pf.db_id == "db1"));

        // The operator already rewrote both vars to the branch pod.
        let vars = HashMap::from([
            (
                "DB_URL".to_owned(),
                "postgresql://postgres:pw@10.0.0.5:5432/app".to_owned(),
            ),
            (
                "ANALYTICS_URL".to_owned(),
                "postgresql://postgres:pw@10.0.0.5:5432/analytics".to_owned(),
            ),
        ]);
        let mappings = resolve_port_mappings(portforwards, &vars);
        assert_eq!(mappings.len(), 1, "one branch pod, one forward");

        let local: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let mut paths = mappings
            .values()
            .flatten()
            .map(|mapping| {
                mapping
                    .conn_info
                    .connection_string(local)
                    .parse::<Url>()
                    .unwrap()
                    .path()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths, ["/analytics", "/app"]);
    }

    /// The source URL's own `sslmode=require` describes the source's TLS setup; the branch
    /// pod serves no TLS, so the user's override must replace it in the local string.
    #[test]
    fn replace_in_url_applies_query_override() {
        let conn_info = ConnInfo::ReplaceInUrl {
            prefix: String::new(),
            url: "postgresql://user:pass@db.example.com:5432/mydb?sslmode=require&app=x"
                .parse()
                .unwrap(),
            query_overrides: BTreeMap::from([("sslmode".to_owned(), Some("disable".to_owned()))]),
        };
        let local: SocketAddr = "127.0.0.1:5555".parse().unwrap();

        assert_eq!(
            conn_info.connection_string(local),
            "postgresql://user:pass@127.0.0.1:5555/mydb?app=x&sslmode=disable"
        );
    }

    #[test]
    fn replace_in_url_without_overrides_keeps_query_verbatim() {
        let conn_info = ConnInfo::ReplaceInUrl {
            prefix: String::new(),
            url: "postgresql://user:pass@db.example.com:5432/mydb?sslmode=require"
                .parse()
                .unwrap(),
            query_overrides: BTreeMap::new(),
        };
        let local: SocketAddr = "127.0.0.1:5555".parse().unwrap();

        assert_eq!(
            conn_info.connection_string(local),
            "postgresql://user:pass@127.0.0.1:5555/mydb?sslmode=require"
        );
    }

    #[test]
    fn build_url_appends_query_overrides() {
        let conn_info = ConnInfo::BuildUrl {
            scheme: "postgresql",
            user: "admin".to_owned(),
            password: "secret".to_owned(),
            database: Some("mydb".to_owned()),
            query_overrides: BTreeMap::from([("sslmode".to_owned(), Some("disable".to_owned()))]),
        };
        let local: SocketAddr = "127.0.0.1:5555".parse().unwrap();

        assert_eq!(
            conn_info.connection_string(local),
            "postgresql://admin:secret@127.0.0.1:5555/mydb?sslmode=disable"
        );
    }

    /// A MONGODB-AWS branch keeps the source URL otherwise verbatim in the local string,
    /// so its IAM auth params must be removed - the branch pod cannot serve `MONGODB-AWS`
    /// or `$external`, and with no userinfo in the URL there are no credentials to pair a
    /// SCRAM mechanism with.
    #[test]
    fn extract_mongodb_iam_removes_auth_params() {
        use mirrord_config::feature::database_branches::{IamAuthConfig, MongodbBranchConfig};

        let with_iam = DatabaseBranchConfig::Mongodb(Box::new(MongodbBranchConfig {
            base: base(Some("db1")),
            pod: Default::default(),
            database: database(url_env("MONGO_URL")),
            copy: Default::default(),
            iam_auth: Some(IamAuthConfig::AwsRds {
                region: None,
                access_key_id: None,
                secret_access_key: None,
                session_token: None,
            }),
        }));
        let config = DatabaseBranchesConfig::Inline(vec![with_iam]);
        let pf = extract_portforward_configs(&config, "key")
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            pf.query_overrides,
            BTreeMap::from([
                ("authSource".to_owned(), None),
                ("authMechanism".to_owned(), None),
                ("authMechanismProperties".to_owned(), None),
            ])
        );

        let without_iam = DatabaseBranchConfig::Mongodb(Box::new(MongodbBranchConfig {
            base: base(Some("db2")),
            pod: Default::default(),
            database: database(url_env("MONGO_URL")),
            copy: Default::default(),
            iam_auth: None,
        }));
        let config = DatabaseBranchesConfig::Inline(vec![without_iam]);
        let pf = extract_portforward_configs(&config, "key")
            .into_iter()
            .next()
            .unwrap();
        assert!(pf.query_overrides.is_empty());
    }

    #[test]
    fn replace_in_url_removes_mongodb_aws_auth_params() {
        let removals = BTreeMap::from([
            ("authSource".to_owned(), None),
            ("authMechanism".to_owned(), None),
            ("authMechanismProperties".to_owned(), None),
        ]);
        let local: SocketAddr = "127.0.0.1:5555".parse().unwrap();

        let conn_info = ConnInfo::ReplaceInUrl {
            prefix: String::new(),
            url: "mongodb://cluster0.example.mongodb.net:27017/appdb?authSource=%24external&authMechanism=MONGODB-AWS&retryWrites=true"
                .parse()
                .unwrap(),
            query_overrides: removals.clone(),
        };
        assert_eq!(
            conn_info.connection_string(local),
            "mongodb://127.0.0.1:5555/appdb?retryWrites=true"
        );

        // Removing every pair must drop the query entirely, not leave a dangling `?`.
        let conn_info = ConnInfo::ReplaceInUrl {
            prefix: String::new(),
            url: "mongodb://cluster0.example.mongodb.net:27017/appdb?authSource=%24external&authMechanism=MONGODB-AWS"
                .parse()
                .unwrap(),
            query_overrides: removals,
        };
        assert_eq!(
            conn_info.connection_string(local),
            "mongodb://127.0.0.1:5555/appdb"
        );
    }

    #[test]
    fn build_url_mongodb_auth_source_survives_overrides() {
        let local: SocketAddr = "127.0.0.1:5555".parse().unwrap();

        let conn_info = ConnInfo::BuildUrl {
            scheme: "mongodb",
            user: "admin".to_owned(),
            password: "secret".to_owned(),
            database: None,
            query_overrides: BTreeMap::from([("retryWrites".to_owned(), Some("false".to_owned()))]),
        };
        assert_eq!(
            conn_info.connection_string(local),
            "mongodb://admin:secret@127.0.0.1:5555?retryWrites=false&authSource=admin"
        );

        // Even an `authSource` removal cannot strip it from a built mongo URL: the branch
        // root user lives in `admin`, and the built URL carries its credentials.
        let conn_info = ConnInfo::BuildUrl {
            scheme: "mongodb",
            user: "admin".to_owned(),
            password: "secret".to_owned(),
            database: None,
            query_overrides: BTreeMap::from([("authSource".to_owned(), None)]),
        };
        assert_eq!(
            conn_info.connection_string(local),
            "mongodb://admin:secret@127.0.0.1:5555?authSource=admin"
        );
    }
}
