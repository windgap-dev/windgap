//! The Windgap controller.
//!
//! It watches Gateway API resources, translates them into one snapshot per
//! Gateway, serves the snapshots to the proxies, runs a proxy Deployment per
//! Gateway, set up by its `WindgapParameters`, and writes status back.
//!
//! The watches note what changed. A change to routes, Services or endpoints
//! gets a pass over those only: it translates the routes it touches, sends
//! the proxies the difference and writes the statuses that may be other
//! now. Any other change, and from time to time nothing at all, gets a pass
//! over all resources, which is simple and always consistent. That one too
//! works again only on what changed: translation keeps its results per
//! route, and unchanged proxy resources and statuses cost no API call.
//!
//! Several replicas can run. All of them serve snapshots; the one that holds
//! the leader lease writes to the cluster.

mod certificate;
#[cfg(test)]
mod chart;
mod deploy;
mod discovery;
mod fnv;
mod health;
mod identity;
mod leader;
mod memory;
mod parameters;
mod status;
mod streamtls;
mod translate;

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::Parser;
use futures::{Future, StreamExt};
use gateway_api::gatewayclasses::GatewayClass;
use gateway_api::gateways::Gateway;
use gateway_api::httproutes::HttpRoute;
use gateway_api::listenersets::ListenerSet;
use gateway_api::referencegrants::ReferenceGrant;
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::core::v1::{Namespace, Secret, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use kube::runtime::reflector::{self, ObjectRef, Store};
use kube::runtime::{WatchStreamExt, watcher};
use kube::{Api, Client, Resource, ResourceExt};
use serde::de::DeserializeOwned;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio_rustls::TlsAcceptor;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use windgap_proto::v1alpha1::config_discovery_server::ConfigDiscoveryServer;

use crate::deploy::{Deployer, Existing, MANAGED_BY, MANAGED_BY_LABEL, resource_name};
use crate::discovery::{Admission, Discovery, GatewayKey, SnapshotCache};
use crate::identity::TokenReviews;
use crate::leader::Election;
use crate::parameters::{Customization, WindgapParameters, WindgapParametersSpec};
use crate::status::{Runtime, Work};
use crate::streamtls::StreamTls;
use crate::translate::{Changes, Cluster, GATEWAY_GROUP, GatewayPlan, Memo, World, key, translate_with};

#[derive(Parser, Debug)]
#[command(version, about = "Windgap Gateway API controller")]
struct Args {
    /// GatewayClasses with this controllerName are ours.
    #[arg(long, env = "WINDGAP_CONTROLLER_NAME", default_value = "windgap.dev/gateway-controller")]
    controller_name: String,

    /// Address the config server listens on.
    #[arg(long, env = "WINDGAP_CONFIG_ADDR", default_value = "0.0.0.0:18000")]
    config_addr: SocketAddr,

    /// Address of the health endpoints: `/healthz` and `/readyz`.
    #[arg(long, env = "WINDGAP_HEALTH_ADDR", default_value_t = SocketAddr::from(([0, 0, 0, 0], health::PORT)))]
    health_addr: SocketAddr,

    /// URL the proxies use to reach the config server.
    #[arg(long, env = "WINDGAP_CONFIG_ENDPOINT")]
    config_endpoint: String,

    /// Image of the proxies the controller deploys.
    #[arg(long, env = "WINDGAP_PROXY_IMAGE")]
    proxy_image: String,

    /// Namespace of the leader lease. Without it there is no election and
    /// this process acts as the leader: for a single replica outside a cluster.
    #[arg(long, env = "WINDGAP_LEASE_NAMESPACE")]
    lease_namespace: Option<String>,

    #[arg(long, env = "WINDGAP_LEASE_NAME", default_value = "windgap-controller")]
    lease_name: String,

    /// Name of this replica in the lease. The pod name.
    #[arg(long, env = "WINDGAP_POD_NAME", default_value = "")]
    identity: String,

    /// The controller's own namespace. It holds the certificate of the config
    /// stream.
    #[arg(long, env = "WINDGAP_NAMESPACE")]
    namespace: Option<String>,

    /// Secret with the certificate of the config stream: `tls.crt`, `tls.key`
    /// and `ca.crt`.
    #[arg(long, env = "WINDGAP_CONFIG_TLS_SECRET", default_value = "windgap-config-tls")]
    config_tls_secret: String,

    /// Something else keeps that Secret, such as cert-manager. The controller
    /// only reads it.
    #[arg(long, env = "WINDGAP_CONFIG_TLS_PROVIDED")]
    config_tls_provided: bool,

    /// Serves the config stream in plain text to anyone who asks. The stream
    /// carries private keys: for local runs only.
    #[arg(long, env = "WINDGAP_INSECURE_CONFIG_STREAM")]
    insecure_config_stream: bool,

    /// Age at which a config stream is closed, so the proxy returns with a
    /// fresh token. Keep it below the life of the tokens, which is an hour.
    #[arg(long, env = "WINDGAP_MAX_STREAM_AGE_SECONDS", default_value_t = 1800)]
    max_stream_age_seconds: u64,

    /// Namespaces to work in, comma separated. Empty means the whole cluster.
    /// The controller's own namespace is always included.
    #[arg(long, env = "WINDGAP_WATCH_NAMESPACES", value_delimiter = ',')]
    watch_namespaces: Vec<String>,

    /// Where a WindgapParameters may set `image` and `overlays`, which can
    /// run any container in the Gateway's namespace.
    #[arg(long, env = "WINDGAP_ALLOW_IMAGE_AND_OVERLAYS", value_enum, default_value_t)]
    allow_image_and_overlays: Customization,
}

/// The caches of one kind: one for the whole cluster, or one for each
/// watched namespace.
struct Cache<K>(Vec<Store<K>>)
where
    K: Resource + Clone + 'static,
    K::DynamicType: Eq + Hash + Clone;

impl<K> Cache<K>
where
    K: Resource + Clone + 'static,
    K::DynamicType: Eq + Hash + Clone,
{
    fn state(&self) -> Vec<Arc<K>> {
        self.0.iter().flat_map(Store::state).collect()
    }

    fn get(&self, key: &ObjectRef<K>) -> Option<Arc<K>> {
        self.0.iter().find_map(|store| store.get(key))
    }

    async fn wait_until_ready(&self) -> anyhow::Result<()> {
        for store in &self.0 {
            store.wait_until_ready().await.context("a watch stopped")?;
        }
        Ok(())
    }
}

/// What the watches saw since the last pass, and the signal that there is
/// something.
#[derive(Default)]
struct Seen {
    changes: Mutex<Changes>,
    signal: Notify,
}

impl Seen {
    fn note(&self, note: impl FnOnce(&mut Changes)) {
        note(&mut self.changes.lock().expect("changes lock"));
        self.signal.notify_one();
    }

    fn take(&self) -> Changes {
        std::mem::take(&mut self.changes.lock().expect("changes lock"))
    }
}

/// How an event about an object goes into [`Changes`].
type Note<K> = fn(&mut Changes, &K);

/// For the kinds a pass over changes does not follow.
fn everything<K>(changes: &mut Changes, _: &K) {
    changes.everything = true;
}

/// A proxy's own Service gives its Gateway its addresses, which no pass
/// over changes reads.
fn service_changed(changes: &mut Changes, service: &Service) {
    if service.labels().get(MANAGED_BY_LABEL).is_some_and(|by| by == MANAGED_BY) {
        changes.everything = true;
    } else {
        changes.services.insert(key(service));
    }
}

/// Starts the caches, in the namespaces the controller works in.
struct Watches {
    client: Client,
    /// Empty for the whole cluster.
    namespaces: Vec<String>,
    seen: Arc<Seen>,
}

impl Watches {
    fn cluster<K>(&self, config: watcher::Config, note: Note<K>) -> Cache<K>
    where
        K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
        K::DynamicType: Default + Eq + Hash + Clone + Send + Sync,
    {
        Cache(vec![watch(Api::all(self.client.clone()), config, &self.seen, note)])
    }

    fn namespaced<K>(&self, config: watcher::Config, note: Note<K>) -> Cache<K>
    where
        K: Resource<Scope = NamespaceResourceScope> + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
        K::DynamicType: Default + Eq + Hash + Clone + Send + Sync,
    {
        if self.namespaces.is_empty() {
            return self.cluster(config, note);
        }
        let api = |namespace: &String| Api::namespaced(self.client.clone(), namespace);
        Cache(self.namespaces.iter().map(|n| watch(api(n), config.clone(), &self.seen, note)).collect())
    }
}

struct Stores {
    classes: Cache<GatewayClass>,
    gateways: Cache<Gateway>,
    /// Empty where the cluster has no ListenerSet kind.
    listener_sets: Cache<ListenerSet>,
    routes: Cache<HttpRoute>,
    services: Cache<Service>,
    slices: Cache<EndpointSlice>,
    /// Only Secrets of type `kubernetes.io/tls`: certificates are all the
    /// controller needs, so it keeps no other Secret in memory.
    secrets: Cache<Secret>,
    grants: Cache<ReferenceGrant>,
    namespaces: Cache<Namespace>,
    parameters: Cache<WindgapParameters>,
    /// Only the proxy Deployments this controller created.
    deployments: Cache<Deployment>,
    /// Only the autoscalers this controller created.
    autoscalers: Cache<HorizontalPodAutoscaler>,
    /// Under every WindgapParameters: the proxy image of this release.
    defaults: WindgapParametersSpec,
    allow: Customization,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_env("WINDGAP_LOG").unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(std::io::stdout().is_terminal()).init();

    // Before anything that can wait: a controller that waits is alive.
    let health = Arc::new(health::Health::default());
    let listener = TcpListener::bind(args.health_addr).await.context("binding the health address")?;
    health::serve(listener, health.clone());

    let client = Client::try_default().await.context("connecting to Kubernetes")?;
    let seen = Arc::new(Seen::default());

    let mut namespaces: Vec<String> = args.watch_namespaces.iter().filter(|n| !n.is_empty()).cloned().collect();
    if !namespaces.is_empty() {
        // The install's default WindgapParameters live next to the controller.
        namespaces.extend(args.namespace.clone());
        namespaces.sort();
        namespaces.dedup();
        tracing::info!(?namespaces, "working in these namespaces only");
    }
    let watches = Watches { client: client.clone(), namespaces, seen: seen.clone() };
    let all = watcher::Config::default;
    let managed = watcher::Config::default().labels(&format!("{MANAGED_BY_LABEL}={MANAGED_BY}"));
    let tls_secrets = watcher::Config::default().fields("type=kubernetes.io/tls");
    let listener_sets = has_listener_sets(&client).await;
    if !listener_sets {
        tracing::info!("this cluster has no ListenerSet kind: restart the controller after installing it");
    }
    let stores = Stores {
        classes: watches.cluster(all(), everything),
        gateways: watches.namespaced(all(), |changes, gateway| {
            changes.gateways.insert(key(gateway));
        }),
        listener_sets: if listener_sets { watches.namespaced(all(), everything) } else { Cache(Vec::new()) },
        routes: watches.namespaced(all(), |changes, route| {
            changes.routes.insert(key(route));
        }),
        services: watches.namespaced(all(), service_changed),
        slices: watches.namespaced(all(), |changes, slice| {
            changes.slices.insert(key(slice));
        }),
        secrets: watches.namespaced(tls_secrets, everything),
        grants: watches.namespaced(all(), everything),
        namespaces: watches.cluster(all(), everything),
        parameters: watches.namespaced(all(), everything),
        deployments: watches.namespaced(managed.clone(), everything),
        autoscalers: watches.namespaced(managed, everything),
        defaults: WindgapParametersSpec { image: Some(args.proxy_image), ..WindgapParametersSpec::default() },
        allow: args.allow_image_and_overlays,
    };
    stores.wait_until_ready().await?;
    tracing::info!(controller_name = args.controller_name, "caches are ready");

    let election = match &args.lease_namespace {
        Some(_) if args.identity.is_empty() => bail!("leader election needs --identity"),
        Some(namespace) => Some(Election::new(client.clone(), namespace, args.lease_name, args.identity)),
        None => None,
    };
    let (alone, _) = watch::channel(true);
    let (mut leader, election_task) = match &election {
        Some(election) => {
            let (leader, task) = election.start();
            (leader, Some(task))
        }
        None => {
            tracing::info!("no lease namespace: running without leader election");
            (alone.subscribe(), None)
        }
    };

    let endpoint: http::Uri = args.config_endpoint.parse().context("--config-endpoint is not a URL")?;
    let stream_tls = if args.insecure_config_stream {
        tracing::warn!("the config stream is plain text and open to anyone: for local runs only");
        None
    } else {
        if endpoint.scheme_str() != Some("https") {
            bail!("--config-endpoint must be an https URL unless --insecure-config-stream is set");
        }
        let namespace = args.namespace.as_deref().context("the config stream certificate needs --namespace")?;
        let tls = Arc::new(StreamTls::default());
        // The proxies' Deployments carry the CA.
        let certificate_changed = {
            let seen = seen.clone();
            move || seen.note(|changes| changes.everything = true)
        };
        streamtls::follow(client.clone(), namespace, &args.config_tls_secret, tls.clone(), certificate_changed);
        if !args.config_tls_provided {
            let names = certificate_names(endpoint.host().unwrap_or_default());
            streamtls::keep(client.clone(), namespace, &args.config_tls_secret, names);
        }
        let secret = format!("{namespace}/{}", args.config_tls_secret);
        while tokio::time::timeout(Duration::from_secs(30), tls.wait()).await.is_err() {
            tracing::info!(secret, "waiting for the config stream certificate");
        }
        Some(tls)
    };

    let cache = Arc::new(SnapshotCache::default());
    let admission = stream_tls.as_ref().map(|_| Admission {
        authenticator: Arc::new(TokenReviews::new(client.clone())),
        max_stream_age: Duration::from_secs(args.max_stream_age_seconds),
    });
    let service = ConfigDiscoveryServer::new(Discovery::new(cache.clone(), admission));
    let router = tonic::transport::Server::builder()
        .http2_keepalive_interval(Some(Duration::from_secs(10)))
        .add_service(service);
    let listener = TcpListener::bind(args.config_addr).await.context("binding the config address")?;
    let server: Pin<Box<dyn Future<Output = Result<(), tonic::transport::Error>> + Send>> = match &stream_tls {
        Some(tls) => Box::pin(router.serve_with_incoming(tls_connections(listener, tls.server_config()?))),
        None => Box::pin(router.serve_with_incoming(TcpListenerStream::new(listener))),
    };
    health.set_ready();
    tracing::info!(addr = %args.config_addr, tls = stream_tls.is_some(), "serving config");

    let deployer = Deployer::new(client.clone(), args.config_endpoint, stream_tls);
    let statuses =
        status::start(client.clone(), args.controller_name.clone(), status::supported_features(listener_sets));

    let reconciler = async {
        let mut resync = tokio::time::interval(RESYNC);
        let mut state = State::default();
        let mut freed = memory::Freed::default();
        let on = On {
            controller_name: &args.controller_name,
            stores: &stores,
            cache: &cache,
            deployer: &deployer,
            statuses: &statuses,
        };
        loop {
            // From time to time a pass takes nothing for granted, in case
            // something drifted that no event told about.
            let fresh = tokio::select! {
                () = seen.signal.notified() => false,
                _ = resync.tick() => true,
                // A new leader writes what the last one left undone.
                Ok(()) = leader.changed() => true,
                () = freed.due() => {
                    freed.give_back();
                    continue;
                }
            };
            let started = Instant::now();
            let changes = seen.take();
            if !fresh && changes.is_empty() {
                continue;
            }
            let pass = Pass { leads: *leader.borrow_and_update(), fresh };
            reconcile(&on, &mut state, &changes, pass).await;
            if std::mem::take(&mut state.shrunk) {
                freed.owe();
            }
            // The first event of a burst is served at once. The events that
            // come while the pass runs and rests are served by the next one,
            // and a pass never takes more than half of the time.
            tokio::time::sleep(started.elapsed().clamp(MIN_REST, MAX_REST)).await;
        }
    };

    tokio::select! {
        result = server => result.context("config server")?,
        () = reconciler => {}
        // Config streams stay open for the life of a proxy, so there is nothing to
        // wait for. Proxies keep their last table and reconnect.
        () = shutdown_signal() => {}
    }
    if let (Some(election), Some(task)) = (election, election_task) {
        task.abort();
        election.release().await;
    }
    Ok(())
}

/// How often a pass starts from nothing.
const RESYNC: Duration = Duration::from_secs(300);

/// The rest after a pass: as long as the pass took, within these bounds.
const MIN_REST: Duration = Duration::from_millis(1);
const MAX_REST: Duration = Duration::from_millis(250);

#[derive(Clone, Copy)]
struct Pass {
    /// This replica writes to the cluster.
    leads: bool,
    /// Work everything out again and apply the proxy resources even when
    /// they look unchanged.
    fresh: bool,
}

/// Whether the cluster serves the ListenerSet kind.
async fn has_listener_sets(client: &Client) -> bool {
    let kind = kube::core::GroupVersionKind::gvk(GATEWAY_GROUP, "v1", "ListenerSet");
    kube::discovery::pinned_kind(client, &kind).await.is_ok()
}

/// What the passes work on.
struct On<'a> {
    controller_name: &'a str,
    stores: &'a Stores,
    cache: &'a SnapshotCache,
    deployer: &'a Deployer,
    statuses: &'a status::Sender,
}

