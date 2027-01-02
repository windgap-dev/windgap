//! The cluster under test: the gateways in it and the objects the tests make.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject, GroupVersionKind, ListParams, Patch, PatchParams};
use serde_json::{Value, json};

use crate::Common;
use crate::report::note;

/// Namespace of the backend and of the routes of most tests.
pub const NAMESPACE: &str = "bench";
/// Label that names the test an object belongs to.
pub const TEST_LABEL: &str = "bench.windgap.dev/test";
pub const GATEWAY_API: &str = "gateway.networking.k8s.io/v1";
const GATEWAY_NAME_LABEL: &str = "gateway.networking.k8s.io/gateway-name";
const FIELD_MANAGER: &str = "windgap-bench";

/// An implementation and where `install.sh` puts it.
pub struct Target {
    /// Name of the implementation and of its Gateway.
    pub name: &'static str,
    /// Namespace of its Gateway.
    pub namespace: &'static str,
    /// Namespace of its controller. None when controller and proxy are one.
    pub control: Option<&'static str>,
    /// Namespace of its proxy.
    pub data: &'static str,
}

pub const TARGETS: &[Target] = &[
    Target {
        name: "agentgateway",
        namespace: "agentgateway",
        control: Some("agentgateway-system"),
        data: "agentgateway",
    },
    Target { name: "envoy-gateway", namespace: "envoy", control: Some("envoy-gateway-system"), data: "envoy" },
    Target { name: "istio", namespace: "istio", control: Some("istio-system"), data: "istio" },
    Target { name: "kgateway", namespace: "kgateway", control: Some("kgateway-system"), data: "kgateway" },
    Target { name: "nginx", namespace: "nginx", control: Some("nginx-system"), data: "nginx" },
    Target { name: "traefik", namespace: "traefik", control: None, data: "traefik-system" },
    Target { name: "windgap", namespace: "windgap", control: Some("windgap-system"), data: "windgap" },
];

/// A Gateway under test and the address it serves on.
#[derive(Clone)]
pub struct Gateway {
    pub target: &'static Target,
    pub address: String,
}

impl Gateway {
    pub fn name(&self) -> &'static str {
        self.target.name
    }
}

pub struct Cluster {
    pub client: Client,
}

impl Cluster {
    pub async fn connect() -> Result<Self> {
        Ok(Self { client: Client::try_default().await.context("connecting to Kubernetes")? })
    }

