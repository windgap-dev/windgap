//! Splits the worker threads over runtimes.
//!
//! The threads of one runtime share a single event loop, and with few
//! connections most of them wait for it. With a runtime for each thread a
//! connection stays on the thread that took it, as in Envoy and NGINX.

use async_trait::async_trait;
#[cfg(unix)]
use pingora::server::ListenFds;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

/// The threads of each runtime: `threads` split as evenly as it goes, with
/// one at least in each.
pub fn split(threads: usize, runtimes: usize) -> Vec<usize> {
    let threads = threads.max(1);
    let runtimes = runtimes.clamp(1, threads);
    (0..runtimes).map(|i| threads / runtimes + usize::from(i < threads % runtimes)).collect()
}

/// A service that binds listening sockets of its own.
///
/// Pingora hands the services of one address the same socket, and each of
/// them closes it when it stops.
pub struct OwnSockets<S>(pub S);

#[async_trait]
impl<S: Service> Service for OwnSockets<S> {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _shared: Option<ListenFds>,
        shutdown: ShutdownWatch,
        listeners_per_fd: usize,
    ) {
        self.0
            .start_service(
                #[cfg(unix)]
                None,
                shutdown,
                listeners_per_fd,
            )
            .await;
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn threads(&self) -> Option<usize> {
        self.0.threads()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_thread_is_in_one_runtime() {
        assert_eq!(split(8, 8), [1; 8]);
        assert_eq!(split(8, 1), [8]);
        assert_eq!(split(8, 4), [2; 4]);
        assert_eq!(split(8, 3), [3, 3, 2]);
        assert_eq!(split(1, 1), [1]);
    }

    #[test]
    fn a_runtime_has_a_thread_at_least() {
        assert_eq!(split(2, 8), [1, 1]);
        assert_eq!(split(4, 0), [4]);
        assert_eq!(split(0, 0), [1]);
    }
}
