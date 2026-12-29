use std::{ops::Not, str::FromStr, sync::LazyLock};

use mirrord_analytics::CollectAnalytics;
use mirrord_config_derive::MirrordConfig;
use mirrord_protocol::tcp::{
    Filter, HTTP_BODY_JSON_FILTER_VERSION, HTTP_COMPOSITE_FILTER_VERSION,
    HTTP_HEADER_JQ_FILTER_VERSION, HTTP_METHOD_FILTER_VERSION, HttpBodyFilter, HttpFilter,
    HttpMethodFilter, JqQuery, JsonPathQuery,
};
use schemars::JsonSchema;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    config::{ConfigContext, ConfigError, from_env::FromEnv, source::MirrordConfigSource},
    util::{MirrordToggleableConfig, VecOrSingle},
};

/// Filter configuration for the HTTP traffic stealer feature.
///
/// Allows the user to set a filter (regex) for the HTTP headers, so that the stealer traffic
/// feature only captures HTTP requests that match the specified filter, forwarding unmatched
/// requests to their original destinations.
///
/// Only does something when [`feature.network.incoming.mode`](#feature-network-incoming-mode) is
/// set as `"steal"`, ignored otherwise.
///
/// The recommended way to filter a single developer session is to propagate a W3C `baggage` or
/// `tracestate` entry such as `mirrord-session={{ key }}` from the caller, and match that value
/// here. This works well across proxies, service meshes, and tracing-aware clients.
///
/// For example, to filter on a `baggage` header:
/// ```json
/// {
///   "header_filter": "^baggage: .*mirrord-session={{ key }}.*$"
/// }
/// ```
/// Setting that filter will make mirrord only steal requests whose `baggage` header contains
/// `mirrord-session={{ key }}`.
///
/// If your traffic already propagates `tracestate`, you can filter on it the same way:
/// ```json
/// {
///   "header_filter": "^tracestate: .*mirrord-session={{ key }}.*$"
/// }
/// ```
///
/// For example, to filter based on path:
/// ```json
/// {
///   "path_filter": "^/api/"
/// }
/// ```
/// Setting this filter will make mirrord only steal requests to URIs starting with "/api/".
///
///
/// This can be useful for filtering out Kubernetes liveness, readiness and startup probes.
/// For example, for avoiding stealing any probe sent by kubernetes, you can set this filter:
/// ```json
/// {
///   "header_filter": "^User-Agent: (?!kube-probe)"
/// }
/// ```
/// Setting this filter will make mirrord only steal requests that **do** have a user agent that
/// **does not** begin with "kube-probe".
///
/// Similarly, you can exclude certain paths using a negative look-ahead:
/// ```json
/// {
///   "path_filter": "^(?!/health/)"
/// }
/// ```
/// Setting this filter will make mirrord only steal requests to URIs that do not start with
/// "/health/".
///
/// With `all_of` and `any_of`, you can use multiple HTTP filters at the same time.
///
/// If you want to steal HTTP requests that match **every** pattern specified, use `all_of`.
/// For example, this filter steals only `POST` requests to endpoint `/api/my-endpoint` whose
/// `baggage` header contains `mirrord-session={{ key }}`.
/// ```json
/// {
///   "all_of": [
///     { "header": "^baggage: .*mirrord-session={{ key }}.*$" },
///     { "path": "^/api/my-endpoint$" },
///     { "method": "POST" }
///   ]
/// }
/// ```
///
/// If you want to steal HTTP requests that match **any** of the patterns specified, use `any_of`.
/// For example, this filter steals HTTP requests to `/api/my-endpoint`, or requests whose
/// `baggage` header contains `mirrord-session={{ key }}`.
/// ```json
/// {
///  "any_of": [
///    { "header": "^baggage: .*mirrord-session={{ key }}.*$" },
///    { "path": "^/api/my-endpoint$" }
///  ]
/// }
/// ```
///
/// In mode `"steal"`, a session started with [`share`](#root-share) steals a request that matches
/// the filter above, or that carries the session key in `baggage` (see [`key`](#root-key)). The
/// examples above describe the filter on its own.
#[derive(MirrordConfig, Default, PartialEq, Eq, Clone, Debug, Serialize, Deserialize)]
#[config(map_to = "HttpFilterFileConfig", derive = "JsonSchema, Serialize")]
#[cfg_attr(test, config(derive = "PartialEq, Eq"))]
pub struct HttpFilterConfig {
    /// ##### feature.network.incoming.http_filter.header_filter {#feature-network-incoming-http-header-filter}
    ///
    ///
    /// Supports regexes validated by the
    /// [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/) crate.
    ///
    /// The HTTP traffic feature converts the HTTP headers to `HeaderKey: HeaderValue`,
    /// case-insensitive.
    ///
    /// The recommended pattern is to match a W3C `baggage` or `tracestate` entry such as
    /// `mirrord-session={{ key }}`.
    #[config(env = "MIRRORD_HTTP_HEADER_FILTER")]
    pub header_filter: Option<String>,