/// What a pass leaves for the next ones.
#[derive(Default)]
struct State {
    memo: Memo,
    /// Why the cluster refused a Gateway's generated resources in the last
    /// pass over everything.
    rejected: HashMap<GatewayKey, String>,
    /// A pass since the last look may have let go of memory.
    shrunk: bool,
}

impl Cluster for Stores {
    fn gateway(&self, key: &(String, String)) -> Option<Arc<Gateway>> {
        self.gateways.get(&ObjectRef::new(&key.1).within(&key.0))
    }

    fn route(&self, key: &(String, String)) -> Option<Arc<HttpRoute>> {
        self.routes.get(&ObjectRef::new(&key.1).within(&key.0))
    }

    fn service(&self, key: &(String, String)) -> Option<Arc<Service>> {
        self.services.get(&ObjectRef::new(&key.1).within(&key.0))
    }

    fn slice(&self, key: &(String, String)) -> Option<Arc<EndpointSlice>> {
        self.slices.get(&ObjectRef::new(&key.1).within(&key.0))
    }
}

/// A pass over what changed, when that is enough. Says whether it was.
fn reconcile_changes(on: &On<'_>, state: &mut State, changes: &Changes, leads: bool) -> bool {
    let Some(delta) = state.memo.changed(changes, on.stores) else { return false };
    state.shrunk |= !delta.gone.is_empty();
    let plans = state.memo.gateways();
    for (place, patch) in &delta.patches {
        let plan = &plans[*place];
        let key = gateway_key(plan);
        tracing::debug!(gateway = format!("{}/{}", key.0, key.1), version = patch.version, "published a change");
        on.cache.publish_patch(key, &plan.snapshot, patch);
    }
    if leads {
        let gateways = delta.gateways.iter().map(|place| {
            let plan = &plans[*place];
            let key = gateway_key(plan);
            let rejected = state.rejected.get(&key).cloned();
            (plan.without_routes(), Runtime { rejected, ..observe(on.stores, &key) })
        });
        on.statuses.changes(gateways.collect(), delta.routes, delta.gone);
    }
    true
}

