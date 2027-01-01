//! The backend of every test: answers 200 on each of its ports, after the
//! time a `delay` query parameter asks for, such as `?delay=30s`. It reads a
//! request's body to its end and drops it. A request with the `x-bench-describe`
//! header is answered with what the backend saw of it.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::{http1, http2};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::http::PORT_HEADER;

/// Header in which the backend repeats the request's `x-bench` header.
pub const ECHO_HEADER: &str = "x-bench-echo";
/// Request header that asks the backend what it saw. Such a request is not counted.
pub const DESCRIBE_HEADER: &str = "x-bench-describe";
/// Headers of the description: the request's path and query, host and HTTP
/// version, and the requests the port has answered.
pub const PATH_HEADER: &str = "x-bench-path";
pub const HOST_HEADER: &str = "x-bench-host";
pub const VERSION_HEADER: &str = "x-bench-version";
pub const COUNT_HEADER: &str = "x-bench-count";

#[derive(clap::Args)]
pub struct Args {
    /// Port to serve on. Can be given more than once.
    #[arg(long, default_value = "8080")]
    port: Vec<u16>,
    /// Port to serve HTTP/2 without TLS on. Can be given more than once.
    #[arg(long)]
    h2c_port: Vec<u16>,
}

/// A port and what is served on it.
#[derive(Clone)]
struct Served {
    port: u16,
    http2: bool,
    /// Requests answered on the port.
    count: Arc<AtomicU64>,
}

pub async fn run(args: Args) -> Result<()> {
    let (accepted, mut connections) = tokio::sync::mpsc::channel(1024);
    let plain = args.port.into_iter().map(|port| (port, false));
    for (port, http2) in plain.chain(args.h2c_port.into_iter().map(|port| (port, true))) {
        let listener =
            TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await.with_context(|| format!("port {port}"))?;
        let accepted = accepted.clone();
        let served = Served { port, http2, count: Arc::default() };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if accepted.send((stream, served.clone())).await.is_err() {
                    return;
                }
            }
        });
    }

    let open = GracefulShutdown::new();
    let mut stop = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            Some((stream, served)) = connections.recv() => {
                let _ = stream.set_nodelay(true);
                let http2 = served.http2;
                let service = service_fn(move |request| answer(request, served.clone()));
                let stream = TokioIo::new(stream);
                if http2 {
                    let connection = http2::Builder::new(TokioExecutor::new()).serve_connection(stream, service);
                    tokio::spawn(open.watch(connection));
                } else {
                    tokio::spawn(open.watch(http1::Builder::new().serve_connection(stream, service)));
                }
            }
            _ = stop.recv() => break,
        }
    }
    // Requests in flight finish, connections that wait for one are closed.
    let _ = tokio::time::timeout(Duration::from_secs(25), open.shutdown()).await;
    Ok(())
}

async fn answer(request: http::Request<Incoming>, served: Served) -> Result<http::Response<Full<Bytes>>, Infallible> {
    let (head, mut body) = request.into_parts();
    // A body left unread would close the connection after the answer.
    while let Some(Ok(_)) = body.frame().await {}
    if let Some(delay) = head.uri.query().and_then(delay) {
        tokio::time::sleep(delay).await;
    }
    let mut response = http::Response::builder().header(PORT_HEADER, served.port);
    if head.headers.contains_key(DESCRIBE_HEADER) {
        let path = head.uri.path_and_query().map_or("/", |path| path.as_str());
        let host = head.uri.host().or_else(|| head.headers.get(http::header::HOST)?.to_str().ok());
        response = response
            .header(PATH_HEADER, path)
            .header(HOST_HEADER, host.unwrap_or_default())
            .header(VERSION_HEADER, format!("{:?}", head.version))
            .header(COUNT_HEADER, served.count.load(Ordering::Relaxed));
    } else {
        served.count.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(value) = head.headers.get("x-bench") {
        response = response.header(ECHO_HEADER, value);
    }
    Ok(response.body(Full::new(Bytes::from_static(b"ok\n"))).expect("a static response"))
}

/// The `delay` of a query string: `30s` or `250ms`.
fn delay(query: &str) -> Option<Duration> {
    let value = query.split('&').find_map(|pair| pair.strip_prefix("delay="))?;
    if let Some(millis) = value.strip_suffix("ms") {
        return millis.parse().ok().map(Duration::from_millis);
    }
    value.strip_suffix('s')?.parse().ok().map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delay_is_read_from_the_query() {
        assert_eq!(delay("delay=30s"), Some(Duration::from_secs(30)));
        assert_eq!(delay("a=b&delay=250ms"), Some(Duration::from_millis(250)));
        assert_eq!(delay("delay=soon"), None);
        assert_eq!(delay("other=1s"), None);
    }
}