    /// ##### feature.network.incoming.http_filter.path_filter {#feature-network-incoming-http-path-filter}
    ///
    ///
    /// Supports regexes validated by the
    /// [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/) crate.
    ///
    /// Case-insensitive. Tries to find match in the path (without query) and path+query.
    /// If any of the two matches, the request is stolen.
    #[config(env = "MIRRORD_HTTP_PATH_FILTER")]
    pub path_filter: Option<String>,

    /// ##### feature.network.incoming.http_filter.method_filter {#feature-network-incoming-http-method-filter}
    ///
    ///
    /// Supports standard [HTTP methods](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Methods), and non-standard HTTP methods.
    ///
    /// Case-insensitive. If the request method matches the filter, the request is stolen.
    #[config(env = "MIRRORD_HTTP_METHOD_FILTER")]
    pub method_filter: Option<String>,

    /// ##### feature.network.incoming.http_filter.body_filter {#feature-network-incoming-http-body-filter}
    ///
    /// Matches the request based on the contents of its body.
    pub body_filter: Option<BodyFilter>,

    /// ##### feature.network.incoming.http_filter.header_filter_jq {#feature-network-incoming-http-header-filter-jq}
    ///
    /// Supports jq expressions, matches when the expression returns
    /// `true`. The expression is evaluated on each present header in
    /// the request, in `HeaderKey: HeaderValue` format.
    ///
    /// From mirrord 3.299.0, an expression can be at most 4 KiB. The agent refuses a longer one
    /// when the application listens on the port, and ends the session with an error.
    #[config(env = "MIRRORD_HTTP_HEADER_FILTER_JQ")]
    pub header_filter_jq: Option<String>,

    /// ##### feature.network.incoming.http_filter.all_of {#feature-network-incoming-http_filter-all_of}
    ///
    /// An array of HTTP filters.
    ///
    /// Each inner filter specifies a header, path, method, body, or jq filter.
    /// Requests must match all of the filters to be stolen.
    ///
    /// Cannot be an empty list.
    ///
    /// Example:
    /// ```json
    /// {
    ///   "all_of": [
    ///     { "header": "^baggage: .*mirrord-session={{ key }}.*$" },
    ///     { "path": "^/api/v1/my-endpoint$" },
    ///     { "method": "POST" }
    ///   ]
    /// }
    /// ```
    pub all_of: Option<Vec<InnerFilter>>,

    /// ##### feature.network.incoming.http_filter.any_of {#feature-network-incoming-http_filter-any_of}
    ///
    /// An array of HTTP filters.
    ///
    /// Each inner filter specifies a header, path, method, body, or jq filter.
    /// Requests must match at least one of the filters to be stolen.
    ///
    /// Cannot be an empty list.
    ///
    /// Example:
    /// ```json
    /// {
    ///   "any_of": [
    ///     { "header": "^baggage: .*mirrord-session={{ key }}.*$" },
    ///     { "header": "^tracestate: .*mirrord-session={{ key }}.*$" },
    ///     { "path": "^/api/v1/my-endpoint$" }
    ///   ]
    /// }
    /// ```
    pub any_of: Option<Vec<InnerFilter>>,

