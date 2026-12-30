use std::sync::Arc;

use async_trait::async_trait;
use http::{Response, StatusCode};
use pingora::apps::http_app::ServeHttp;
use pingora::protocols::http::ServerSession;

use crate::drain::Lifecycle;

/// Health endpoints for the kubelet.
pub struct Admin {
    lifecycle: Arc<Lifecycle>,
}

impl Admin {
    pub fn new(lifecycle: Arc<Lifecycle>) -> Self {
        Self { lifecycle }
    }
}

#[async_trait]
impl ServeHttp for Admin {
    async fn response(&self, session: &mut ServerSession) -> Response<Vec<u8>> {
        let (status, body) = match session.req_header().uri.path() {
            "/healthz" => (StatusCode::OK, "ok\n"),
            "/readyz" if self.lifecycle.is_draining() => (StatusCode::SERVICE_UNAVAILABLE, "shutting down\n"),
            "/readyz" if self.lifecycle.is_configured() => (StatusCode::OK, "ready\n"),
            "/readyz" => (StatusCode::SERVICE_UNAVAILABLE, "waiting for the first snapshot\n"),
            _ => (StatusCode::NOT_FOUND, "not found\n"),
        };
        Response::builder()
            .status(status)
            .header(http::header::CONTENT_LENGTH, body.len())
            .body(body.as_bytes().to_vec())
            .expect("static response")
    }
}
