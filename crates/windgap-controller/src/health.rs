//! Health endpoints on a port of their own, so the kubelet can tell a
//! controller that waits, for its certificate or its caches, from one that
//! hangs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use tokio::net::TcpListener;

/// The port the chart's probes go to.
pub const PORT: u16 = 8081;
const LIVE: &str = "/healthz";
const READY: &str = "/readyz";

/// Whether the config server takes proxies yet.
#[derive(Default)]
pub struct Health {
    ready: AtomicBool,
}

impl Health {
    pub fn set_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    fn ready(&self) -> (StatusCode, &'static str) {
        if self.ready.load(Ordering::Relaxed) {
            (StatusCode::OK, "ready\n")
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "not serving config yet\n")
        }
    }
}

/// Answers `/healthz` while the process runs and `/readyz` once it serves config.
pub fn serve(listener: TcpListener, health: Arc<Health>) {
    let app =
        Router::new().route(LIVE, get(|| async { "ok\n" })).route(READY, get(move || async move { health.ready() }));
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app).await {
            tracing::error!(%error, "the health server stopped");
        }
    });
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    async fn status(addr: std::net::SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: controller\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer.lines().next().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn alive_from_the_start_and_ready_once_it_serves() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let health = Arc::new(Health::default());
        serve(listener, health.clone());

        assert_eq!(status(addr, "/healthz").await, "HTTP/1.1 200 OK");
        assert_eq!(status(addr, "/readyz").await, "HTTP/1.1 503 Service Unavailable");
        health.set_ready();
        assert_eq!(status(addr, "/readyz").await, "HTTP/1.1 200 OK");
        assert_eq!(status(addr, "/other").await, "HTTP/1.1 404 Not Found");
    }

    #[test]
    fn the_chart_probes_what_the_controller_serves() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/helm/windgap/templates/controller.yaml");
        let chart = std::fs::read_to_string(path).unwrap();
        let after = |start: &str| chart.split_once(start).map(|(_, rest)| rest).unwrap_or_default();
        let port = format!("- name: health\n              containerPort: {PORT}\n");
        assert!(chart.contains(&port), "the health port in {path}");
        for (probe, served) in [("readinessProbe:", READY), ("livenessProbe:", LIVE)] {
            let wanted = format!("\n            httpGet:\n              path: {served}\n              port: health\n");
            assert!(after(probe).starts_with(&wanted), "{probe} in {path}");
        }
    }
}
