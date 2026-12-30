//! Serves snapshots to proxies. One watch channel per Gateway holds its
//! latest snapshot; every subscriber of that Gateway follows the channel.
//!
//! A proxy that says it takes patches gets the whole snapshot once, and from
//! then on only what changed: the cache keeps the latest changes of each
//! Gateway, so a proxy that is a few versions behind gets them one after the
//! other. Any other proxy gets the whole snapshot.
//!
//! A snapshot holds private keys. Every call is checked by [`Discovery::admit`]
//! before it gets one: a new RPC must start with it too.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::{Stream, StreamExt};
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;
use tonic::metadata::MetadataMap;
use tonic::{Request, Response, Status};
use windgap_core as core;
use windgap_proto::v1alpha1 as pb;
use windgap_proto::v1alpha1::config_discovery_server::ConfigDiscovery;

use crate::fnv::fnv1a;
use crate::identity::{Authenticator, bearer, serves};

/// Namespace and name of a Gateway.
pub type GatewayKey = (String, String);

/// A Gateway's snapshot. Its version names its content: translation makes
/// it, so every replica and a restarted controller give the same name.
pub struct Published {
    snapshot: core::Snapshot,
    /// Made when the first proxy needs it.
    whole: OnceLock<Arc<pb::Snapshot>>,
}

impl Published {
    fn new(snapshot: &core::Snapshot) -> Arc<Self> {
        Arc::new(Self { snapshot: snapshot.clone(), whole: OnceLock::new() })
    }

    fn whole(&self) -> Arc<pb::Snapshot> {
        self.whole.get_or_init(|| Arc::new(pb::Snapshot::from(&self.snapshot))).clone()
    }

    fn routes(&self) -> usize {
        self.snapshot.listeners.iter().map(|l| l.routes.len()).sum()
    }
}

/// One change of a Gateway's snapshot.
struct Step {
    base: String,
    /// The routes the message carries.
    carried: usize,
    message: Arc<pb::Snapshot>,
}

/// The latest changes of a Gateway's snapshot, each from the version the one
/// before it made. The last one makes the latest snapshot.
#[derive(Default)]
struct Trail(VecDeque<Step>);

/// The changes a trail keeps. A proxy further behind gets a whole snapshot.
const TRAIL: usize = 64;

/// Changes that carry more than this share of the routes go out as a whole
/// snapshot: patches that size save little.
const PATCH_LIMIT: f64 = 0.5;

impl Trail {
    fn push(&mut self, patch: &core::Patch) {
        if self.0.len() == TRAIL {
            self.0.pop_front();
        }
        self.0.push_back(Step {
            base: patch.base.clone(),
            carried: patch.routes_carried(),
            message: Arc::new(pb::Snapshot::from(patch)),
        });
    }

    /// The changes that take a proxy from `have` to the latest snapshot,
    /// when the trail goes back that far and they carry at most `limit`
    /// routes.
    fn since(&self, have: &str, limit: f64) -> Option<Vec<Arc<pb::Snapshot>>> {
        // A version names content, so the last time it was the base counts.
        let from = self.0.iter().rposition(|step| step.base == have)?;
        let carried: usize = self.0.range(from..).map(|step| step.carried).sum();
        (carried as f64 <= limit).then(|| self.0.range(from..).map(|step| step.message.clone()).collect())
    }
}

struct Slot {
    sender: watch::Sender<Option<Arc<Published>>>,
    trail: Arc<Mutex<Trail>>,
}

impl Slot {
    fn new() -> Self {
        Self { sender: watch::channel(None).0, trail: Arc::default() }
    }
}

#[derive(Default)]
pub struct SnapshotCache {
    slots: Mutex<HashMap<GatewayKey, Slot>>,
}

impl SnapshotCache {
    /// Stores a Gateway's snapshot and wakes its subscribers if it is
    /// another than the one before. Returns the version when it is.
    pub fn publish(&self, key: GatewayKey, snapshot: &core::Snapshot) -> Option<String> {
        let mut slots = self.slots.lock().expect("snapshot cache lock");
        let slot = slots.entry(key).or_insert_with(Slot::new);
        let before = slot.sender.borrow().clone();
        if before.as_ref().is_some_and(|before| before.snapshot.version == snapshot.version) {
            return None;
        }
        let published = Published::new(snapshot);
        let limit = published.routes() as f64 * PATCH_LIMIT;
        let patch = before
            .and_then(|before| core::Patch::between(&before.snapshot, snapshot))
            .filter(|patch| patch.routes_carried() as f64 <= limit);
        {
            let mut trail = slot.trail.lock().expect("trail lock");
            match &patch {
                Some(patch) => trail.push(patch),
                None => trail.0.clear(),
            }
        }
        slot.sender.send_replace(Some(published));
        Some(snapshot.version.clone())
    }

