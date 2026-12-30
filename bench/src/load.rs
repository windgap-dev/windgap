//! Steady requests to one route while something changes, and what failed.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::http::Prober;

/// Failures closer together than this are one outage.
const OUTAGE_GAP: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Tally {
    requests: u64,
    failures: BTreeMap<String, u64>,
    failed_at: Vec<Instant>,
}

#[derive(Serialize)]
pub struct Summary {
    pub requests: u64,
    pub failed: u64,
    /// Failed requests by status, or by the reason there was no reply.
    pub failures: BTreeMap<String, u64>,
    pub outages: usize,
    pub downtime_ms: f64,
    pub longest_outage_ms: f64,
}

impl Summary {
    pub fn failures_text(&self) -> String {
        if self.failures.is_empty() {
            return "-".to_string();
        }
        self.failures.iter().map(|(kind, count)| format!("{count}x {kind}")).collect::<Vec<_>>().join(", ")
    }
}

pub struct Load {
    stop: Arc<AtomicBool>,
    tally: Arc<Mutex<Tally>>,
    workers: Vec<tokio::task::JoinHandle<()>>,
}

impl Load {
    /// Starts `workers` clients that each send one request after the other.
    pub fn start(prober: &Prober, address: &str, host: &str, workers: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let tally = Arc::new(Mutex::new(Tally::default()));
        let worker = |_| {
            let (prober, address, host) = (prober.clone(), address.to_string(), host.to_string());
            let (stop, tally) = (stop.clone(), tally.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let outcome = prober.get(&address, &host, "/", Duration::from_secs(2)).await;
                    let failure = match outcome {
                        Ok(reply) if reply.status == 200 => None,
                        Ok(reply) => Some(reply.status.to_string()),
                        Err(reason) => Some(reason.to_string()),
                    };
                    {
                        let mut tally = tally.lock().expect("tally");
                        tally.requests += 1;
                        if let Some(failure) = failure {
                            *tally.failures.entry(failure).or_default() += 1;
                            tally.failed_at.push(Instant::now());
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        Self { workers: (0..workers).map(worker).collect(), stop, tally }
    }

    pub async fn stop(self) -> Summary {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers {
            let _ = worker.await;
        }
        let mut tally = std::mem::take(&mut *self.tally.lock().expect("tally"));
        tally.failed_at.sort();
        let outages = outages(&tally.failed_at);
        Summary {
            requests: tally.requests,
            failed: tally.failed_at.len() as u64,
            failures: tally.failures,
            outages: outages.len(),
            downtime_ms: outages
                .iter()
                .map(|outage| outage.as_secs_f64() * 1000.0)
                .fold(0.0, |total, outage| total + outage)
                .round(),
            longest_outage_ms: outages.iter().map(|outage| outage.as_secs_f64() * 1000.0).fold(0.0, f64::max).round(),
        }
    }
}

/// Lengths of the stretches of time in which requests failed.
fn outages(failed_at: &[Instant]) -> Vec<Duration> {
    let mut outages = Vec::new();
    let mut current: Option<(Instant, Instant)> = None;
    for &at in failed_at {
        current = match current {
            Some((first, last)) if at.duration_since(last) < OUTAGE_GAP => Some((first, at)),
            Some((first, last)) => {
                outages.push(last.duration_since(first));
                Some((at, at))
            }
            None => Some((at, at)),
        };
    }
    outages.extend(current.map(|(first, last)| last.duration_since(first)));
    outages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_close_together_are_one_outage() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let found = outages(&[at(0), at(100), at(300), at(2000), at(5000), at(5200)]);
        assert_eq!(found, [Duration::from_millis(300), Duration::ZERO, Duration::from_millis(200)]);
        assert!(outages(&[]).is_empty());
    }
}