    pub fn api(&self, api_version: &str, kind: &str, namespace: Option<&str>) -> Api<DynamicObject> {
        let (group, version) = api_version.rsplit_once('/').unwrap_or(("", api_version));
        let resource = ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind));
        match namespace {
            Some(namespace) => Api::namespaced_with(self.client.clone(), namespace, &resource),
            None => Api::all_with(self.client.clone(), &resource),
        }
    }

    /// Creates the object or makes it what the manifest says.
    pub async fn apply(&self, manifest: &Value) -> Result<()> {
        let text = |pointer: &str| manifest.pointer(pointer).and_then(Value::as_str);
        let (Some(api_version), Some(kind), Some(name)) = (text("/apiVersion"), text("/kind"), text("/metadata/name"))
        else {
            bail!("a manifest needs apiVersion, kind and metadata.name");
        };
        self.api(api_version, kind, text("/metadata/namespace"))
            .patch(name, &PatchParams::apply(FIELD_MANAGER).force(), &Patch::Apply(manifest))
            .await
            .with_context(|| format!("applying {kind} {name}"))?;
        Ok(())
    }

    pub async fn delete(&self, api_version: &str, kind: &str, namespace: Option<&str>, name: &str) -> Result<()> {
        match self.api(api_version, kind, namespace).delete(name, &DeleteParams::default()).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
            Err(error) => Err(error).with_context(|| format!("deleting {kind} {name}")),
        }
    }

    /// Deletes the routes of a test in the benchmark namespace.
    pub async fn delete_routes(&self, test: &str) -> Result<()> {
        let selected = ListParams::default().labels(&format!("{TEST_LABEL}={test}"));
        self.api(GATEWAY_API, "HTTPRoute", Some(NAMESPACE))
            .delete_collection(&DeleteParams::default(), &selected)
            .await
            .context("deleting routes")?;
        Ok(())
    }

    pub async fn namespace(&self, name: &str, test: &str) -> Result<()> {
        let labels = json!({TEST_LABEL: test});
        self.apply(&json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name, "labels": labels}}))
            .await
    }

    /// The Gateways to test: the ones asked for, or all that are installed.
    pub async fn gateways(&self, common: &Common) -> Result<Vec<Gateway>> {
        let wanted: Vec<&str> = common.gateways.iter().map(String::as_str).filter(|name| !name.is_empty()).collect();
        if let Some(unknown) = wanted.iter().find(|name| !TARGETS.iter().any(|target| target.name == **name)) {
            bail!("unknown gateway {unknown}");
        }
        let mut gateways = Vec::new();
        for target in TARGETS.iter().filter(|target| wanted.is_empty() || wanted.contains(&target.name)) {
            let Some(gateway) = self.api(GATEWAY_API, "Gateway", Some(target.namespace)).get_opt(target.name).await?
            else {
                if wanted.is_empty() {
                    continue;
                }
                bail!("gateway {} is not installed", target.name);
            };
            let address = gateway.data.pointer("/status/addresses/0/value").and_then(Value::as_str);
            let address = address.ok_or_else(|| anyhow!("gateway {} has no address", target.name))?;
            gateways.push(Gateway { target, address: address.to_string() });
        }
        if gateways.is_empty() {
            bail!("no gateway to test");
        }
        note!("gateways: {}", gateways.iter().map(Gateway::name).collect::<Vec<_>>().join(", "));
        Ok(gateways)
    }

    /// Runs the backend as a Deployment with a Service: port 80 and 8080 of
    /// the Service are two ports of the same pods, and port 8082 is a third
    /// that speaks HTTP/2 without TLS. Pods serve for `drain_seconds` after
    /// they are told to stop.
    pub async fn backend(&self, name: &str, replicas: u32, drain_seconds: u32) -> Result<()> {
        self.namespace(NAMESPACE, "backend").await?;
        let image = std::env::var("BENCH_IMAGE").unwrap_or_else(|_| "windgap-bench:0.0.1".to_string());
        let labels = json!({"app": name});
        let stop =
            if drain_seconds > 0 { json!({"preStop": {"sleep": {"seconds": drain_seconds}}}) } else { json!({}) };
        self.apply(&json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": name, "namespace": NAMESPACE},
            "spec": {
                "replicas": replicas,
                "selector": {"matchLabels": labels},
                "strategy": {"rollingUpdate": {"maxUnavailable": 0, "maxSurge": 1}},
                "template": {
                    "metadata": {"labels": labels},
                    "spec": {
                        "terminationGracePeriodSeconds": drain_seconds + 30,
                        "containers": [{
                            "name": "backend",
                            "image": image,
                            "imagePullPolicy": "IfNotPresent",
                            "args": ["serve", "--port=8080", "--port=8081", "--h2c-port=8082"],
                            "readinessProbe": {"httpGet": {"path": "/", "port": 8081}, "periodSeconds": 1},
                            "lifecycle": stop,
                            "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}},
                        }],
                    },
                },
            },
        }))
        .await?;
        self.apply(&json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": name, "namespace": NAMESPACE},
            "spec": {
                "selector": labels,
                "ports": [
                    {"name": "http", "port": 80, "targetPort": 8080},
                    {"name": "http-alt", "port": 8080, "targetPort": 8081},
                    {"name": "h2c", "port": 8082, "targetPort": 8082, "appProtocol": "kubernetes.io/h2c"},
                ],
            },
        }))
        .await?;
        self.rolled_out(NAMESPACE, name, Duration::from_secs(180)).await
    }

    /// Addresses of the pods of a backend.
    pub async fn backend_addresses(&self, name: &str) -> Result<Vec<String>> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), NAMESPACE);
        let pods = pods.list(&ListParams::default().labels(&format!("app={name}"))).await?;
        let addresses: Vec<String> =
            pods.items.into_iter().filter_map(|pod| pod.status.and_then(|status| status.pod_ip)).collect();
        if addresses.is_empty() {
            bail!("backend {name} has no pods");
        }
        Ok(addresses)
    }

    /// The Deployment of a Gateway's proxy.
    pub async fn proxy_deployment(&self, gateway: &Gateway) -> Result<String> {
        // Traefik runs one Deployment for all its Gateways.
        if gateway.target.control.is_none() {
            return Ok(gateway.target.name.to_string());
        }
        let deployments = Api::<Deployment>::namespaced(self.client.clone(), gateway.target.data);
        let selected = ListParams::default().labels(&format!("{GATEWAY_NAME_LABEL}={}", gateway.target.name));
        let found = deployments.list(&selected).await?.items.into_iter().next();
        found
            .and_then(|deployment| deployment.metadata.name)
            .ok_or_else(|| anyhow!("{} has no proxy Deployment", gateway.name()))
    }

    /// Starts a rolling restart, as `kubectl rollout restart` does.
    pub async fn restart(&self, namespace: &str, name: &str) -> Result<()> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis().to_string();
        let patch =
            json!({"spec": {"template": {"metadata": {"annotations": {"bench.windgap.dev/restarted": stamp}}}}});
        let deployments = Api::<Deployment>::namespaced(self.client.clone(), namespace);
        deployments.patch(name, &PatchParams::default(), &Patch::Merge(patch)).await?;
        Ok(())
    }

    /// Waits until every pod of the Deployment is of its latest template and
    /// ready, and the pods it replaced are gone.
    pub async fn rolled_out(&self, namespace: &str, name: &str, limit: Duration) -> Result<()> {
        let deployments = Api::<Deployment>::namespaced(self.client.clone(), namespace);
        let pods = Api::<Pod>::namespaced(self.client.clone(), namespace);
        let started = Instant::now();
        loop {
            let deployment = deployments.get(name).await?;
            let wanted = deployment.spec.replicas.unwrap_or(1);
            let status = deployment.status.clone().unwrap_or_default();
            let count = |value: Option<i32>| value.unwrap_or(0);
            let current = status.observed_generation >= deployment.metadata.generation
                && count(status.updated_replicas) == wanted
                && count(status.available_replicas) == wanted
                && count(status.replicas) == wanted;
            if current {
                let selector = deployment.spec.selector.match_labels.unwrap_or_default();
                let selector: Vec<String> = selector.iter().map(|(key, value)| format!("{key}={value}")).collect();
                let live = pods.list(&ListParams::default().labels(&selector.join(","))).await?;
                if live.items.len() as i32 == wanted {
                    return Ok(());
                }
            }
            if started.elapsed() > limit {
                bail!("deployment {namespace}/{name} did not finish its rollout in {limit:?}");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

/// An HTTPRoute of a test, attached to the given Gateways.
pub fn route(
    namespace: &str,
    name: &str,
    test: &str,
    hostnames: &[String],
    gateways: &[Gateway],
    rules: Value,
) -> Value {
    let parents: Vec<Value> = gateways
        .iter()
        .map(|gateway| json!({"name": gateway.target.name, "namespace": gateway.target.namespace}))
        .collect();
    json!({
        "apiVersion": GATEWAY_API,
        "kind": "HTTPRoute",
        "metadata": {"name": name, "namespace": namespace, "labels": {TEST_LABEL: test}},
        "spec": {"parentRefs": parents, "hostnames": hostnames, "rules": rules},
    })
}

/// Rules that send everything to one Service port.
pub fn to(service: &str, port: u16) -> Value {
    json!([{"backendRefs": [{"name": service, "port": port}]}])
}
