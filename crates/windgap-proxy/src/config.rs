use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint};
use windgap_core::{RoutingTable, Snapshot};
use windgap_proto::Update;
use windgap_proto::v1alpha1::SubscribeRequest;
use windgap_proto::v1alpha1::config_discovery_client::ConfigDiscoveryClient;

use crate::drain::Lifecycle;
use crate::tls::CertStore;

const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// Keeps the routing table and the certificates in step with the controller.
/// A patch changes only the part of the table its routes are in.
///
/// A snapshot that fails validation is dropped and the last good table stays.
/// While the controller is unreachable the proxy keeps serving what it has.
pub struct Subscriber {
    controller: Controller,
    request: SubscribeRequest,
    table: Arc<ArcSwap<RoutingTable>>,
    certs: Arc<ArcSwap<CertStore>>,
    lifecycle: Arc<Lifecycle>,
}

/// How to reach the controller and prove which Gateway this proxy is of.
pub struct Controller {
    pub endpoint: String,
    /// PEM of the CA behind the controller's certificate, for an https endpoint.
    pub ca: Option<String>,
    /// File with this pod's service account token for the controller.
    pub token_file: Option<PathBuf>,
}

impl Subscriber {
    pub fn new(
        controller: Controller,
        request: SubscribeRequest,
        table: Arc<ArcSwap<RoutingTable>>,
        certs: Arc<ArcSwap<CertStore>>,
        lifecycle: Arc<Lifecycle>,
    ) -> Self {
        Self { controller, request, table, certs, lifecycle }
    }

    async fn follow(&self) -> anyhow::Result<()> {
        let mut endpoint = Endpoint::from_shared(self.controller.endpoint.clone())?
            .connect_timeout(Duration::from_secs(5))
            .http2_keep_alive_interval(Duration::from_secs(10))
            .keep_alive_timeout(Duration::from_secs(20))
            .keep_alive_while_idle(true);
        if let Some(ca) = &self.controller.ca {
            // Only this CA: no public one can stand in for the controller.
            endpoint = endpoint.tls_config(ClientTlsConfig::new().ca_certificate(Certificate::from_pem(ca)))?;
        }
        let channel = endpoint.connect().await?;

        let mut request = Request::new(self.request.clone());
        if let Some(path) = &self.controller.token_file {
            // Read on every attempt: the kubelet renews the file.
            let token = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
            let mut value: MetadataValue<_> = format!("Bearer {}", token.trim()).parse().context("the token")?;
            value.set_sensitive(true);
            request.metadata_mut().insert("authorization", value);
        }
        let mut stream = ConfigDiscoveryClient::new(channel).subscribe(request).await?.into_inner();
        tracing::info!(controller = %self.controller.endpoint, "subscribed");

        // What this stream has sent so far: the base of the next patch.
        let mut current: Option<Snapshot> = None;
        while let Some(wire) = stream.message().await? {
            let update = match Update::try_from(wire) {
                Ok(update) => update,
                Err(error) => {
                    tracing::warn!(%error, "rejected snapshot, keeping the last one");
                    current = None;
                    continue;
                }
            };
            let (table, patched, listeners_changed) = match update {
                Update::Whole(snapshot) => {
                    current = Some(snapshot);
                    (None, false, true)
                }
                // A patch that does not fit ends the stream. The next one
                // starts with a whole snapshot.
                Update::Patch(patch) => {
                    let snapshot = current.as_mut().context("a patch came before a snapshot it could change")?;
                    // From the snapshot as it is before the patch changes it.
                    let table = self.table.load().patched(snapshot, &patch);
                    patch.apply_to(snapshot)?;
                    (table, true, !patch.remove.is_empty() || !patch.put.is_empty())
                }
            };
            let Some(snapshot) = &current else { continue };
            let table = table.unwrap_or_else(|| RoutingTable::compile(snapshot));
            if listeners_changed {
                // Certificates first, so a new TLS listener never routes before it can answer.
                self.certs.store(Arc::new(CertStore::build(snapshot, &self.certs.load())));
            }
            self.table.store(Arc::new(table));
            self.lifecycle.set_configured();
            let routes: usize = snapshot.listeners.iter().map(|l| l.routes.len()).sum();
            let certificates = self.certs.load().len();
            tracing::info!(version = %snapshot.version, routes, certificates, patched, "applied snapshot");
        }
        // The controller ends a stream at a set age. Not an error.
        Ok(())
    }
}