    /// ##### feature.network.incoming.http_filter.ports {#feature-network-incoming-http_filter-ports}
    ///
    /// Activate the HTTP traffic filter only for these ports. When
    /// absent, filtering will be done for all ports.
    #[config(env = "MIRRORD_HTTP_FILTER_PORTS")]
    pub ports: Option<VecOrSingle<u16>>,
}

/// The default `header_filter` of `mirrord up`, and with a leading `^` of `mirrord preview` when
/// the operator is new enough to pause such a preview: selects the requests whose
/// `baggage` header has the entry `mirrord-session=<key>`, among any other entries.
///
/// The entry has to match as a whole. Teams derive keys from pull request numbers and branch
/// names, so one key often starts with another (`pr-1` and `pr-12`), and a session must not take
/// the requests of the other one.
///
/// Has no `^` in front, because a `MirrordPolicy` header filter such as `^baggage: .+` is matched
/// against the text of this pattern.
pub fn session_key_header_filter(key: &str) -> String {
    let key = fancy_regex::escape(key);
    // The browser extension injects a header it generates from this pattern, taking the first
    // alternative of every group. With `$` last it would send `mirrord-session=<key>,`. It cannot
    // read `(?-i:...)`, so keys that differ only in case match each other.
    format!(r"baggage: (?:.*,)?\s*mirrord-session={key}\s*(?:$|[,;])")
}

impl HttpFilterConfig {
    pub fn is_filter_set(&self) -> bool {
        self.header_filter.is_some()
            || self.path_filter.is_some()
            || self.method_filter.is_some()
            || self.all_of.is_some()
            || self.any_of.is_some()
            || self.body_filter.is_some()
            || self.header_filter_jq.is_some()
    }

    /// Rejects configured filter values that are present but empty.
    ///
    /// Empty HTTP filters are ambiguous: they still look configured, but can end up matching
    /// everything or only failing later during parsing.
    pub fn ensure_no_empty_strings(&self) -> Result<(), HttpFilterValidationError> {
        ensure_non_empty(self.header_filter.as_deref(), "header_filter".to_owned())?;
        ensure_non_empty(self.path_filter.as_deref(), "path_filter".to_owned())?;
        ensure_non_empty(self.method_filter.as_deref(), "method_filter".to_owned())?;
        ensure_non_empty(
            self.header_filter_jq.as_deref(),
            "header_filter_jq".to_owned(),
        )?;

        if let Some(body_filter) = &self.body_filter {
            body_filter.ensure_no_empty_strings("body_filter")?;
        }

        if let Some(filters) = &self.all_of {
            for (index, filter) in filters.iter().enumerate() {
                filter.ensure_no_empty_strings(&format!("all_of[{index}]"))?;
            }
        }

        if let Some(filters) = &self.any_of {
            for (index, filter) in filters.iter().enumerate() {
                filter.ensure_no_empty_strings(&format!("any_of[{index}]"))?;
            }
        }

        Ok(())
    }

    pub fn ensure_usable_with(&self, agent_protocol_version: &Version) -> Result<(), ConfigError> {
        #![allow(clippy::type_complexity)]
        static REQUIREMENTS: [(fn(&HttpFilterConfig) -> bool, &LazyLock<VersionReq>, &str); 4] = [
            (
                HttpFilterConfig::is_composite,
                &HTTP_COMPOSITE_FILTER_VERSION,
                "'any_of' or 'all_of' HTTP filter types",
            ),
            (
                HttpFilterConfig::has_method_filter,
                &HTTP_METHOD_FILTER_VERSION,
                "'method' http filter type",
            ),
            (
                HttpFilterConfig::has_json_body_filter,
                &HTTP_BODY_JSON_FILTER_VERSION,
                "JSON body filters",
            ),
            (
                HttpFilterConfig::has_header_jq_filter,
                &HTTP_HEADER_JQ_FILTER_VERSION,
                "JQ header filters",
            ),
        ];

        for (validator, version, what) in REQUIREMENTS {
            if validator(self) && version.matches(agent_protocol_version).not() {
                Err(ConfigError::Conflict(format!(
                    "Cannot use {what}, protocol version used by mirrord-agent must match {}. \
                    Consider using a newer version of mirrord-agent",
                    **version
                )))?
            }
        }

        Ok(())
    }