async fn reconcile(on: &On<'_>, state: &mut State, changes: &Changes, pass: Pass) {
    let Pass { leads, fresh } = pass;
    if fresh {
        state.memo.invalidate();
    } else if reconcile_changes(on, state, changes, leads) {
        return;
    }
    let On { controller_name, stores, cache, deployer, statuses } = *on;
    state.shrunk = true;
    let memo = &mut state.memo;
    let world = World {
        classes: stores.classes.state(),
        gateways: stores.gateways.state(),
        listener_sets: stores.listener_sets.state(),
        routes: stores.routes.state(),
        services: stores.services.state(),
        slices: stores.slices.state(),
        secrets: stores.secrets.state(),
        grants: stores.grants.state(),
        namespaces: stores.namespaces.state(),
        parameters: stores.parameters.state(),
        defaults: stores.defaults.clone(),
        allow: stores.allow,
    };
    let outcome = translate_with(&world, controller_name, memo);

    let mut live = HashSet::new();
    let mut runtime = HashMap::new();
    for plan in &outcome.gateways {
        let key = gateway_key(plan);
        let gateway = format!("{}/{}", key.0, key.1);
        if let Some(version) = cache.publish(key.clone(), &plan.snapshot) {
            let routes: usize = plan.snapshot.listeners.iter().map(|l| l.routes.len()).sum();
            tracing::info!(gateway, version, routes, "published snapshot");
        }
        let mut state = observe(stores, &key);
        // With unusable parameters the proxies stay as they are.
        if leads && let Ok(settings) = &plan.settings {
            let object = ObjectRef::new(&resource_name(&key.1)).within(&key.0);
            let deployment = stores.deployments.get(&object);
            let existing = Existing {
                deployment: deployment.as_deref(),
                autoscaler: stores.autoscalers.get(&ObjectRef::new(&object.name).within(&key.0)).is_some(),
            };
            if let Err(error) = deployer.apply(plan, settings, existing, fresh).await {
                tracing::warn!(gateway, %error, "applying the proxy resources failed");
                // Bad values in the parameters, most often in an overlay.
                if let kube::Error::Api(status) = &error
                    && matches!(status.code, 400 | 422)
                {
                    state.rejected = Some(status.message.clone());
                }
            }
        }
        runtime.insert(key.clone(), state);
        live.insert(key);
    }
    cache.retain(&live);
    deployer.retain(&live);

    state.rejected = runtime.iter().filter_map(|(key, state)| Some((key.clone(), state.rejected.clone()?))).collect();
    statuses.everything(leads.then(|| Work { outcome, runtime }));
}

