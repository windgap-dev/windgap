//! Tells HTTP/2 from HTTP/1 on a connection without TLS.
//!
//! Pingora can do this by itself, but it waits for the 24 bytes of an HTTP/2
//! preface without a limit, and a shorter HTTP/1 request never ends that
//! wait. Here the wait ends with the first byte that is not a preface's.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::apps::{HttpServerApp, HttpServerOptions, ReusedHttpStream, ServerApp};
use pingora::protocols::Stream;
use pingora::protocols::http::ServerSession;
use pingora::protocols::http::v2::server::H2Options;
use pingora::protocols::l4::stream::Stream as Plain;
use pingora::server::ShutdownWatch;
use tokio::io::AsyncReadExt;

/// What a client sends first on an HTTP/2 connection.
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// How long a new connection may take to show what it speaks: as long as
/// Pingora waits for a first request header.
pub const FIRST_BYTES: Duration = Duration::from_secs(60);

/// An application as it takes HTTP/2 without TLS: the same one, with
/// Pingora's switch for that on. Pingora has the switch for a whole
/// application, and a second application would hold connectors of its own.
pub struct OverHttp2<A> {
    app: Arc<A>,
    options: HttpServerOptions,
}

#[async_trait]
impl<A: HttpServerApp + Send + Sync + 'static> HttpServerApp for OverHttp2<A> {
    async fn process_new_http(
        self: &Arc<Self>,
        session: ServerSession,
        shutdown: &ShutdownWatch,
    ) -> Option<ReusedHttpStream> {
        self.app.process_new_http(session, shutdown).await
    }

    fn h2_options(&self) -> Option<H2Options> {
        self.app.h2_options()
    }

    fn server_options(&self) -> Option<&HttpServerOptions> {
        Some(&self.options)
    }
}

/// One application for a listener, in two ways: a connection without TLS
/// that starts with an HTTP/2 preface goes to `http2`, every other one to
/// `http1`.
pub struct ByPreface<A> {
    http1: Arc<A>,
    http2: Arc<OverHttp2<A>>,
}

impl<A: HttpServerApp> ByPreface<A> {
    /// `app` itself leaves HTTP/2 without TLS off.
    pub fn new(app: A) -> Self {
        let http1 = Arc::new(app);
        let mut options = http1.server_options().cloned().unwrap_or_default();
        options.h2c = true;
        Self { http2: Arc::new(OverHttp2 { app: http1.clone(), options }), http1 }
    }
}

#[async_trait]
impl<A: HttpServerApp + Send + Sync + 'static> ServerApp for ByPreface<A> {
    async fn process_new(self: &Arc<Self>, stream: Stream, shutdown: &ShutdownWatch) -> Option<Stream> {
        // A TLS connection has agreed on its protocol in the handshake.
        if !stream.as_any().is::<Plain>() {
            return self.http1.process_new(stream, shutdown).await;
        }
        let mut stream = stream.into_any().downcast::<Plain>().ok()?;
        let mut first = [0; PREFACE.len()];
        let mut read = 0;
        let start = async {
            loop {
                match stream.read(&mut first[read..]).await {
                    // The client is gone: what it sent is for HTTP/1 to refuse.
                    Ok(0) => return Some(false),
                    Ok(bytes) => read += bytes,
                    Err(_) => return None,
                }
                if first[..read] != PREFACE[..read] {
                    return Some(false);
                }
                if read == PREFACE.len() {
                    return Some(true);
                }
            }
        };
        let http2 = tokio::time::timeout(FIRST_BYTES, start).await.ok()??;
        // The application reads the connection from its first byte.
        stream.rewind(&first[..read]);
        if http2 {
            self.http2.process_new(stream, shutdown).await
        } else {
            self.http1.process_new(stream, shutdown).await
        }
    }

    async fn cleanup(&self) {
        self.http1.cleanup().await;
    }
}