    fn is_composite(&self) -> bool {
        self.all_of.is_some() || self.any_of.is_some()
    }

    fn has_method_filter(&self) -> bool {
        self.method_filter.is_some()
            || self.all_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::Method { .. }))
            })
            || self.any_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::Method { .. }))
            })
    }

    fn has_header_jq_filter(&self) -> bool {
        self.header_filter_jq.is_some()
            || self.all_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::HeaderJq { .. }))
            })
            || self.any_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::HeaderJq { .. }))
            })
    }

    fn has_json_body_filter(&self) -> bool {
        matches!(self.body_filter, Some(BodyFilter::Json { .. }))
            || self.all_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::Body(BodyFilter::Json { .. })))
            })
            || self.any_of.as_ref().is_some_and(|composite| {
                composite
                    .iter()
                    .any(|f| matches!(f, InnerFilter::Body(BodyFilter::Json { .. })))
            })
    }

    /// Returns the number of ports that get filtered.
    pub fn count_filtered_ports(&self) -> u16 {
        if self.is_filter_set().not() {
            0
        } else {
            match &self.ports {
                // "SAFETY": can't have more than u16::MAX ports
                Some(list) => list.len() as u16,
                None => u16::MAX,
            }
        }
    }

    /// The filter of a shared session: this filter, or the `baggage` header
    /// `mirrord-session=<key>`, which share-ingress puts on every request it forwards. The
    /// configured filter stays whole, so requests that match it still arrive.
    pub fn for_shared_session(&self, key: &str) -> Result<HttpFilter, HttpFilterParseError> {
        // share-ingress replaces the `baggage` header of every request it forwards with exactly
        // `baggage: mirrord-session=<key>`, so the filter matches that whole header and nothing
        // else. Services that a shared service calls in turn are reached through their own
        // sessions' filters, not this one.
        //
        // The agent matches a header as `<lower-case name>: <value>`, case-insensitively, but a
        // baggage member name and its value are case-sensitive, hence `(?-i:...)`. The pattern
        // keeps `^baggage: ` and `mirrord-session=<key>` as they are, because a `MirrordPolicy`
        // header filter is a regex matched against this pattern, and one written for the
        // documented filter, `^baggage: .*mirrord-session=<key>.*$`, must accept it.
        let value = regex::escape(key);
        let session = HttpFilter::Header(Filter::new(format!(
            r"^baggage: (?-i:mirrord-session={value})$"
        ))?);
        if self.is_filter_set() {
            Ok(HttpFilter::Composite {
                all: false,
                filters: vec![self.as_protocol_http_filter()?, session],
            })
        } else {
            Ok(session)
        }
    }

    /// Converts this config into the protocol-level [`HttpFilter`].
    ///
    /// Returns an error if a filter expression is invalid. Panics if no filter is set
    /// (call [`is_filter_set`](Self::is_filter_set) first).
    pub fn as_protocol_http_filter(&self) -> Result<HttpFilter, HttpFilterParseError> {
        match self {
            HttpFilterConfig {
                path_filter: Some(path),
                header_filter: None,
                method_filter: None,
                body_filter: None,
                header_filter_jq: None,
                all_of: None,
                any_of: None,
                ports: _,
            } => Ok(HttpFilter::Path(Filter::new(path.into())?)),

            HttpFilterConfig {
                path_filter: None,
                header_filter: Some(header),
                method_filter: None,
                body_filter: None,
                header_filter_jq: None,
                all_of: None,
                any_of: None,
                ports: _,
            } => Ok(HttpFilter::Header(Filter::new(header.into())?)),

            HttpFilterConfig {
                path_filter: None,
                header_filter: None,
                method_filter: Some(method),
                body_filter: None,
                header_filter_jq: None,
                all_of: None,
                any_of: None,
                ports: _,
            } => Ok(HttpFilter::Method(HttpMethodFilter::from_str(method)?)),

            HttpFilterConfig {
                path_filter: None,
                header_filter: None,
                method_filter: None,
                body_filter: Some(filter),
                header_filter_jq: None,
                all_of: None,
                any_of: None,
                ports: _,
            } => Ok(HttpFilter::Body(filter.as_protocol_http_body_filter()?)),

            HttpFilterConfig {
                path_filter: None,
                header_filter: None,
                method_filter: None,
                body_filter: None,
                header_filter_jq: Some(filter),
                all_of: None,
                any_of: None,
                ports: _,
            } => Ok(HttpFilter::HeaderJq(
                JqQuery::new(filter).map_err(HttpFilterParseError::Jq)?,
            )),

            HttpFilterConfig {
                path_filter: None,
                header_filter: None,
                method_filter: None,
                body_filter: None,
                header_filter_jq: None,
                all_of: Some(filters),
                any_of: None,
                ports: _,
            } => Self::make_composite_filter(true, filters),

            HttpFilterConfig {
                path_filter: None,
                header_filter: None,
                method_filter: None,
                body_filter: None,
                header_filter_jq: None,
                all_of: None,
                any_of: Some(filters),
                ports: _,
            } => Self::make_composite_filter(false, filters),

            _ => panic!("No HTTP filters specified, this should have been caught earlier"),
        }
    }

    fn make_composite_filter(
        all: bool,
        filters: &[InnerFilter],
    ) -> Result<HttpFilter, HttpFilterParseError> {
        let filters = filters
            .iter()
            .map(|filter| match filter {
                InnerFilter::Path { path } => Ok(HttpFilter::Path(Filter::new(path.clone())?)),
                InnerFilter::Header { header } => {
                    Ok(HttpFilter::Header(Filter::new(header.clone())?))
                }
                InnerFilter::Method { method } => {
                    Ok(HttpFilter::Method(HttpMethodFilter::from_str(method)?))
                }
                InnerFilter::Body(body_filter) => Ok(HttpFilter::Body(
                    body_filter.as_protocol_http_body_filter()?,
                )),
                InnerFilter::HeaderJq { query } => Ok(HttpFilter::HeaderJq(
                    JqQuery::new(query).map_err(HttpFilterParseError::Jq)?,
                )),
            })
            .collect::<Result<Vec<_>, HttpFilterParseError>>()?;

        Ok(HttpFilter::Composite { all, filters })
    }
}

