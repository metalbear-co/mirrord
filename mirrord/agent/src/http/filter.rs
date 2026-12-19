use std::{
    fmt::Debug,
    io::{self, Read},
    num::NonZeroU64,
    ops::Not,
    sync::{Arc, LazyLock},
    time::Duration,
};

use fancy_regex::Regex;
use http::HeaderMap;
use hyper::http::request::Parts;
use mirrord_agent_env::envs::JAQ_TIME_LIMIT;
use mirrord_jaq::sandbox::{self, Config, Filter, Sandbox};
use mirrord_nightly_polyfill::error::Report;
use mirrord_protocol::tcp::HttpMethodFilter;
use serde_json::Value;
use serde_json_path::JsonPath;
use tracing::Level;

/// Evaluates the [`HttpFilter::HeaderJq`] filters of every client, in worker processes that a
/// hostile filter can exhaust without taking the agent down. Holds why it could not be created
/// instead, so that only those filters fail.
///
/// Created when the first `header_jq` filter arrives, so an agent process that never gets one
/// has no workers.
static JQ_SANDBOX: LazyLock<Result<Sandbox, Arc<io::Error>>> = LazyLock::new(|| {
    let config = Config {
        wall_time: *HEADER_JQ_TIME_LIMIT,
        memory: JQ_WORKER_MEMORY,
        ..Config::default()
    };
    Sandbox::new(config).map_err(|error| {
        tracing::warn!(
            error = %Report::new(&error),
            "Failed to create the jq sandbox, `header_jq` filters will be refused"
        );
        Arc::new(error)
    })
});

/// 16MiB heap memory of one jq worker. Small enough that both workers at their limit leave the agent
/// room within its default 100Mi memory limit: running out of memory there kills the whole
/// container, not only the worker.
// `unwrap` on a constant that is not zero, checked when compiling.
const JQ_WORKER_MEMORY: NonZeroU64 = NonZeroU64::new(16 << 20).unwrap();

/// `agent.jaq_time_limit`: how long a [`HttpFilter::HeaderJq`] filter may take on one request.
static HEADER_JQ_TIME_LIMIT: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_secs(JAQ_TIME_LIMIT.try_from_env().ok().flatten().unwrap_or(1))
});

/// Currently supported filtering criterias.
#[derive(Debug, Clone)]
pub enum HttpFilter {
    /// Header based filter.
    ///
    /// This [`Regex`] should be used against each header after transforming it to `k: v` format.
    Header(Regex),
    /// Path based filter.
    Path(Regex),
    /// Filter composed of multiple filters.
    Composite {
        /// If true, all filters must match, otherwise any filter can match.
        all: bool,
        /// Filters to use.
        filters: Vec<HttpFilter>,
    },
    Method(HttpMethodFilter),

    /// Filter based on request body
    Body(HttpBodyFilter),

    /// jq filter run on each header, formatted like in [`HttpFilter::Header`]. Matches when it
    /// outputs `true` for any of them.
    HeaderJq {
        sandbox: Sandbox,
        filter: Filter,
    },
}