fn gateway_key(plan: &GatewayPlan) -> GatewayKey {
    (plan.gateway.namespace().unwrap_or_default(), plan.gateway.name_any())
}

/// Reads a Gateway's proxy readiness and addresses from the caches.
fn observe(stores: &Stores, key: &GatewayKey) -> Runtime {
    let name = resource_name(&key.1);
    let programmed = stores
        .deployments
        .get(&ObjectRef::new(&name).within(&key.0))
        .and_then(|d| d.status.as_ref()?.available_replicas)
        .is_some_and(|ready| ready > 0);

    let mut addresses = Vec::new();
    if let Some(service) = stores.services.get(&ObjectRef::new(&name).within(&key.0)) {
        let ingress =
            service.status.as_ref().and_then(|s| s.load_balancer.as_ref()?.ingress.clone()).unwrap_or_default();
        for entry in ingress {
            if let Some(ip) = entry.ip {
                addresses.push(("IPAddress".to_string(), ip));
            } else if let Some(hostname) = entry.hostname {
                addresses.push(("Hostname".to_string(), hostname));
            }
        }
        if addresses.is_empty() {
            let cluster_ip = service.spec.as_ref().and_then(|s| s.cluster_ip.clone());
            addresses.extend(cluster_ip.filter(|ip| ip != "None").map(|ip| ("IPAddress".to_string(), ip)));
        }
    }
    Runtime { programmed, addresses, rejected: None }
}