#[derive(PartialEq, Eq, Clone, Debug, JsonSchema, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum InnerFilter {
    /// ##### feature.network.incoming.inner_filter.header_filter {#feature-network-incoming-inner-header-filter}
    ///
    ///
    /// Supports regexes validated by the
    /// [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/) crate.
    ///
    /// The HTTP traffic feature converts the HTTP headers to `HeaderKey: HeaderValue`,
    /// case-insensitive.
    ///
    /// Prefer matching W3C `baggage` or `tracestate` entries such as
    /// `mirrord-session={{ key }}` when you want to isolate one developer session.
    Header {
        header: String,
    },

    /// ##### feature.network.incoming.inner_filter.path_filter {#feature-network-incoming-inner-path-filter}
    ///
    ///
    /// Supports regexes validated by the
    /// [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/) crate.
    ///
    /// Case-insensitive. Tries to find match in the path (without query) and path+query.
    /// If any of the two matches, the request is stolen.
    Path {
        path: String,
    },

    Method {
        method: String,
    },

    /// ##### feature.network.incoming.inner_filter.body_filter {#feature-network-incoming-inner-body-filter}
    ///
    /// Matches the request based on the contents of its body. Currently only JSON body filtering is
    /// supported.
    Body(BodyFilter),

    /// ##### feature.network.incoming.inner_filter.header_filter_jq
    /// ##### {#feature-network-incoming-inner-header-filter-jq}
    ///
    /// Supports jq expressions, matches when the expression returns
    /// `true`. The expression is evaluated on each present header in
    /// the request, in `HeaderKey: HeaderValue` format.
    ///
    /// From mirrord 3.299.0, an expression can be at most 4 KiB. The agent refuses a longer one
    /// when the application listens on the port, and ends the session with an error.
    HeaderJq {
        query: String,
    },
}