#[derive(thiserror::Error, Debug)]
pub enum FilterCreationError {
    #[error("error compiling regex: {0}")]
    Regex(#[from] Box<fancy_regex::Error>),

    #[error("error compiling jsonpath query: {0}")]
    JsonPath(#[from] serde_json_path::ParseError),

    #[error("error compiling jq expression: {0}")]
    Jq(#[from] sandbox::Error),
}

#[derive(Debug, Clone)]
pub enum HttpBodyFilter {
    Json { query: JsonPath, matches: Regex },
}

impl TryFrom<&mirrord_protocol::tcp::HttpBodyFilter> for HttpBodyFilter {
    type Error = FilterCreationError;

    fn try_from(value: &mirrord_protocol::tcp::HttpBodyFilter) -> Result<Self, Self::Error> {
        Ok(match value {
            mirrord_protocol::tcp::HttpBodyFilter::Json { query, matches } => Self::Json {
                query: JsonPath::parse(query)?,
                matches: Regex::new(matches).map_err(Box::new)?,
            },
        })
    }
}

impl HttpFilter {
    /// Converts the client's filter. A jq filter is compiled in the [`JQ_SANDBOX`], since
    /// compiling a hostile one can exhaust the stack just like running it.
    pub async fn new(
        filter: &mirrord_protocol::tcp::HttpFilter,
    ) -> Result<Self, FilterCreationError> {
        match filter {
            mirrord_protocol::tcp::HttpFilter::Header(header) => Ok(Self::Header(
                Regex::new(&format!("(?i){header}")).map_err(Box::new)?,
            )),
            mirrord_protocol::tcp::HttpFilter::Path(path) => Ok(Self::Path(
                Regex::new(&format!("(?i){path}")).map_err(Box::new)?,
            )),
            mirrord_protocol::tcp::HttpFilter::Method(method) => Ok(Self::Method(method.clone())),
            mirrord_protocol::tcp::HttpFilter::Composite { all, filters } => {
                let mut converted = Vec::with_capacity(filters.len());
                for filter in filters {
                    converted.push(Box::pin(Self::new(filter)).await?);
                }
                Ok(Self::Composite {
                    all: *all,
                    filters: converted,
                })
            }
            mirrord_protocol::tcp::HttpFilter::Body(http_body_filter) => {
                Ok(Self::Body(http_body_filter.try_into()?))
            }
            mirrord_protocol::tcp::HttpFilter::HeaderJq(query) => {
                let sandbox = JQ_SANDBOX.clone().map_err(sandbox::Error::Unavailable)?;
                let filter = sandbox.compile(query).await?;
                Ok(Self::HeaderJq { sandbox, filter })
            }
        }
    }

    /// Checks whether the given request [`Parts`] match this filter.
    #[tracing::instrument(level = Level::DEBUG, skip_all, fields(has_body = body.is_some()), ret)]
    pub async fn matches<T: Read + Copy>(&self, parts: &mut Parts, body: Option<T>) -> bool {
        match self {
            Self::Header(filter) => {
                let headers = parts
                    .extensions
                    .get_or_insert_with(|| NormalizedHeaders::from_headers(&parts.headers));

                headers.has_match(filter)
            }

            Self::Path(filter) => parts.uri.path_and_query().is_some_and(|path_and_query| {
                // For backward compatability, we first match path then we match path and query
                // together and return true if any of them matches
                let path = path_and_query.path();
                let matched = filter
                    .is_match(path)
                    .inspect_err(|error| {
                        tracing::error!(path, ?error, "Error while matching path");
                    })
                    .unwrap_or(false);
                if matched {
                    return true;
                }

                let path = path_and_query.as_str();
                filter
                    .is_match(path)
                    .inspect_err(|error| {
                        tracing::error!(path, ?error, "Error while matching path+query");
                    })
                    .unwrap_or(false)
            }),

            Self::Method(filter) => parts.method.as_str().eq_ignore_ascii_case(filter.as_ref()),

            Self::Composite { all: true, filters } => {
                // Since we require `body` to be Clone + Copy, each
                // iteration creates a new version that reads from the
                // beginning. Need to make sure that we don't read
                // anything from `body` before passing (copies of) it
                // to other fns.
                for filter in filters {
                    if Box::pin(filter.matches(parts, body)).await.not() {
                        return false;
                    }
                }
                true
            }
            Self::Composite {
                all: false,
                filters,
            } => {
                // Same as above
                for filter in filters {
                    if Box::pin(filter.matches(parts, body)).await {
                        return true;
                    }
                }
                false
            }
            Self::Body(filter) => {
                let Some(body) = body else { return false };

                match filter {
                    HttpBodyFilter::Json { query, matches } => {
                        let json = match serde_json::from_reader::<_, Value>(body) {
                            Ok(json) => json,
                            Err(error) => {
                                tracing::debug!(?error, "json filter failed to parse body json");
                                return false;
                            }
                        };

                        let results = query.query(&json);

                        results.iter().any(|v| {
                            match v {
                                Value::String(s) => matches.is_match(s),
                                other => matches.is_match(&other.to_string()),
                            }
                            .is_ok_and(|t| t)
                        })
                    }
                }
            }
            Self::HeaderJq { sandbox, filter } => {
                let headers = parts
                    .extensions
                    .get_or_insert_with(|| NormalizedHeaders::from_headers(&parts.headers));

                // Each header costs a worker round trip, and the worker compiles the filter again
                // for each one, which takes longer than running it. Room to optimize, if this
                // ever shows up: a sandbox request that runs one filter on many inputs and stops
                // at the first `true`, or a small cache of compiled filters in each worker.
                let any_header_matches = async {
                    for header in headers.0.iter() {
                        let verdict = match sandbox.input(header) {
                            Ok(input) => sandbox.evaluate(filter, &input).await,
                            Err(error) => Err(error),
                        };
                        match verdict {
                            Ok(true) => return true,
                            Ok(false) => {}
                            Err(error) => {
                                // Only the name: the value can be a secret, such as an
                                // `Authorization` token, in a request that isn't even mirrored
                                // or stolen.
                                let name = header
                                    .split_once(':')
                                    .map_or(header.as_str(), |(name, _)| name);
                                tracing::warn!(%error, header = name, ?filter, "failed to run jq filter");
                                // A header the filter raises an error on doesn't match, and gets
                                // no error here. Of the errors that do get here, those about one
                                // header leave the others to check. The rest would fail every
                                // header again, at the cost of a worker each for a limit.
                                match error {
                                    sandbox::Error::InvalidInput(_)
                                    | sandbox::Error::InputTooLarge { .. } => {}
                                    sandbox::Error::InvalidFilter(_)
                                    | sandbox::Error::FilterTooLarge { .. }
                                    | sandbox::Error::LimitExceeded(_)
                                    | sandbox::Error::WorkerDied(_)
                                    | sandbox::Error::Unavailable(_) => return false,
                                }
                            }
                        }
                    }
                    false
                };
                let time_limit = *HEADER_JQ_TIME_LIMIT;
                // Dropping an evaluation that is still running kills its worker.
                match tokio::time::timeout(time_limit, any_header_matches).await {
                    Ok(matched) => matched,
                    Err(_) => {
                        tracing::warn!(
                            ?time_limit,
                            ?filter,
                            "jq filter ran past its time limit on a request, which does not match"
                        );
                        false
                    }
                }
            }
        }
    }

    pub fn needs_body(&self) -> bool {
        match self {
            HttpFilter::Composite { filters, .. } => filters.iter().any(HttpFilter::needs_body),
            HttpFilter::Body(_) => true,
            _ => false,
        }
    }

    /// Whether this filter matches on headers, so on the client headers that a Restate
    /// invocation carries in its body too (see [`add_invocation_headers`]).
    pub fn reads_headers(&self) -> bool {
        match self {
            HttpFilter::Composite { filters, .. } => filters.iter().any(HttpFilter::reads_headers),
            HttpFilter::Header(_) | HttpFilter::HeaderJq { .. } => true,
            HttpFilter::Path(_) | HttpFilter::Method(_) | HttpFilter::Body(_) => false,
        }
    }

    /// Whether a [`Self::matches`] can `await` and block its tokio
    /// task for a significant amount of time.
    pub fn is_async(&self) -> bool {
        match self {
            HttpFilter::Composite { filters, .. } => filters.iter().any(HttpFilter::is_async),
            HttpFilter::HeaderJq { .. } => true,
            _ => false,
        }
    }
}

/// Makes [`HttpFilter::Header`] and [`HttpFilter::HeaderJq`] match `headers` too, next to the
/// request's own. `headers` are the client headers of a Restate invocation, read from its body
/// (see [`super::restate`]), formatted `name: value`.
pub fn add_invocation_headers(parts: &mut Parts, headers: Vec<String>) {
    parts
        .extensions
        .get_or_insert_with(|| NormalizedHeaders::from_headers(&parts.headers))
        .0
        .extend(headers);
}

/// [`HeaderMap`] entries formatted like `k: v` (format expected by
/// [`HttpFilter::Header`]), and the client headers of a Restate invocation
/// ([`add_invocation_headers`]). Computed and cached in [`Parts::extensions`] the first time
/// [`HttpFilter::matches`] or [`add_invocation_headers`] is called on [`Parts`].
#[derive(Clone, Debug)]
struct NormalizedHeaders(Vec<String>);

impl NormalizedHeaders {
    /// Checks whether any header in this set matches the given [`Regex`].
    fn has_match(&self, regex: &Regex) -> bool {
        self.0.iter().any(|header| {
            regex
                .is_match(header)
                .inspect_err(|error| {
                    tracing::error!(header, ?regex, ?error, "Error while matching header");
                })
                .unwrap_or_default()
        })
    }

    fn from_headers(headers: &HeaderMap) -> Self {
        Self(
            headers
                .iter()
                .filter_map(|(header_name, header_value)| {
                    header_value
                        .to_str()
                        .ok()
                        .map(|header_value| format!("{header_name}: {header_value}"))
                })
                .collect::<Vec<_>>(),
        )
    }
}

#[cfg(test)]
mod test {
    use std::{ops::Not, str::FromStr};

    use hyper::Request;
    use mirrord_protocol::tcp::{self, Filter, HttpMethodFilter};

    use super::HttpFilter;

    #[tokio::test]
    async fn matching_all_filter() {
        let tcp_filter = tcp::HttpFilter::Composite {
            all: true,
            filters: vec![
                tcp::HttpFilter::Header(Filter::new("brass-key: a-bazillion".to_owned()).unwrap()),
                tcp::HttpFilter::Path(Filter::new("path/to/v1".to_owned()).unwrap()),
                tcp::HttpFilter::Method(HttpMethodFilter::from_str("get").unwrap()),
            ],
        };

        // should match
        let mut input = Request::builder()
            .method("GET")
            .uri("https://www.balconia.gov/api/path/to/v1")
            .header("brass-key", "a-bazillion")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let filter = HttpFilter::new(&tcp_filter).await.unwrap();
        assert!(filter.matches::<&[u8]>(&mut input, None).await);

        // should fail
        let mut input = Request::builder()
            .method("POST")
            .uri("https://www.balconia.gov/api/path/to/v1")
            .header("brass-key", "nothin")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        assert!(filter.matches::<&[u8]>(&mut input, None).await.not());
    }

    #[tokio::test]
    async fn matching_any_filter() {
        let tcp_filter = tcp::HttpFilter::Composite {
            all: false,
            filters: vec![
                tcp::HttpFilter::Header(Filter::new("brass-key: a-bazillion".to_owned()).unwrap()),
                tcp::HttpFilter::Header(Filter::new("dungeon-key: heavy".to_owned()).unwrap()),
                tcp::HttpFilter::Path(Filter::new("path/to/v1".to_owned()).unwrap()),
                tcp::HttpFilter::Path(Filter::new("path/for/v8".to_owned()).unwrap()),
                tcp::HttpFilter::Method(HttpMethodFilter::from_str("get").unwrap()),
            ],
        };

        // should match
        let mut input = Request::builder()
            .method("GET")
            .uri("https://www.balconia.gov/api/path/to/v1")
            .header("brass-key", "nothin")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let filter = HttpFilter::new(&tcp_filter).await.unwrap();
        assert!(filter.matches::<&[u8]>(&mut input, None).await);

        // should fail
        let mut input = Request::builder()
            .method("POST")
            .uri("https://www.balconia.gov/api/path/to/v3")
            .header("brass-key", "nothin")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let filter = HttpFilter::new(&tcp_filter).await.unwrap();
        assert!(!filter.matches::<&[u8]>(&mut input, None).await);
    }
}
