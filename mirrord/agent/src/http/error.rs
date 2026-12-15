use std::fmt;

use axum::response::Response;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::http::{StatusCode, Version};

use super::BoxResponse;

/// HTTP response produced by the agent when it fails to serve a redirected request.
///
/// 1. Always uses [`StatusCode::BAD_GATEWAY`].
/// 2. Body always starts with `mirrord-agent: `.
pub struct MirrordErrorResponse {
    version: Version,
    body: Bytes,
}

impl MirrordErrorResponse {
    pub fn new<M: fmt::Display>(version: Version, message: M) -> Self {
        let body = format!("mirrord-agent v{}: {message}\n", env!("CARGO_PKG_VERSION")).into();

        Self { version, body }
    }
}

impl From<MirrordErrorResponse> for BoxResponse {
    fn from(value: MirrordErrorResponse) -> Self {
        let mut response = Response::new(Full::new(value.body).map_err(|_| unreachable!()).boxed());
        *response.status_mut() = StatusCode::BAD_GATEWAY;
        *response.version_mut() = value.version;
        response
    }
}