/// Currently only JSON body filtering is supported.
#[derive(PartialEq, Eq, Clone, Debug, JsonSchema, Serialize, Deserialize)]
#[serde(tag = "body", rename_all = "lowercase", deny_unknown_fields)]
pub enum BodyFilter {
    /// ##### feature.network.incoming.inner_filter.body_filter.json {#feature-network-incoming-inner-body-filter-json}
    ///
    /// Tries to parse the body as a JSON object and find (a) matching subobjects(s).
    ///
    /// `query` should be a valid JSONPath (RFC 9535) query string.
    //
    /// `matches` should be a regex. Supports regexes validated by the
    /// [`fancy-regex`](https://docs.rs/fancy-regex/latest/fancy_regex/) crate
    ///
    /// Example:
    /// ```json
    /// "http_filter": {
    ///   "body_filter": {
    ///     "body": "json",
    ///     "query": "$.library.books[*]",
    ///     "matches": "^\\d{3,5}$"
    ///   }
    /// }
    /// ```
    /// will match
    /// ```json
    /// {
    ///   "library": {
    ///     "books": [
    ///       34555,
    ///       1233,
    ///       234
    ///       23432
    ///     ]
    ///   }
    /// }
    /// ```
    ///
    /// The filter will match if there is at least one query result.
    ///
    /// Non-string matches are stringified before being compared to
    /// the regex. To filter query results by type, the `typeof`
    /// [function extension](https://www.rfc-editor.org/rfc/rfc9535.html#name-function-extensions)
    /// is provided. It takes in a single `NodesType` parameter and
    /// returns `"null" | "bool" | "number" | "string" | "array" | "object"`,
    /// depending on the type of the argument. If not all nodes in the
    /// argument have the same type, it returns `nothing`.
    ///
    /// Example:
    ///
    /// ```json
    /// "body_filter": {
    ///   "body": "json",
    ///   "query": "$.books[?(typeof(@) == 'number')]",
    ///   "matches": "4$"
    /// }
    /// ```
    /// will match
    ///
    /// ```json
    /// {
    ///   "books": [
    ///     1111,
    ///     2222,
    ///     4444
    ///   ]
    /// }
    /// ```
    ///
    /// but not
    ///
    /// ```json
    /// {
    ///   "books": [
    ///     "1111",
    ///     "2222",
    ///     "4444"
    ///   ]
    /// }
    /// ```
    ///
    ///
    ///
    /// To use with `all_of` or `any_of`, use the following syntax:
    /// ```json
    /// "http_filter": {
    ///   "all_of": [
    ///     {
    ///       "path": "/buildings"
    ///     },
    ///     {
    ///       "body": "json",
    ///       "query": "$.library.books[*]",
    ///       "matches": "^\\d{3,5}$"
    ///     }
    ///   ]
    /// }
    /// ```
    Json { query: String, matches: String },
}

impl BodyFilter {
    /// Checks body-filter strings for empty values.
    ///
    /// The prefix keeps errors pointing at the right nested config field.
    fn ensure_no_empty_strings(&self, prefix: &str) -> Result<(), HttpFilterValidationError> {
        match self {
            BodyFilter::Json { query, matches } => {
                ensure_non_empty(Some(query.as_str()), format!("{prefix}.query"))?;
                ensure_non_empty(Some(matches.as_str()), format!("{prefix}.matches"))?;
            }
        }

        Ok(())
    }

    /// Converts this config into the protocol-level [`HttpBodyFilter`].
    pub fn as_protocol_http_body_filter(&self) -> Result<HttpBodyFilter, Box<fancy_regex::Error>> {
        match self {
            BodyFilter::Json { query, matches } => Ok(HttpBodyFilter::Json {
                query: JsonPathQuery::new_unchecked(query.clone()),
                matches: Filter::new(matches.clone())?,
            }),
        }
    }
}

impl InnerFilter {
    /// Checks composite filter entries for empty values.
    ///
    /// The prefix lets nested errors report the exact entry that failed.
    fn ensure_no_empty_strings(&self, prefix: &str) -> Result<(), HttpFilterValidationError> {
        match self {
            InnerFilter::Header { header } => {
                ensure_non_empty(Some(header.as_str()), format!("{prefix}.header"))
            }
            InnerFilter::Path { path } => {
                ensure_non_empty(Some(path.as_str()), format!("{prefix}.path"))
            }
            InnerFilter::Method { method } => {
                ensure_non_empty(Some(method.as_str()), format!("{prefix}.method"))
            }
            InnerFilter::Body(body_filter) => body_filter.ensure_no_empty_strings(prefix),
            InnerFilter::HeaderJq { query } => {
                ensure_non_empty(Some(query.as_str()), format!("{prefix}.query"))
            }
        }
    }
}