    /// Like [`Self::publish`], for a snapshot that `patch` made of the one
    /// published before: nothing is compared.
    pub fn publish_patch(&self, key: GatewayKey, snapshot: &core::Snapshot, patch: &core::Patch) {
        let slots = self.slots.lock().expect("snapshot cache lock");
        let known = slots.get(&key).and_then(|slot| {
            let before = slot.sender.borrow();
            before.as_ref().is_some_and(|before| before.snapshot.version == patch.base).then_some(slot)
        });
        let Some(slot) = known else {
            drop(slots);
            self.publish(key, snapshot);
            return;
        };
        slot.trail.lock().expect("trail lock").push(patch);
        slot.sender.send_replace(Some(Published::new(snapshot)));
    }

    /// Drops every Gateway not in `keys`, which ends its subscribers' streams.
    pub fn retain(&self, keys: &HashSet<GatewayKey>) {
        self.slots.lock().expect("snapshot cache lock").retain(|key, _| keys.contains(key));
    }

    fn subscribe(&self, key: GatewayKey) -> Subscription {
        let mut slots = self.slots.lock().expect("snapshot cache lock");
        let slot = slots.entry(key).or_insert_with(Slot::new);
        Subscription { receiver: slot.sender.subscribe(), trail: slot.trail.clone() }
    }
}

struct Subscription {
    receiver: watch::Receiver<Option<Arc<Published>>>,
    trail: Arc<Mutex<Trail>>,
}

/// What one proxy has, on its stream.
struct Follower {
    trail: Arc<Mutex<Trail>>,
    takes_patches: bool,
    /// The version the last message made.
    have: Option<String>,
}

impl Follower {
    /// What to send now that `published` is the latest snapshot.
    fn next(&mut self, published: &Published) -> Vec<Arc<pb::Snapshot>> {
        let have = self.have.as_deref();
        if have == Some(published.snapshot.version.as_str()) {
            return Vec::new();
        }
        if self.takes_patches
            && let Some(have) = have
        {
            let limit = published.routes() as f64 * PATCH_LIMIT;
            let steps = self.trail.lock().expect("trail lock").since(have, limit);
            // The trail may be ahead of `published`; the next call sees that.
            if let Some(last) = steps.as_ref().and_then(|steps| steps.last()) {
                self.have = Some(last.version.clone());
                return steps.unwrap_or_default();
            }
        }
        self.have = Some(published.snapshot.version.clone());
        vec![published.whole()]
    }
}

/// How the proxies prove which Gateway they belong to.
pub struct Admission {
    pub authenticator: Arc<dyn Authenticator>,
    /// A stream is closed at this age, so a proxy comes back with a token
    /// that is still valid.
    pub max_stream_age: Duration,
}

pub struct Discovery {
    cache: Arc<SnapshotCache>,
    /// `None` serves anyone: only for a stream that carries no keys worth
    /// protecting, such as a local run.
    admission: Option<Admission>,
}

impl Discovery {
    pub fn new(cache: Arc<SnapshotCache>, admission: Option<Admission>) -> Self {
        Self { cache, admission }
    }

