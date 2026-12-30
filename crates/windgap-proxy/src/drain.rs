//! Shutdown that drops no request.
//!
//! On SIGTERM the proxy first fails its readiness probe and keeps serving, so
//! load balancers and kube-proxy have time to stop sending it connections.
//! Then it closes its listeners and exits when no request is in flight, or
//! when the drain timeout is over.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use pingora::server::{ShutdownSignal, ShutdownSignalWatch};
use tokio::signal::unix::{SignalKind, signal};

use crate::access::AccessLog;

const IDLE_POLL: Duration = Duration::from_millis(100);
/// The longest wait for the access log to write its last lines.
pub const LOG_FLUSH: Duration = Duration::from_secs(2);
/// Polls in a row without a request before the proxy counts as idle.
const IDLE_POLLS: u32 = 3;

/// What the probes, the request path and the shutdown share.
#[derive(Default)]
pub struct Lifecycle {
    configured: AtomicBool,
    draining: AtomicBool,
    in_flight: AtomicUsize,
}

impl Lifecycle {
    /// The first snapshot is applied.
    pub fn set_configured(&self) {
        self.configured.store(true, Ordering::Relaxed);
    }

    pub fn is_configured(&self) -> bool {
        self.configured.load(Ordering::Relaxed)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Relaxed)
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn start_draining(&self) {
        self.draining.store(true, Ordering::Relaxed);
    }

    /// Counts a request as in flight until the guard is dropped.
    pub fn track(self: &Arc<Self>) -> InFlight {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        InFlight(self.clone())
    }
}

pub struct InFlight(Arc<Lifecycle>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Turns SIGTERM into the two-step shutdown. SIGINT stops at once.
pub struct Shutdown {
    pub lifecycle: Arc<Lifecycle>,
    pub delay: Duration,
    pub drain_timeout: Duration,
    pub access: Arc<AccessLog>,
}

#[async_trait]
impl ShutdownSignalWatch for Shutdown {
    async fn recv(&self) -> ShutdownSignal {
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = interrupt.recv() => return ShutdownSignal::FastShutdown,
            _ = terminate.recv() => {}
        }

        self.lifecycle.draining.store(true, Ordering::Relaxed);
        tracing::info!(delay = ?self.delay, "SIGTERM: reporting not ready, still serving");
        tokio::time::sleep(self.delay).await;

        tracing::info!(
            in_flight = self.lifecycle.in_flight(),
            timeout = ?self.drain_timeout,
            "closing listeners, waiting for requests in flight"
        );
        // Pingora waits the whole timeout. This thread ends the wait early.
        let (lifecycle, timeout, access) = (self.lifecycle.clone(), self.drain_timeout, self.access.clone());
        std::thread::spawn(move || exit_when_idle(&lifecycle, timeout, &access));
        ShutdownSignal::GracefulTerminate
    }
}

fn exit_when_idle(lifecycle: &Lifecycle, timeout: Duration, access: &AccessLog) {
    if wait_for_idle(lifecycle, timeout) {
        tracing::info!("no request in flight, exiting");
        access.flush(LOG_FLUSH);
        std::process::exit(0);
    }
    // Pingora stops the process when its wait ends.
    tracing::warn!(in_flight = lifecycle.in_flight(), "drain timeout reached, dropping requests in flight");
}

/// Waits until no request is in flight. False when `timeout` ends first.
fn wait_for_idle(lifecycle: &Lifecycle, timeout: Duration) -> bool {
    let started = Instant::now();
    let mut idle = 0;
    while idle < IDLE_POLLS {
        std::thread::sleep(IDLE_POLL);
        let in_flight = lifecycle.in_flight();
        idle = if in_flight == 0 { idle + 1 } else { 0 };
        if in_flight > 0 && started.elapsed() + IDLE_POLL >= timeout {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_in_flight_until_its_guard_is_dropped() {
        let lifecycle = Arc::new(Lifecycle::default());
        let first = lifecycle.track();
        let second = lifecycle.track();
        assert_eq!(lifecycle.in_flight(), 2);
        drop(first);
        assert_eq!(lifecycle.in_flight(), 1);
        drop(second);
        assert_eq!(lifecycle.in_flight(), 0);
    }

    #[test]
    fn the_drain_ends_when_the_last_request_does_or_at_the_timeout() {
        let lifecycle = Arc::new(Lifecycle::default());
        let started = Instant::now();
        assert!(wait_for_idle(&lifecycle, Duration::from_secs(30)));
        assert!(started.elapsed() < Duration::from_secs(5));

        // A request that ends during the drain.
        let request = lifecycle.track();
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(request);
        });
        let started = Instant::now();
        assert!(wait_for_idle(&lifecycle, Duration::from_secs(30)));
        assert!(started.elapsed() >= Duration::from_millis(400));
        ends.join().unwrap();

        // One that does not.
        let _request = lifecycle.track();
        let started = Instant::now();
        assert!(!wait_for_idle(&lifecycle, Duration::from_millis(500)));
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