#[async_trait]
impl BackgroundService for Subscriber {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut backoff = MIN_BACKOFF;
        loop {
            let started = Instant::now();
            tokio::select! {
                _ = shutdown.changed() => return,
                result = self.follow() => match result {
                    Ok(()) => tracing::info!("the controller closed the config stream, subscribing again"),
                    Err(error) => {
                        tracing::warn!(error = format!("{error:#}"), "config stream ended, retrying in {backoff:?}");
                    }
                }
            }
            if started.elapsed() > MAX_BACKOFF {
                backoff = MIN_BACKOFF;
            }
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::sync::mpsc;
    use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
    use tonic::transport::Server;
    use tonic::{Response, Status};
    use windgap_proto::v1alpha1 as pb;
    use windgap_proto::v1alpha1::config_discovery_server::{ConfigDiscovery, ConfigDiscoveryServer};

    use super::*;

    type Snapshots = mpsc::Receiver<Result<pb::Snapshot, Status>>;

    /// A controller that sends what the test gives it, on one stream.
    struct Fake {
        snapshots: Arc<Mutex<Option<Snapshots>>>,
        /// The token and the Gateway of every subscription.
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    #[tonic::async_trait]
    impl ConfigDiscovery for Fake {
        type SubscribeStream = ReceiverStream<Result<pb::Snapshot, Status>>;

        async fn subscribe(
            &self,
            request: Request<pb::SubscribeRequest>,
        ) -> Result<Response<Self::SubscribeStream>, Status> {
            let token = request.metadata().get("authorization").and_then(|value| value.to_str().ok());
            let gateway = format!("{}/{}", request.get_ref().gateway_namespace, request.get_ref().gateway_name);
            self.seen.lock().unwrap().push((token.unwrap_or_default().to_string(), gateway));
            let snapshots = self.snapshots.lock().unwrap().take().ok_or_else(|| Status::unavailable("one stream"))?;
            Ok(Response::new(ReceiverStream::new(snapshots)))
        }
    }

    fn wire(version: &str, port: u32) -> pb::Snapshot {
        let listener = pb::Listener { name: "http".into(), port, ..Default::default() };
        pb::Snapshot { version: version.into(), listeners: vec![listener], patch: None }
    }

    async fn version(table: &ArcSwap<RoutingTable>, wanted: &str) {
        let started = Instant::now();
        while table.load().version() != wanted {
            assert!(started.elapsed() < Duration::from_secs(10), "the table never reached {wanted}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn snapshots_from_the_controller_replace_the_table() {
        let (send, snapshots) = mpsc::channel(4);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let again = Arc::new(Mutex::new(Some(snapshots)));
        let fake = Fake { snapshots: again.clone(), seen: seen.clone() };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(
            Server::builder()
                .add_service(ConfigDiscoveryServer::new(fake))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );

        let token_file = std::env::temp_dir().join(format!("windgap-test-token-{}", std::process::id()));
        std::fs::write(&token_file, "the-token\n").unwrap();
        let table = Arc::new(ArcSwap::from_pointee(RoutingTable::default()));
        let lifecycle = Arc::new(Lifecycle::default());
        let subscriber = |token_file: PathBuf| {
            Subscriber::new(
                Controller { endpoint: endpoint.clone(), ca: None, token_file: Some(token_file) },
                SubscribeRequest {
                    gateway_namespace: "default".into(),
                    gateway_name: "edge".into(),
                    node: "test".into(),
                    patches: true,
                },
                table.clone(),
                Arc::new(ArcSwap::from_pointee(CertStore::default())),
                lifecycle.clone(),
            )
        };
        let proxy = subscriber(token_file.clone());
        let following = tokio::spawn(async move { proxy.follow().await });

        assert!(!lifecycle.is_configured());
        send.send(Ok(wire("v1", 80))).await.unwrap();
        version(&table, "v1").await;
        assert!(lifecycle.is_configured());
        assert_eq!(*seen.lock().unwrap(), [("Bearer the-token".to_string(), "default/edge".to_string())]);

        // A snapshot the proxy cannot use: the last good table stays.
        send.send(Ok(wire("bad", 70_000))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(table.load().version(), "v1");
        send.send(Ok(wire("v2", 80))).await.unwrap();
        version(&table, "v2").await;

        // A patch changes the table the proxy has.
        let v2 = Snapshot::try_from(wire("v2", 80)).unwrap();
        let mut v3 = Snapshot { version: "v3".into(), ..v2.clone() };
        v3.listeners[0].routes.push(Arc::new(windgap_core::Route {
            name: "default/new/0".into(),
            hostnames: vec!["new.test".into()],
            matches: vec![windgap_core::RouteMatch {
                path: windgap_core::PathMatch::Prefix("/".into()),
                method: None,
                headers: vec![],
            }],
            request_headers: Default::default(),
            response_headers: Default::default(),
            redirect: None,
            backends: vec![],
            timeouts: Default::default(),
            retry: None,
        }));
        let patch = windgap_core::Patch::between(&v2, &v3).unwrap();
        send.send(Ok(pb::Snapshot::from(&patch))).await.unwrap();
        version(&table, "v3").await;
        let (method, headers) = (http::Method::GET, http::HeaderMap::new());
        let request = windgap_core::RequestView { host: "new.test", method: &method, path: "/", headers: &headers };
        assert_eq!(table.load().find(80, &request).map(|route| route.name().to_string()), Some("default/new/0".into()));

        // A patch for a snapshot the proxy does not have ends the stream,
        // and the table stays.
        send.send(Ok(pb::Snapshot::from(&patch))).await.unwrap();
        assert!(following.await.unwrap().is_err());
        assert_eq!(table.load().version(), "v3");

        // The controller ends the stream: not an error.
        let (send, snapshots) = mpsc::channel(4);
        *again.lock().unwrap() = Some(snapshots);
        let proxy = subscriber(token_file.clone());
        let following = tokio::spawn(async move { proxy.follow().await });
        send.send(Ok(wire("v4", 80))).await.unwrap();
        version(&table, "v4").await;
        drop(send);
        assert!(following.await.unwrap().is_ok());

        // Without its token the proxy does not subscribe.
        std::fs::remove_file(&token_file).unwrap();
        assert!(subscriber(token_file).follow().await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}