    /// Refuses a caller that is not a proxy of the Gateway it asks for.
    async fn admit(&self, metadata: &MetadataMap, request: &pb::SubscribeRequest) -> Result<(), Status> {
        let Some(admission) = &self.admission else { return Ok(()) };
        let gateway = format!("{}/{}", request.gateway_namespace, request.gateway_name);
        let account = match bearer(metadata) {
            Ok(token) => admission.authenticator.account(token).await,
            Err(status) => Err(status),
        };
        let account = account.inspect_err(|status| {
            tracing::warn!(gateway, node = request.node, reason = status.message(), "refused a config stream");
        })?;
        if !serves(&account, &request.gateway_namespace, &request.gateway_name) {
            let account = format!("{}/{}", account.0, account.1);
            tracing::warn!(
                gateway,
                node = request.node,
                account,
                "refused a config stream: not this Gateway's account"
            );
            return Err(Status::permission_denied("this service account is not the one of that Gateway"));
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl ConfigDiscovery for Discovery {
    type SubscribeStream = Pin<Box<dyn Stream<Item = Result<pb::Snapshot, Status>> + Send>>;

    async fn subscribe(
        &self,
        request: Request<pb::SubscribeRequest>,
    ) -> Result<Response<Self::SubscribeStream>, Status> {
        let (metadata, _, request) = request.into_parts();
        if request.gateway_namespace.is_empty() || request.gateway_name.is_empty() {
            return Err(Status::invalid_argument("gateway_namespace and gateway_name are required"));
        }
        self.admit(&metadata, &request).await?;
        tracing::info!(
            gateway = format!("{}/{}", request.gateway_namespace, request.gateway_name),
            node = request.node,
            "proxy subscribed"
        );
        // Spread, so the proxies of a Gateway do not all come back at once.
        let age = self.admission.as_ref().map(|a| a.max_stream_age.mul_f64(1.0 + spread(&request.node) * 0.1));
        let Subscription { receiver, trail } = self.cache.subscribe((request.gateway_namespace, request.gateway_name));
        let mut follower = Follower { trail, takes_patches: request.patches, have: None };
        let stream = WatchStream::new(receiver).flat_map(move |published| {
            let messages = published.map(|published| follower.next(&published)).unwrap_or_default();
            futures::stream::iter(messages.into_iter().map(|message| Ok((*message).clone())))
        });
        Ok(Response::new(match age {
            Some(age) => Box::pin(stream.take_until(tokio::time::sleep(age))),
            None => Box::pin(stream),
        }))
    }
}

/// A number from 0 to 1 that depends on the name.
fn spread(name: &str) -> f64 {
    (fnv1a(name.as_bytes()) % 1000) as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use tonic::Code;
    use tonic::transport::{Channel, Server};
    use windgap_proto::v1alpha1::config_discovery_client::ConfigDiscoveryClient;

    use prost::Message;

    use super::*;
    use crate::identity::Account;

    /// Knows two tokens.
    struct Fake;

    #[tonic::async_trait]
    impl Authenticator for Fake {
        async fn account(&self, token: &str) -> Result<Account, Status> {
            match token {
                "edge-token" => Ok(("default".into(), "windgap-edge".into())),
                "other-token" => Ok(("default".into(), "windgap-other".into())),
                _ => Err(Status::unauthenticated("the token is not valid")),
            }
        }
    }

    fn edge() -> GatewayKey {
        ("default".into(), "edge".into())
    }

    /// A server on a local port with a snapshot for default/edge.
    async fn serve(admission: Option<Admission>) -> ConfigDiscoveryClient<Channel> {
        let cache = Arc::new(SnapshotCache::default());
        cache.publish(edge(), &table(&[]));
        serve_cache(cache, admission).await
    }

    async fn serve_cache(cache: Arc<SnapshotCache>, admission: Option<Admission>) -> ConfigDiscoveryClient<Channel> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = pb::config_discovery_server::ConfigDiscoveryServer::new(Discovery::new(cache, admission));
        tokio::spawn(
            Server::builder()
                .add_service(service)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        ConfigDiscoveryClient::connect(format!("http://{addr}")).await.unwrap()
    }

    fn request(gateway: &str, token: Option<&str>) -> Request<pb::SubscribeRequest> {
        request_with(gateway, token, false)
    }

    fn request_with(gateway: &str, token: Option<&str>, patches: bool) -> Request<pb::SubscribeRequest> {
        let mut request = Request::new(pb::SubscribeRequest {
            gateway_namespace: "default".into(),
            gateway_name: gateway.into(),
            node: "test".into(),
            patches,
        });
        if let Some(token) = token {
            request.metadata_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        }
        request
    }

    fn admission(max_stream_age: Duration) -> Option<Admission> {
        Some(Admission { authenticator: Arc::new(Fake), max_stream_age })
    }

    #[tokio::test]
    async fn only_the_gateways_own_account_gets_its_snapshot() {
        let mut client = serve(admission(Duration::from_secs(60))).await;

        let refused = |status: Status| status.code();
        assert_eq!(
            client.subscribe(request("edge", None)).await.map(drop).map_err(refused),
            Err(Code::Unauthenticated)
        );
        assert_eq!(
            client.subscribe(request("edge", Some("made-up"))).await.map(drop).map_err(refused),
            Err(Code::Unauthenticated)
        );
        // A real proxy, of another Gateway.
        assert_eq!(
            client.subscribe(request("edge", Some("other-token"))).await.map(drop).map_err(refused),
            Err(Code::PermissionDenied)
        );
        assert_eq!(
            client.subscribe(request("other", Some("edge-token"))).await.map(drop).map_err(refused),
            Err(Code::PermissionDenied)
        );

        let mut stream = client.subscribe(request("edge", Some("edge-token"))).await.unwrap().into_inner();
        assert!(stream.message().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_stream_ends_at_its_maximum_age() {
        let mut client = serve(admission(Duration::from_millis(200))).await;
        let mut stream = client.subscribe(request("edge", Some("edge-token"))).await.unwrap().into_inner();
        assert!(stream.message().await.unwrap().is_some());
        let end = tokio::time::timeout(Duration::from_secs(5), stream.message()).await;
        assert!(matches!(end, Ok(Ok(None))), "the stream should end cleanly");
    }

    #[tokio::test]
    async fn without_admission_anyone_is_served() {
        let mut client = serve(None).await;
        let mut stream = client.subscribe(request("edge", None)).await.unwrap().into_inner();
        assert!(stream.message().await.unwrap().is_some());
    }

    fn route(name: &str, endpoint: &str) -> Arc<core::Route> {
        Arc::new(core::Route {
            name: name.into(),
            hostnames: vec![],
            matches: vec![core::RouteMatch {
                path: core::PathMatch::Prefix("/".into()),
                method: None,
                headers: vec![],
            }],
            request_headers: core::HeaderModifier::default(),
            response_headers: core::HeaderModifier::default(),
            redirect: None,
            backends: vec![core::Backend {
                name: "default/web:80".into(),
                weight: 1,
                resolved: true,
                endpoints: vec![endpoint.parse().unwrap()],
            }],
            timeouts: core::Timeouts::default(),
            retry: None,
        })
    }

    /// One listener with these routes, each made new. The version names
    /// the content, as translation's does.
    fn table(routes: &[(&str, &str)]) -> core::Snapshot {
        let routes = routes.iter().map(|(name, endpoint)| route(name, endpoint)).collect();
        let listener = core::Listener { name: "http".into(), port: 80, hostname: None, tls: None, routes };
        let mut snapshot = core::Snapshot { version: String::new(), listeners: vec![listener] };
        snapshot.version = format!("{:016x}", fnv1a(&pb::Snapshot::from(&snapshot).encode_to_vec()));
        snapshot
    }

    /// `before` with the endpoint of one route changed, and the routes that
    /// stay shared, as translation leaves them.
    fn with(before: &core::Snapshot, name: &str, endpoint: &str) -> core::Snapshot {
        let mut snapshot = before.clone();
        snapshot.version = String::new();
        for kept in &mut snapshot.listeners[0].routes {
            if kept.name == name {
                *kept = route(name, endpoint);
            }
        }
        snapshot.version = format!("{:016x}", fnv1a(&pb::Snapshot::from(&snapshot).encode_to_vec()));
        snapshot
    }

    /// A proxy on `cache` that takes patches, and what it gets now.
    fn follower(cache: &SnapshotCache) -> (Follower, watch::Receiver<Option<Arc<Published>>>) {
        let Subscription { receiver, trail } = cache.subscribe(edge());
        (Follower { trail, takes_patches: true, have: None }, receiver)
    }

    fn latest(receiver: &watch::Receiver<Option<Arc<Published>>>) -> Arc<Published> {
        receiver.borrow().clone().unwrap()
    }

    const FOUR: [(&str, &str); 4] =
        [("a", "10.0.0.1:80"), ("b", "10.0.0.2:80"), ("c", "10.0.0.3:80"), ("d", "10.0.0.4:80")];

    #[test]
    fn the_same_version_is_published_once() {
        let cache = SnapshotCache::default();
        let first = table(&FOUR);
        assert_eq!(cache.publish(edge(), &first), Some(first.version.clone()));
        // The same routes in new allocations, as after a pass that worked everything out again.
        assert_eq!(cache.publish(edge(), &table(&FOUR)), None);
        let (mut proxy, receiver) = follower(&cache);
        assert_eq!(proxy.next(&latest(&receiver)).len(), 1);
        assert!(proxy.next(&latest(&receiver)).is_empty());

        let other = with(&first, "c", "10.0.0.9:80");
        assert_eq!(cache.publish(edge(), &other), Some(other.version.clone()));
    }

    #[test]
    fn a_small_change_is_kept_as_a_patch_for_those_who_have_the_base() {
        let cache = SnapshotCache::default();
        let first = table(&FOUR);
        cache.publish(edge(), &first);
        let (mut proxy, receiver) = follower(&cache);
        let (mut late, _) = follower(&cache);
        let (mut plain, _) = follower(&cache);
        plain.takes_patches = false;
        for proxy in [&mut proxy, &mut late, &mut plain] {
            let whole = proxy.next(&latest(&receiver));
            assert_eq!((whole.len(), whole[0].listeners[0].routes.len()), (1, 4));
            assert!(whole[0].patch.is_none());
        }

        let second = with(&first, "c", "10.0.0.9:80");
        cache.publish(edge(), &second);
        let sent = proxy.next(&latest(&receiver));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].version, second.version);
        assert!(sent[0].listeners.is_empty());
        let carried = sent[0].patch.as_ref().expect("a patch");
        assert_eq!(carried.base, first.version);
        assert_eq!(carried.routes.len(), 1);
        assert_eq!(carried.routes[0].put.len(), 1);
        assert_eq!(carried.routes[0].remove, [2]);

        // A proxy that missed a version gets both changes, in order.
        let third = with(&second, "a", "10.0.0.8:80");
        cache.publish(edge(), &third);
        let sent = late.next(&latest(&receiver));
        let steps: Vec<_> = sent.iter().map(|m| (m.patch.as_ref().unwrap().base.clone(), m.version.clone())).collect();
        assert_eq!(steps, [(first.version.clone(), second.version.clone()), (second.version, third.version.clone())]);
        assert!(late.next(&latest(&receiver)).is_empty());

        // One that does not take patches, one that is new, and one with a version nobody knows.
        let (mut new, _) = follower(&cache);
        let (mut lost, _) = follower(&cache);
        lost.have = Some("an-older-one".into());
        for proxy in [&mut plain, &mut new, &mut lost] {
            let whole = proxy.next(&latest(&receiver));
            assert_eq!(whole.len(), 1);
            assert!(whole[0].patch.is_none());
            assert_eq!(whole[0].version, third.version);
            assert_eq!(whole[0].listeners[0].routes.len(), 4);
        }
    }

    #[test]
    fn changes_of_most_routes_go_out_whole() {
        let cache = SnapshotCache::default();
        let first = table(&FOUR);
        cache.publish(edge(), &first);
        let (mut proxy, receiver) = follower(&cache);
        let (mut late, _) = follower(&cache);
        proxy.next(&latest(&receiver));
        late.next(&latest(&receiver));

        // Three of four in one change.
        let second = with(&with(&with(&first, "a", "10.0.0.9:80"), "b", "10.0.0.9:80"), "c", "10.0.0.9:80");
        cache.publish(edge(), &second);
        assert!(proxy.next(&latest(&receiver))[0].patch.is_none());

        // Three of four in three changes, for a proxy that missed them all.
        let mut next = second;
        for name in ["a", "b", "c"] {
            next = with(&next, name, "10.0.0.7:80");
            cache.publish(edge(), &next);
            assert!(proxy.next(&latest(&receiver))[0].patch.is_some());
        }
        let sent = late.next(&latest(&receiver));
        assert_eq!((sent.len(), sent[0].patch.is_none()), (1, true));
        assert_eq!(sent[0].version, next.version);
    }

    #[test]
    fn a_trail_goes_back_only_so_far() {
        let cache = SnapshotCache::default();
        let routes: Vec<(String, &str)> = (0..400).map(|n| (format!("r{n}"), "10.0.0.1:80")).collect();
        let routes: Vec<(&str, &str)> = routes.iter().map(|(name, endpoint)| (name.as_str(), *endpoint)).collect();
        let mut next = table(&routes);
        cache.publish(edge(), &next);
        let (mut first, receiver) = follower(&cache);
        let (mut second, _) = follower(&cache);
        first.next(&latest(&receiver));
        for step in 0..=TRAIL {
            if step == 1 {
                second.next(&latest(&receiver));
            }
            next = with(&next, &format!("r{step}"), "10.0.0.2:80");
            cache.publish(edge(), &next);
        }
        // One change too many for the first, just enough for the second.
        assert!(first.next(&latest(&receiver))[0].patch.is_none());
        let sent = second.next(&latest(&receiver));
        assert_eq!(sent.len(), TRAIL);
        assert!(sent.iter().all(|message| message.patch.is_some()));
        assert_eq!(sent[TRAIL - 1].version, next.version);
    }

    #[test]
    fn a_patch_from_a_pass_over_changes_is_published_as_it_is() {
        let cache = SnapshotCache::default();
        let first = table(&FOUR);
        cache.publish(edge(), &first);
        let (mut proxy, receiver) = follower(&cache);
        proxy.next(&latest(&receiver));

        let second = with(&first, "b", "10.0.0.9:80");
        let patch = core::Patch::between(&first, &second).unwrap();
        cache.publish_patch(edge(), &second, &patch);
        let sent = proxy.next(&latest(&receiver));
        assert_eq!(windgap_proto::Update::try_from((*sent[0]).clone()).unwrap(), windgap_proto::Update::Patch(patch));

        // A patch for another snapshot than the published one: the snapshot is compared.
        let third = with(&second, "d", "10.0.0.9:80");
        let stray = core::Patch { base: "another".into(), ..core::Patch::between(&second, &third).unwrap() };
        cache.publish_patch(edge(), &third, &stray);
        let sent = proxy.next(&latest(&receiver));
        assert_eq!(sent[0].patch.as_ref().map(|patch| patch.base.as_str()), Some(second.version.as_str()));
        // And for a Gateway that has none yet.
        let other = ("default".to_string(), "other".to_string());
        cache.publish_patch(other.clone(), &third, &stray);
        assert_eq!(cache.subscribe(other).receiver.borrow().as_ref().unwrap().snapshot.version, third.version);
    }

    #[tokio::test]
    async fn a_proxy_that_takes_patches_gets_the_whole_snapshot_once_and_then_changes() {
        let cache = Arc::new(SnapshotCache::default());
        let first = table(&FOUR);
        cache.publish(edge(), &first);
        let mut client = serve_cache(cache.clone(), None).await;
        let mut patched = client.subscribe(request_with("edge", None, true)).await.unwrap().into_inner();
        let mut whole = client.subscribe(request_with("edge", None, false)).await.unwrap().into_inner();
        for stream in [&mut patched, &mut whole] {
            let got = stream.message().await.unwrap().unwrap();
            assert_eq!((got.version.as_str(), got.listeners[0].routes.len()), (first.version.as_str(), 4));
            assert!(got.patch.is_none());
        }

        let second = with(&first, "a", "10.0.0.9:80");
        cache.publish(edge(), &second);
        let update = patched.message().await.unwrap().unwrap();
        assert_eq!(update.version, second.version);
        assert_eq!(update.patch.as_ref().map(|patch| patch.base.as_str()), Some(first.version.as_str()));
        assert!(update.listeners.is_empty());
        // What the proxy makes of the patch is the snapshot the other one gets.
        let windgap_proto::Update::Patch(patch) = windgap_proto::Update::try_from(update).unwrap() else {
            panic!("a patch");
        };
        assert_eq!(patch.apply(&first).as_ref(), Ok(&second));

        let update = whole.message().await.unwrap().unwrap();
        assert!(update.patch.is_none());
        assert_eq!(update.listeners[0].routes.len(), 4);

        // Two changes before the proxy reads again: it gets both, and ends at the latest.
        let third = with(&second, "b", "10.0.0.9:80");
        let fourth = with(&third, "c", "10.0.0.9:80");
        cache.publish(edge(), &third);
        cache.publish(edge(), &fourth);
        let mut have = second;
        while have.version != fourth.version {
            let update = patched.message().await.unwrap().unwrap();
            let windgap_proto::Update::Patch(patch) = windgap_proto::Update::try_from(update).unwrap() else {
                panic!("a patch");
            };
            patch.apply_to(&mut have).unwrap();
        }
        assert_eq!(have, fourth);
    }
}
