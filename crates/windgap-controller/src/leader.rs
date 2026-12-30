//! Leader election on a Lease, so several controller replicas can run.
//!
//! Every replica translates and serves config to the proxies. Only the leader
//! writes to the cluster: status, and the proxy Deployments and Services.

use std::time::{Duration, Instant};

use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::Timestamp;
use kube::Client;
use kube::api::{Api, ObjectMeta, PostParams};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// How long a lease is valid without a renewal.
const LEASE_DURATION: Duration = Duration::from_secs(15);
/// A leader that could not renew for this long steps down. Shorter than the
/// lease, so it stops writing before another replica can take over.
const RENEW_DEADLINE: Duration = Duration::from_secs(10);
const RETRY_PERIOD: Duration = Duration::from_secs(2);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Election {
    api: Api<Lease>,
    name: String,
    identity: String,
}

/// What a replica does with the lease it just read.
#[derive(Debug, PartialEq)]
enum Step {
    Create,
    Renew,
    Take,
    Wait,
}

/// A lease held by another replica, as this replica saw it change last. Expiry
/// is measured on the local clock, so clock differences between nodes do not matter.
#[derive(Default)]
struct Observed {
    version: String,
    since: Option<Instant>,
}

impl Observed {
    fn step(&mut self, identity: &str, lease: Option<&Lease>, now: Instant) -> Step {
        let Some(lease) = lease else { return Step::Create };
        let spec = lease.spec.as_ref();
        let holder = spec.and_then(|s| s.holder_identity.as_deref()).unwrap_or_default();
        if holder == identity {
            return Step::Renew;
        }
        if holder.is_empty() {
            return Step::Take;
        }
        let version = lease.metadata.resource_version.clone().unwrap_or_default();
        match self.since {
            Some(since) if self.version == version => {
                let seconds = spec.and_then(|s| s.lease_duration_seconds).and_then(|s| u64::try_from(s).ok());
                let duration = seconds.map_or(LEASE_DURATION, Duration::from_secs);
                if now.duration_since(since) > duration { Step::Take } else { Step::Wait }
            }
            _ => {
                self.version = version;
                self.since = Some(now);
                Step::Wait
            }
        }
    }
}

impl Election {
    pub fn new(client: Client, namespace: &str, name: String, identity: String) -> Self {
        Self { api: Api::namespaced(client, namespace), name, identity }
    }

    /// Starts the election. The receiver says whether this replica leads.
    pub fn start(&self) -> (watch::Receiver<bool>, JoinHandle<()>) {
        let (sender, receiver) = watch::channel(false);
        let election = self.clone();
        (receiver, tokio::spawn(async move { election.run(sender).await }))
    }

    async fn run(&self, leader: watch::Sender<bool>) {
        let mut observed = Observed::default();
        let mut renewed = Instant::now();
        loop {
            let was_leader = *leader.borrow();
            let still_trusted = was_leader && renewed.elapsed() < RENEW_DEADLINE;
            let is_leader = match tokio::time::timeout(CALL_TIMEOUT, self.attempt(&mut observed)).await {
                Ok(Ok(holds)) => {
                    if holds {
                        renewed = Instant::now();
                    }
                    holds
                }
                // Another replica wrote the lease first. The next read shows who holds it.
                Ok(Err(kube::Error::Api(status))) if status.code == 409 => still_trusted,
                failure => {
                    let error = failure.map_or_else(|_| "timed out".to_string(), |r| format!("{:?}", r.err()));
                    tracing::warn!(error, "reading or writing the leader lease failed");
                    still_trusted
                }
            };
            if is_leader != was_leader {
                tracing::info!(identity = self.identity, leader = is_leader, "leadership changed");
                leader.send_replace(is_leader);
            }
            tokio::time::sleep(RETRY_PERIOD).await;
        }
    }

