//! Limits the client connections a proxy holds at a time.
//!
//! One count for the whole process: every runtime's service shares it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use async_trait::async_trait;
use pingora::apps::ServerApp;
use pingora::listeners::ConnectionFilter;
use pingora::protocols::Stream;
use pingora::server::ShutdownWatch;

/// Seconds between two warnings about refused connections.
const WARN_EVERY: u64 = 10;

/// The open client connections of a proxy.
#[derive(Debug)]
pub struct Connections {
    open: AtomicUsize,
    /// `None` is no limit.
    most: Option<usize>,
    refused: AtomicU64,
    started: Instant,
    /// When the next warning may be written, in seconds after `started`.
    warn_from: AtomicU64,
}

/// A place among the open connections, given back when it is dropped.
#[derive(Debug)]
struct Place(Arc<Connections>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Connections {
    pub fn new(most: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            open: AtomicUsize::new(0),
            most,
            refused: AtomicU64::new(0),
            started: Instant::now(),
            warn_from: AtomicU64::new(0),
        })
    }

    /// A place for one more connection, or `None` when the proxy is full.
    fn admit(self: &Arc<Self>) -> Option<Place> {
        let most = self.most.unwrap_or(usize::MAX);
        let mut open = self.open.load(Ordering::Relaxed);
        while open < most {
            match self.open.compare_exchange_weak(open, open + 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return Some(Place(self.clone())),
                Err(now) => open = now,
            }
        }
        None
    }

    fn is_full(&self) -> bool {
        self.most.is_some_and(|most| self.open.load(Ordering::Relaxed) >= most)
    }

    /// Counts a refused connection and says so in the log, now and then.
    fn refuse(&self) {
        let refused = self.refused.fetch_add(1, Ordering::Relaxed) + 1;
        let now = self.started.elapsed().as_secs();
        let from = self.warn_from.load(Ordering::Relaxed);
        let first = now >= from
            && self.warn_from.compare_exchange(from, now + WARN_EVERY, Ordering::Relaxed, Ordering::Relaxed).is_ok();
        if first {
            let limit = self.most.unwrap_or(usize::MAX);
            tracing::warn!(refused, limit, "the proxy is at its connection limit and closes new connections");
        }
    }

    #[cfg(test)]
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

/// Refuses a connection before its TLS handshake when the proxy is full.
/// [`Capped`] does the counting: a connection has a place only after its
/// handshake.
#[async_trait]
impl ConnectionFilter for Connections {
    async fn should_accept(&self, _addr: Option<&SocketAddr>) -> bool {
        let full = self.is_full();
        if full {
            self.refuse();
        }
        !full
    }
}

/// An application that takes a connection only while the proxy has a place
/// for it, and closes it otherwise.
pub struct Capped<A> {
    app: Arc<A>,
    connections: Arc<Connections>,
}

impl<A> Capped<A> {
    pub fn new(app: A, connections: Arc<Connections>) -> Self {
        Self { app: Arc::new(app), connections }
    }
}

#[async_trait]
impl<A: ServerApp + Send + Sync + 'static> ServerApp for Capped<A> {
    async fn process_new(self: &Arc<Self>, stream: Stream, shutdown: &ShutdownWatch) -> Option<Stream> {
        let Some(_place) = self.connections.admit() else {
            self.connections.refuse();
            return None;
        };
        // The application keeps the connection until it closes: the place
        // is held for all its requests.
        self.app.process_new(stream, shutdown).await
    }

    async fn cleanup(&self) {
        self.app.cleanup().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_proxy_admits_again_when_a_connection_ends() {
        let connections = Connections::new(Some(2));
        let (first, second) = (connections.admit(), connections.admit());
        assert!(first.is_some() && second.is_some());
        assert!(connections.is_full());
        assert!(connections.admit().is_none());
        drop(first);
        assert!(!connections.is_full());
        assert!(connections.admit().is_some());
    }

    #[test]
    fn without_a_limit_every_connection_is_admitted() {
        let connections = Connections::new(None);
        let places: Vec<_> = (0..1000).map(|_| connections.admit()).collect();
        assert!(places.iter().all(Option::is_some));
        assert!(!connections.is_full());
    }

    #[tokio::test]
    async fn the_filter_refuses_while_the_proxy_is_full() {
        let connections = Connections::new(Some(1));
        assert!(connections.should_accept(None).await);
        let place = connections.admit();
        assert!(!connections.should_accept(None).await);
        assert_eq!(connections.refused(), 1);
        drop(place);
        assert!(connections.should_accept(None).await);
    }
}
