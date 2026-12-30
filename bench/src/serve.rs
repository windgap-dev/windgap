//! The backend of every test: answers 200 on each of its ports, after the
//! time a `delay` query parameter asks for, such as `?delay=30s`. It reads a
//! request's body to its end and drops it.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use hyper_util::server::graceful::GracefulShutdown;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::http::PORT_HEADER;

/// Header in which the backend repeats the request's `x-bench` header.
pub const ECHO_HEADER: &str = "x-bench-echo";

#[derive(clap::Args)]
pub struct Args {
    /// Port to serve on. Can be given more than once.
    #[arg(long, default_value = "8080")]
    port: Vec<u16>,
}

pub async fn run(args: Args) -> Result<()> {
    let (accepted, mut connections) = tokio::sync::mpsc::channel(1024);
    for port in args.port {
        let listener =
            TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await.with_context(|| format!("port {port}"))?;
        let accepted = accepted.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if accepted.send((stream, port)).await.is_err() {
                    return;
                }
            }
        });
    }

    let open = GracefulShutdown::new();
    let mut stop = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            Some((stream, port)) = connections.recv() => {
                let _ = stream.set_nodelay(true);
                let service = service_fn(move |request| answer(request, port));
                let connection = open.watch(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
                tokio::spawn(connection);
            }
            _ = stop.recv() => break,
        }
    }
    // Requests in flight finish, connections that wait for one are closed.
    let _ = tokio::time::timeout(Duration::from_secs(25), open.shutdown()).await;
    Ok(())
}

async fn answer(request: http::Request<Incoming>, port: u16) -> Result<http::Response<Full<Bytes>>, Infallible> {
    let (head, mut body) = request.into_parts();
    // A body left unread would close the connection after the answer.
    while let Some(Ok(_)) = body.frame().await {}
    if let Some(delay) = head.uri.query().and_then(delay) {
        tokio::time::sleep(delay).await;
    }
    let mut response = http::Response::builder().header(PORT_HEADER, port);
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