/// Returns the shared validation error for a present-but-empty string value.
///
/// Empty strings are rejected so HTTP filters do not silently behave like broad catch-all filters
/// or make validation fail later in a less obvious place.
fn ensure_non_empty(value: Option<&str>, field: String) -> Result<(), HttpFilterValidationError> {
    match value {
        Some("") => Err(HttpFilterValidationError::EmptyString { field })?,
        _ => Ok(()),
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HttpFilterValidationError {
    #[error("HTTP filter `{field}` cannot be an empty string")]
    EmptyString { field: String },
}

impl MirrordToggleableConfig for HttpFilterFileConfig {
    fn disabled_config(context: &mut ConfigContext) -> Result<Self::Generated, ConfigError> {
        let header_filter = FromEnv::new("MIRRORD_HTTP_HEADER_FILTER")
            .source_value(context)
            .transpose()?;

        let path_filter = FromEnv::new("MIRRORD_HTTP_PATH_FILTER")
            .source_value(context)
            .transpose()?;

        let method_filter = FromEnv::new("MIRRORD_HTTP_METHOD_FILTER")
            .source_value(context)
            .transpose()?;

        let header_filter_jq = FromEnv::new("MIRRORD_HTTP_HEADER_FILTER_JQ")
            .source_value(context)
            .transpose()?;

        let all_of = None;
        let any_of = None;

        let body_filter = None;

        let ports = FromEnv::new("MIRRORD_HTTP_FILTER_PORTS")
            .source_value(context)
            .transpose()?;

        Ok(Self::Generated {
            header_filter,
            path_filter,
            method_filter,
            body_filter,
            header_filter_jq,
            all_of,
            any_of,
            ports,
        })
    }
}

impl CollectAnalytics for &HttpFilterConfig {
    fn collect_analytics(&self, analytics: &mut mirrord_analytics::Analytics) {
        analytics.add("header_filter", self.header_filter.is_some());
        analytics.add("path_filter", self.path_filter.is_some());
        analytics.add("ports", self.count_filtered_ports());
    }
}

/// Error returned when converting an [`HttpFilterConfig`] into an [`HttpFilter`].
#[derive(Error, Debug)]
pub enum HttpFilterParseError {
    #[error(transparent)]
    Regex(#[from] Box<fancy_regex::Error>),

    #[error(transparent)]
    Method(#[from] strum::ParseError),

    #[error("error while compiling jq expression: {0}")]
    Jq(String),
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// The filter must keep sessions apart whose keys contain each other, wherever the entry
    /// stands in the `baggage` list. The agent matches a header as `<name>: <value>`, ignoring
    /// case.
    #[rstest]
    #[case::only_entry("mirrord-session=v1.2", true)]
    #[case::between_entries("team=a, mirrord-session=v1.2 , region=eu", true)]
    #[case::with_a_property("team=a,mirrord-session=v1.2;hop=1", true)]
    #[case::longer_key("mirrord-session=v1.2-x", false)]
    #[case::longer_number("mirrord-session=v1.23", false)]
    #[case::shorter_key("mirrord-session=v1", false)]
    #[case::prefixed_key("mirrord-session=xv1.2", false)]
    #[case::unescaped_dot("mirrord-session=v1x2", false)]
    #[case::other_entry_name("x-mirrord-session=v1.2", false)]
    #[case::inside_a_value("other=mirrord-session=v1.2", false)]
    fn session_key_filter_matches_the_whole_entry(#[case] baggage: &str, #[case] matches: bool) {
        let filter = session_key_header_filter("v1.2");
        let regex = fancy_regex::Regex::new(&format!("(?i){filter}")).unwrap();

        assert_eq!(
            regex.is_match(&format!("baggage: {baggage}")).unwrap(),
            matches
        );
    }
}