impl Stores {
    async fn wait_until_ready(&self) -> anyhow::Result<()> {
        let all = async {
            self.classes.wait_until_ready().await?;
            self.gateways.wait_until_ready().await?;
            self.listener_sets.wait_until_ready().await?;
            self.routes.wait_until_ready().await?;
            self.services.wait_until_ready().await?;
            self.slices.wait_until_ready().await?;
            self.secrets.wait_until_ready().await?;
            self.grants.wait_until_ready().await?;
            self.namespaces.wait_until_ready().await?;
            self.parameters.wait_until_ready().await?;
            self.autoscalers.wait_until_ready().await?;
            self.deployments.wait_until_ready().await
        };
        tokio::time::timeout(Duration::from_secs(60), all)
            .await
            .context("caches did not fill within 60s; are the Gateway API CRDs and the Windgap CRD installed?")?
    }
}

/// The names a proxy may call the controller by.
fn certificate_names(host: &str) -> Vec<String> {
    let mut names = vec![host.to_string()];
    if host.ends_with(".svc") {
        names.push(format!("{host}.cluster.local"));
    }
    names
}

/// Accepts connections and hands on those that finish a TLS handshake.
fn tls_connections(
    listener: TcpListener,
    config: rustls::ServerConfig,
) -> ReceiverStream<std::io::Result<tokio_rustls::server::TlsStream<TcpStream>>> {
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let (ready, connections) = mpsc::channel(64);
    tokio::spawn(async move {
        loop {
            let (socket, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    tracing::warn!(%error, "accepting a config connection failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let _ = socket.set_nodelay(true);
            let (acceptor, ready) = (acceptor.clone(), ready.clone());
            // A slow or silent client holds only its own task.
            tokio::spawn(async move {
                match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(socket)).await {
                    Ok(Ok(stream)) => drop(ready.send(Ok(stream)).await),
                    Ok(Err(error)) => tracing::debug!(%peer, %error, "TLS handshake on the config port failed"),
                    Err(_) => tracing::debug!(%peer, "TLS handshake on the config port timed out"),
                }
            });
        }
    });
    ReceiverStream::new(connections)
}

/// What `kubectl apply` keeps of an object in the object itself.
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// Keeps a cache of a resource type and notes every event in `seen`. The
/// cache holds the objects without the parts nothing here reads, which can
/// be most of an object.
fn watch<K>(api: Api<K>, config: watcher::Config, seen: &Arc<Seen>, note: Note<K>) -> Store<K>
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
    K::DynamicType: Default + Eq + Hash + Clone + Send + Sync,
{
    let (store, writer) = reflector::store();
    let seen = seen.clone();
    tokio::spawn(async move {
        let objects = watcher(api, config).default_backoff().modify(|object: &mut K| {
            object.managed_fields_mut().clear();
            object.annotations_mut().remove(LAST_APPLIED);
        });
        let stream = reflector::reflector(writer, objects);
        futures::pin_mut!(stream);
        while let Some(event) = stream.next().await {
            match event {
                Ok(watcher::Event::Apply(object) | watcher::Event::Delete(object)) => {
                    seen.note(|changes| note(changes, &object));
                }
                // A list anew: what went away in the meantime is in no event.
                Ok(_) => seen.note(|changes| changes.everything = true),
                Err(error) => tracing::warn!(kind = std::any::type_name::<K>(), %error, "watch failed, retrying"),
            }
        }
    });
    store
}

async fn shutdown_signal() {
    let mut terminate =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    tracing::info!("shutting down");
}