    /// One round. Returns whether this replica holds the lease after it.
    async fn attempt(&self, observed: &mut Observed) -> kube::Result<bool> {
        let lease = self.api.get_opt(&self.name).await?;
        let params = PostParams::default();
        match observed.step(&self.identity, lease.as_ref(), Instant::now()) {
            Step::Wait => return Ok(false),
            Step::Create => self.api.create(&params, &self.claim(None)).await?,
            Step::Renew | Step::Take => self.api.replace(&self.name, &params, &self.claim(lease.as_ref())).await?,
        };
        Ok(true)
    }

    /// The lease with this replica as holder. Keeps `previous`'s version, so
    /// the write fails if another replica changed the lease in between.
    fn claim(&self, previous: Option<&Lease>) -> Lease {
        let now = MicroTime(Timestamp::now());
        let old = previous.and_then(|l| l.spec.as_ref());
        let renewal = old.is_some_and(|s| s.holder_identity.as_deref() == Some(self.identity.as_str()));
        let transitions = old.and_then(|s| s.lease_transitions).unwrap_or(0);
        Lease {
            metadata: ObjectMeta {
                name: Some(self.name.clone()),
                resource_version: previous.and_then(|l| l.metadata.resource_version.clone()),
                ..ObjectMeta::default()
            },
            spec: Some(LeaseSpec {
                holder_identity: Some(self.identity.clone()),
                lease_duration_seconds: i32::try_from(LEASE_DURATION.as_secs()).ok(),
                acquire_time: if renewal { old.and_then(|s| s.acquire_time.clone()) } else { Some(now.clone()) },
                renew_time: Some(now),
                lease_transitions: Some(if renewal || previous.is_none() { transitions } else { transitions + 1 }),
                ..LeaseSpec::default()
            }),
        }
    }

    /// Gives the lease up, so another replica leads at once instead of after
    /// the lease runs out. Call it after the election task is stopped.
    pub async fn release(&self) {
        let release = async {
            let Some(mut lease) = self.api.get_opt(&self.name).await? else { return Ok(()) };
            let Some(spec) = lease.spec.as_mut() else { return Ok(()) };
            if spec.holder_identity.as_deref() != Some(self.identity.as_str()) {
                return Ok(());
            }
            spec.holder_identity = Some(String::new());
            spec.renew_time = Some(MicroTime(Timestamp::now()));
            self.api.replace(&self.name, &PostParams::default(), &lease).await.map(|_| ())
        };
        match tokio::time::timeout(CALL_TIMEOUT, release).await {
            Ok(Ok(())) => tracing::info!("released the leader lease"),
            Ok(Err(error)) => tracing::warn!(%error, "releasing the leader lease failed"),
            Err(_) => tracing::warn!("releasing the leader lease timed out"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(holder: &str, version: &str) -> Lease {
        Lease {
            metadata: ObjectMeta { resource_version: Some(version.into()), ..ObjectMeta::default() },
            spec: Some(LeaseSpec {
                holder_identity: Some(holder.into()),
                lease_duration_seconds: Some(15),
                ..LeaseSpec::default()
            }),
        }
    }

    #[test]
    fn a_replica_takes_a_lease_only_when_it_is_free_or_stale() {
        let start = Instant::now();
        let mut observed = Observed::default();
        assert_eq!(observed.step("a", None, start), Step::Create);
        assert_eq!(observed.step("a", Some(&lease("a", "1")), start), Step::Renew);
        assert_eq!(observed.step("a", Some(&lease("", "1")), start), Step::Take);

        // Held by another replica: wait for as long as it keeps renewing.
        assert_eq!(observed.step("a", Some(&lease("b", "1")), start), Step::Wait);
        let later = start + Duration::from_secs(14);
        assert_eq!(observed.step("a", Some(&lease("b", "1")), later), Step::Wait);
        assert_eq!(observed.step("a", Some(&lease("b", "2")), later), Step::Wait);
        assert_eq!(observed.step("a", Some(&lease("b", "2")), later + Duration::from_secs(14)), Step::Wait);
        assert_eq!(observed.step("a", Some(&lease("b", "2")), later + Duration::from_secs(16)), Step::Take);
    }
}
