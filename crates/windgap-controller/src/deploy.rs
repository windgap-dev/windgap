//! Runs each Gateway's proxies: a ServiceAccount, a Deployment, a Service, a
//! PodDisruptionBudget and, with autoscaling, a HorizontalPodAutoscaler.
//!
//! Pingora binds listeners at startup, so a change of listener ports changes
//! the Deployment's arguments and rolls the proxies.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;
use k8s_openapi::api::core::v1::{Service, ServiceAccount};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use kube::api::{Api, DeleteParams, Patch, PatchParams};
use kube::core::Status;
use kube::{Client, Resource, ResourceExt};
use serde_json::{Value, json};

use crate::fnv::fnv1a;
use crate::identity::AUDIENCE;
use crate::parameters::{Directives, Scaling, Settings, merge};
use crate::streamtls::StreamTls;
use crate::translate::{GatewayPlan, Port, bind_port};

pub const FIELD_MANAGER: &str = "windgap-controller";
/// Holds a Deployment's replica count while it passes from the controller to
/// an autoscaler, see [`Deployer::hand_over_replicas`].
const SCALE_FIELD_MANAGER: &str = "windgap-controller-scale";
pub const MANAGED_BY_LABEL: &str = "app.kubernetes.io/managed-by";
pub const MANAGED_BY: &str = "windgap";
const GATEWAY_NAME_LABEL: &str = "gateway.networking.k8s.io/gateway-name";
/// Where a proxy serves its probes. No listener can bind it.
pub const ADMIN_PORT: u16 = 9901;
/// Seconds a proxy needs to exit on top of its two shutdown steps.
const EXIT_MARGIN_SECONDS: u64 = 10;
/// Where a proxy finds the token it shows the controller.
const TOKEN_DIRECTORY: &str = "/var/run/secrets/windgap";
/// The kubelet renews the token well before this.
const TOKEN_SECONDS: u32 = 3600;

pub struct Deployer {
    client: Client,
    /// URL the proxies use to reach this controller.
    config_endpoint: String,
    /// The certificate of the config stream. `None` when the stream is plain.
    stream_tls: Option<Arc<StreamTls>>,
    /// Per Gateway, a hash of the resources that last passed a trial apply.
    checked: Mutex<HashMap<(String, String), u64>>,
    /// Per Gateway, what was last applied.
    applied: Mutex<HashMap<(String, String), Applied>>,
}

/// The last apply of a Gateway's resources.
struct Applied {
    /// A hash of what was applied.
    hash: u64,
    /// The generation of the Deployment the apply left.
    generation: Option<i64>,
    /// Why the cluster refused the resources, if it did.
    refused: Option<Status>,
}

impl Applied {
    /// The result of this apply when it still holds: the same resources, and
    /// a Deployment nobody changed since. `None` when it is time to apply.
    fn holds(&self, hash: u64, generation: Option<i64>, autoscaler_as_wanted: bool) -> Option<kube::Result<()>> {
        if self.hash != hash {
            return None;
        }
        if let Some(refused) = &self.refused {
            return Some(Err(kube::Error::Api(Box::new(refused.clone()))));
        }
        // The cache can be behind the apply, never ahead of it.
        let unchanged = generation? <= self.generation?;
        (unchanged && autoscaler_as_wanted).then_some(Ok(()))
    }
}

/// What the cluster has of a Gateway's proxies, from the caches.
pub struct Existing<'a> {
    pub deployment: Option<&'a Deployment>,
    pub autoscaler: bool,
}

/// Name of a Gateway's Deployment and Service. Kept within 63 characters.
pub fn resource_name(gateway_name: &str) -> String {
    const PREFIX: &str = "windgap-";
    // Longest value of a label, and of a Service name.
    const MAX: usize = 63;
    // A dash and eight hex digits.
    const HASH: usize = 9;
    let room = MAX - PREFIX.len();
    if gateway_name.len() <= room {
        format!("{PREFIX}{gateway_name}")
    } else {
        let short = &gateway_name[..gateway_name.floor_char_boundary(room - HASH)];
        format!("{PREFIX}{short}-{:08x}", fnv1a(gateway_name.as_bytes()) as u32)
    }
}

impl Deployer {
    pub fn new(client: Client, config_endpoint: String, stream_tls: Option<Arc<StreamTls>>) -> Self {
        Self { client, config_endpoint, stream_tls, checked: Mutex::default(), applied: Mutex::default() }
    }

    /// Forgets the Gateways that are gone.
    pub fn retain(&self, live: &HashSet<(String, String)>) {
        self.checked.lock().unwrap_or_else(PoisonError::into_inner).retain(|key, _| live.contains(key));
        self.applied.lock().unwrap_or_else(PoisonError::into_inner).retain(|key, _| live.contains(key));
    }

    /// Brings a Gateway's resources to what the plan asks for. Nothing is
    /// sent when the plan is the one applied last and the Deployment is as
    /// that apply left it, unless `force` is set: then every resource is
    /// applied again, which also undoes a change someone else made.
    pub async fn apply(
        &self,
        plan: &GatewayPlan,
        settings: &Settings,
        existing: Existing<'_>,
        force: bool,
    ) -> kube::Result<()> {
        let ports = plan.ports();
        if ports.is_empty() {
            // Nothing to listen on. An existing Deployment is left as it is.
            return Ok(());
        }
        let namespace = plan.gateway.namespace().unwrap_or_default();
        let name = resource_name(&plan.gateway.name_any());

        let controller = match &self.stream_tls {
            // The caller waits for the certificate before it applies anything.
            Some(tls) => Controller { endpoint: &self.config_endpoint, ca: Some(tls.ca().unwrap_or_default()) },
            None => Controller { endpoint: &self.config_endpoint, ca: None },
        };
        let replicas = match (&settings.scaling, existing.deployment) {
            (Scaling::Fixed(replicas), _) => Some(*replicas),
            (Scaling::Auto { min, .. }, None) => Some(*min),
            (Scaling::External { initial }, None) => Some(*initial),
            (_, Some(_)) => None,
        };
        let autoscaler = autoscaler(plan, settings, &name, &namespace);
        let account = service_account(plan, &name, &namespace);
        let deployment = deployment(&controller, plan, settings, &name, &namespace, &ports, replicas);
        let service = service(plan, settings, &name, &namespace, &ports);
        let budget = disruption_budget(plan, settings, &name, &namespace);

        let key = (namespace.clone(), plan.gateway.name_any());
        let all = json!([account, autoscaler, deployment, service, budget]);
        let hash = fnv1a(all.to_string().as_bytes());
        let generation = existing.deployment.and_then(|deployment| deployment.metadata.generation);
        let autoscaler_as_wanted = existing.autoscaler == autoscaler.is_some();
        let settled = {
            let applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
            applied.get(&key).and_then(|last| last.holds(hash, generation, autoscaler_as_wanted))
        };
        if !force && let Some(result) = settled {
            return result;
        }
        let result =
            self.send(&key, hash, &name, [&account, &deployment, &service, &budget], &autoscaler, existing).await;
        let applied = match &result {
            Ok(generation) => Applied { hash, generation: *generation, refused: None },
            Err(kube::Error::Api(status)) if matches!(status.code, 400 | 422) => {
                Applied { hash, generation: None, refused: Some((**status).clone()) }
            }
            // Any other failure is tried again on the next pass.
            Err(_) => {
                self.applied.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
                return result.map(drop);
            }
        };
        self.applied.lock().unwrap_or_else(PoisonError::into_inner).insert(key, applied);
        result.map(drop)
    }

    /// Applies the resources and returns the generation of the Deployment.
    async fn send(
        &self,
        key: &(String, String),
        hash: u64,
        name: &str,
        [account, deployment, service, budget]: [&Value; 4],
        autoscaler: &Option<Value>,
        existing: Existing<'_>,
    ) -> kube::Result<Option<i64>> {
        let namespace = &key.0;
        let params = PatchParams::apply(FIELD_MANAGER).force();
        let deployments = Api::<Deployment>::namespaced(self.client.clone(), namespace);
        let autoscalers = Api::<HorizontalPodAutoscaler>::namespaced(self.client.clone(), namespace);
        let services = Api::<Service>::namespaced(self.client.clone(), namespace);
        let budgets = Api::<PodDisruptionBudget>::namespaced(self.client.clone(), namespace);
        let accounts = Api::<ServiceAccount>::namespaced(self.client.clone(), namespace);
        let replicas = deployment.pointer("/spec/replicas").filter(|replicas| !replicas.is_null());

        // A trial run of the whole set first, so one refused resource changes none.
        let checked = self.checked.lock().unwrap_or_else(PoisonError::into_inner).get(key).copied();
        if checked != Some(hash) {
            let trial = params.clone().dry_run();
            accounts.patch(name, &trial, &Patch::Apply(account)).await?;
            if let Some(autoscaler) = autoscaler {
                autoscalers.patch(name, &trial, &Patch::Apply(autoscaler)).await?;
            }
            deployments.patch(name, &trial, &Patch::Apply(deployment)).await?;
            services.patch(name, &trial, &Patch::Apply(service)).await?;
            budgets.patch(name, &trial, &Patch::Apply(budget)).await?;
            self.checked.lock().unwrap_or_else(PoisonError::into_inner).insert(key.clone(), hash);
        }

        accounts.patch(name, &params, &Patch::Apply(account)).await?;
        // The autoscaler exists before the controller lets go of the replica count.
        if let Some(autoscaler) = autoscaler {
            autoscalers.patch(name, &params, &Patch::Apply(autoscaler)).await?;
        }
        if let (None, Some(existing)) = (replicas, existing.deployment)
            && owns_replicas(existing)
        {
            self.hand_over_replicas(&deployments, existing, name, namespace).await?;
        }
        let applied = deployments.patch(name, &params, &Patch::Apply(deployment)).await?;
        if existing.autoscaler && autoscaler.is_none() {
            match autoscalers.delete(name, &DeleteParams::default()).await {
                Err(kube::Error::Api(status)) if status.code == 404 => {}
                result => drop(result?),
            }
        }
        services.patch(name, &params, &Patch::Apply(service)).await?;
        budgets.patch(name, &params, &Patch::Apply(budget)).await?;
        tracing::info!(gateway = format!("{}/{}", key.0, key.1), "applied the proxy resources");
        Ok(applied.metadata.generation)
    }

    async fn hand_over_replicas(
        &self,
        deployments: &Api<Deployment>,
        deployment: &Deployment,
        name: &str,
        namespace: &str,
    ) -> kube::Result<()> {
        let replicas = deployment.spec.replicas.unwrap_or(1);
        let hold = json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": name, "namespace": namespace},
            "spec": {"replicas": replicas},
        });
        let params = PatchParams::apply(SCALE_FIELD_MANAGER).force();
        deployments.patch(name, &params, &Patch::Apply(hold)).await?;
        tracing::info!(
            deployment = format!("{namespace}/{name}"),
            replicas,
            "handed the replica count to the autoscaler"
        );
        Ok(())
    }
}

/// Whether the controller's own applies still set the replica count.
fn owns_replicas(deployment: &Deployment) -> bool {
    deployment.metadata.managed_fields.iter().flatten().any(|entry| {
        entry.manager.as_deref() == Some(FIELD_MANAGER)
            && entry.operation.as_deref() == Some("Apply")
            && entry.fields_v1.as_ref().is_some_and(|fields| fields.0["f:spec"].get("f:replicas").is_some())
    })
}

/// Labels or annotations for a generated resource: each layer over the one
/// before it. Null when there are none.
fn combined(layers: &[Option<&BTreeMap<String, String>>]) -> Value {
    let all: BTreeMap<&String, &String> = layers.iter().flatten().flat_map(|layer| layer.iter()).collect();
    if all.is_empty() { Value::Null } else { json!(all) }
}

/// Every generated resource carries the labels and annotations of the
/// Gateway's `spec.infrastructure`.
fn metadata(plan: &GatewayPlan, name: &str, namespace: &str, annotations: Option<&BTreeMap<String, String>>) -> Value {
    let infrastructure = plan.gateway.spec.infrastructure.as_ref();
    json!({
        "name": name,
        "namespace": namespace,
        "labels": combined(&[infrastructure.and_then(|i| i.labels.as_ref())]),
        "annotations": combined(&[annotations, infrastructure.and_then(|i| i.annotations.as_ref())]),
        "ownerReferences": plan.gateway.controller_owner_ref(&()).into_iter().collect::<Vec<_>>(),
    })
}

/// Merges the overlay into a generated resource. The controller's own labels
/// go on last: the selector and the controller's watches depend on them.
fn finish(mut resource: Value, overlay: Option<&Value>, gateway_name: &str) -> Value {
    if let Some(overlay) = overlay {
        merge(&mut resource, overlay.clone(), Directives::Apply);
    }
    for path in ["/metadata", "/spec/template/metadata"] {
        if let Some(metadata) = resource.pointer_mut(path) {
            merge(metadata, json!({"labels": labels(gateway_name)}), Directives::Keep);
        }
    }
    without_nulls(resource)
}

/// How a proxy reaches the controller.
struct Controller<'a> {
    endpoint: &'a str,
    /// PEM of the CA behind the controller's certificate. With it the proxy
    /// also sends its service account token.
    ca: Option<String>,
}

/// The account the proxies of one Gateway run under. Its tokens are how the
/// controller knows them, and it has no rights in the cluster.
fn service_account(plan: &GatewayPlan, name: &str, namespace: &str) -> Value {
    let account = json!({
        "apiVersion": "v1",
        "kind": "ServiceAccount",
        "metadata": metadata(plan, name, namespace, None),
        "automountServiceAccountToken": false,
    });
    finish(account, None, &plan.gateway.name_any())
}

fn deployment(
    controller: &Controller<'_>,
    plan: &GatewayPlan,
    settings: &Settings,
    name: &str,
    namespace: &str,
    ports: &[Port],
    replicas: Option<u32>,
) -> Value {
    let gateway_name = plan.gateway.name_any();
    let args: Vec<String> = ports
        .iter()
        .map(|p| {
            let flag = if p.tls { "--tls-listener" } else { "--listener" };
            format!("{flag}={}={}", p.port, bind_port(p.port))
        })
        .collect();
    let mut container_ports: Vec<Value> = ports
        .iter()
        .map(|p| json!({"name": format!("port-{}", p.port), "containerPort": bind_port(p.port), "protocol": "TCP"}))
        .collect();
    container_ports.push(json!({"name": "admin", "containerPort": ADMIN_PORT, "protocol": "TCP"}));

    let infrastructure = plan.gateway.spec.infrastructure.as_ref();
    let pod_labels = combined(&[settings.pod.labels.as_ref(), infrastructure.and_then(|i| i.labels.as_ref())]);
    let pod_annotations =
        combined(&[settings.pod.annotations.as_ref(), infrastructure.and_then(|i| i.annotations.as_ref())]);

    let seconds = |name: &str, value: u64| json!({"name": name, "value": value.to_string()});
    let mut env = vec![
        json!({"name": "WINDGAP_CONTROLLER", "value": controller.endpoint}),
        json!({"name": "WINDGAP_GATEWAY_NAMESPACE", "value": namespace}),
        json!({"name": "WINDGAP_GATEWAY_NAME", "value": gateway_name}),
        json!({"name": "WINDGAP_NODE", "valueFrom": {"fieldRef": {"apiVersion": "v1", "fieldPath": "metadata.name"}}}),
        seconds("WINDGAP_SHUTDOWN_DELAY_SECONDS", settings.shutdown_delay_seconds),
        seconds("WINDGAP_DRAIN_TIMEOUT_SECONDS", settings.drain_timeout_seconds),
        seconds("WINDGAP_IDLE_TIMEOUT_SECONDS", settings.timeouts.idle),
        seconds("WINDGAP_CLIENT_TIMEOUT_SECONDS", settings.timeouts.client),
        seconds("WINDGAP_BACKEND_CONNECT_TIMEOUT_SECONDS", settings.timeouts.backend_connect),
        seconds("WINDGAP_BACKEND_TIMEOUT_SECONDS", settings.timeouts.backend),
        json!({"name": "WINDGAP_ACCESS_LOG", "value": settings.access_log.to_string()}),
        json!({"name": "WINDGAP_READ_BUFFER_BYTES", "value": settings.read_buffer_bytes.to_string()}),
        json!({"name": "WINDGAP_MAX_REQUEST_BODY_BYTES", "value": settings.limits.request_body_bytes.to_string()}),
        json!({"name": "WINDGAP_MAX_REQUEST_HEADER_BYTES", "value": settings.limits.request_header_bytes.to_string()}),
        json!({"name": "WINDGAP_MAX_CONNECTIONS", "value": settings.limits.connections.to_string()}),
    ];
    let (mut volumes, mut mounts) = (Value::Null, Value::Null);
    if let Some(ca) = &controller.ca {
        env.push(json!({"name": "WINDGAP_CONTROLLER_CA", "value": ca}));
        env.push(json!({"name": "WINDGAP_TOKEN_FILE", "value": format!("{TOKEN_DIRECTORY}/token")}));
        // A token for the controller only. The API server refuses it.
        let token = json!({"audience": AUDIENCE, "expirationSeconds": TOKEN_SECONDS, "path": "token"});
        volumes = json!([{"name": "config-token", "projected": {"sources": [{"serviceAccountToken": token}]}}]);
        mounts = json!([{"name": "config-token", "mountPath": TOKEN_DIRECTORY, "readOnly": true}]);
    }

    let deployment = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": metadata(plan, name, namespace, None),
        "spec": {
            // Left out when an autoscaler owns the count.
            "replicas": replicas,
            // A new proxy is ready before an old one goes.
            "strategy": {"type": "RollingUpdate", "rollingUpdate": {"maxUnavailable": 0, "maxSurge": "25%"}},
            "selector": {"matchLabels": selector(&gateway_name)},
            "template": {
                "metadata": {"labels": pod_labels, "annotations": pod_annotations},
                "spec": {
                    "serviceAccountName": name,
                    // The proxy never calls the API server.
                    "automountServiceAccountToken": false,
                    "securityContext": {"seccompProfile": {"type": "RuntimeDefault"}},
                    "terminationGracePeriodSeconds":
                        settings.shutdown_delay_seconds + settings.drain_timeout_seconds + EXIT_MARGIN_SECONDS,
                    // Replicas on different nodes and zones where the cluster has them.
                    "topologySpreadConstraints": [
                        spread("kubernetes.io/hostname", &gateway_name),
                        spread("topology.kubernetes.io/zone", &gateway_name),
                    ],
                    "nodeSelector": settings.pod.node_selector,
                    "tolerations": settings.pod.tolerations,
                    "priorityClassName": settings.pod.priority_class_name,
                    "volumes": volumes,
                    "containers": [{
                        "name": "proxy",
                        "image": settings.image,
                        "args": args,
                        "env": env,
                        "ports": container_ports,
                        "volumeMounts": mounts,
                        "resources": settings.resources,
                        "readinessProbe": {"httpGet": {"path": "/readyz", "port": "admin"}, "periodSeconds": 2},
                        "livenessProbe": {"httpGet": {"path": "/healthz", "port": "admin"}},
                        "securityContext": {
                            "allowPrivilegeEscalation": false,
                            "readOnlyRootFilesystem": true,
                            "runAsNonRoot": true,
                            "capabilities": {"drop": ["ALL"]},
                        },
                    }],
                },
            },
        },
    });
    finish(deployment, settings.overlays.deployment.as_ref(), &gateway_name)
}

fn service(plan: &GatewayPlan, settings: &Settings, name: &str, namespace: &str, ports: &[Port]) -> Value {
    let service_ports: Vec<Value> = ports
        .iter()
        .map(|p| {
            let name = format!("port-{}", p.port);
            json!({"name": name, "port": p.port, "targetPort": bind_port(p.port), "protocol": "TCP"})
        })
        .collect();
    let service = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": metadata(plan, name, namespace, settings.service.annotations.as_ref()),
        "spec": {
            "type": settings.service.type_.as_deref().unwrap_or("LoadBalancer"),
            "externalTrafficPolicy": settings.service.external_traffic_policy,
            "loadBalancerClass": settings.service.load_balancer_class,
            "selector": selector(&plan.gateway.name_any()),
            "ports": service_ports,
        },
    });
    finish(service, settings.overlays.service.as_ref(), &plan.gateway.name_any())
}

/// The HorizontalPodAutoscaler of a Gateway that scales itself.
fn autoscaler(plan: &GatewayPlan, settings: &Settings, name: &str, namespace: &str) -> Option<Value> {
    let Scaling::Auto { min, max, cpu, memory, behavior } = &settings.scaling else { return None };
    let metrics: Vec<Value> = [("cpu", cpu), ("memory", memory)]
        .into_iter()
        .filter_map(|(resource, target)| {
            let target = json!({"type": "Utilization", "averageUtilization": (*target)?});
            Some(json!({"type": "Resource", "resource": {"name": resource, "target": target}}))
        })
        .collect();
    let autoscaler = json!({
        "apiVersion": "autoscaling/v2",
        "kind": "HorizontalPodAutoscaler",
        "metadata": metadata(plan, name, namespace, None),
        "spec": {
            "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": name},
            "minReplicas": min,
            "maxReplicas": max,
            "metrics": metrics,
            "behavior": behavior,
        },
    });
    Some(finish(autoscaler, settings.overlays.horizontal_pod_autoscaler.as_ref(), &plan.gateway.name_any()))
}

/// Node drains and upgrades take one proxy of a Gateway at a time.
fn disruption_budget(plan: &GatewayPlan, settings: &Settings, name: &str, namespace: &str) -> Value {
    let budget = json!({
        "apiVersion": "policy/v1",
        "kind": "PodDisruptionBudget",
        "metadata": metadata(plan, name, namespace, None),
        "spec": {
            "maxUnavailable": 1,
            "selector": {"matchLabels": selector(&plan.gateway.name_any())},
        },
    });
    finish(budget, settings.overlays.pod_disruption_budget.as_ref(), &plan.gateway.name_any())
}

/// Drops unset optional fields, so an apply does not claim them.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            Value::Object(map.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, without_nulls(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
        other => other,
    }
}

/// A soft rule: replicas spread when they can and still schedule when they cannot.
fn spread(topology_key: &str, gateway_name: &str) -> Value {
    json!({
        "maxSkew": 1,
        "topologyKey": topology_key,
        "whenUnsatisfiable": "ScheduleAnyway",
        "labelSelector": {"matchLabels": selector(gateway_name)},
    })
}

fn selector(gateway_name: &str) -> Value {
    json!({"app.kubernetes.io/name": "windgap-proxy", GATEWAY_NAME_LABEL: gateway_name})
}

pub(crate) fn labels(gateway_name: &str) -> Value {
    json!({"app.kubernetes.io/name": "windgap-proxy", MANAGED_BY_LABEL: MANAGED_BY, GATEWAY_NAME_LABEL: gateway_name})
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::parameters::{WindgapParametersSpec, resolve};

    fn plan() -> GatewayPlan {
        let gateway = json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
            "metadata": {"name": "edge", "namespace": "default", "uid": "1"},
            "spec": {"gatewayClassName": "windgap", "listeners": []},
        });
        let unused = Err(crate::translate::Reason { reason: "Unused", message: String::new() });
        GatewayPlan::new(Arc::new(serde_json::from_value(gateway).unwrap()), unused, Vec::new(), Vec::new())
    }

    const PLAIN: Controller<'static> = Controller { endpoint: "http://controller", ca: None };

    fn settings(value: Value) -> Settings {
        let spec: WindgapParametersSpec = serde_json::from_value(value).unwrap();
        resolve(&[&spec]).unwrap()
    }

    #[test]
    fn resource_names_fit_in_a_label() {
        assert_eq!(resource_name("edge"), "windgap-edge");
        let long = resource_name(&"x".repeat(200));
        assert_eq!(long.len(), 63);
        assert_ne!(long, resource_name(&"x".repeat(201)));
    }

    #[test]
    fn settings_reach_the_deployment_and_the_service() {
        let settings = settings(json!({
            "image": "proxy:1",
            "resources": {"requests": {"cpu": "100m"}},
            "shutdown": {"delaySeconds": 10, "drainTimeoutSeconds": 30},
            "pod": {"labels": {"team": "edge", "app.kubernetes.io/name": "mine"}, "nodeSelector": {"pool": "edge"}},
            "service": {"type": "NodePort", "annotations": {"lb": "internal"}},
        }));
        let ports = [Port { port: 80, tls: false }];
        let deployment = deployment(&PLAIN, &plan(), &settings, "windgap-edge", "default", &ports, Some(3));
        let pod = &deployment["spec"]["template"];
        assert_eq!(deployment["spec"]["replicas"], 3);
        assert_eq!(pod["spec"]["terminationGracePeriodSeconds"], 50);
        assert_eq!(pod["spec"]["nodeSelector"]["pool"], "edge");
        assert_eq!(pod["spec"]["containers"][0]["resources"]["requests"]["cpu"], "100m");
        assert_eq!(pod["metadata"]["labels"]["team"], "edge");
        assert_eq!(pod["metadata"]["labels"]["app.kubernetes.io/name"], "windgap-proxy");
        // Unset fields are absent, not null.
        assert!(pod["spec"].get("tolerations").is_none());
        let env = |deployment: &Value, name: &str| {
            let env = deployment["spec"]["template"]["spec"]["containers"][0]["env"].as_array().unwrap().clone();
            env.into_iter().find(|entry| entry["name"] == name).map(|entry| entry["value"].clone())
        };
        assert_eq!(env(&deployment, "WINDGAP_ACCESS_LOG"), Some(json!("true")));
        let quiet = self::settings(json!({"image": "proxy:1", "accessLog": {"enabled": false}}));
        let quiet = self::deployment(&PLAIN, &plan(), &quiet, "windgap-edge", "default", &ports, Some(3));
        assert_eq!(env(&quiet, "WINDGAP_ACCESS_LOG"), Some(json!("false")));
        assert_eq!(env(&deployment, "WINDGAP_READ_BUFFER_BYTES"), Some(json!("16384")));
        let large = self::settings(json!({"image": "proxy:1", "connection": {"readBufferBytes": 65536}}));
        let large = self::deployment(&PLAIN, &plan(), &large, "windgap-edge", "default", &ports, Some(3));
        assert_eq!(env(&large, "WINDGAP_READ_BUFFER_BYTES"), Some(json!("65536")));
        let limits = ["WINDGAP_MAX_REQUEST_BODY_BYTES", "WINDGAP_MAX_REQUEST_HEADER_BYTES", "WINDGAP_MAX_CONNECTIONS"];
        for name in limits {
            assert_eq!(env(&deployment, name), Some(json!("0")), "{name}");
        }
        let limited =
            json!({"maxRequestBodyBytes": 8_589_934_592_u64, "maxRequestHeaderBytes": 16384, "maxConnections": 20000});
        let limited = self::settings(json!({"image": "proxy:1", "limits": limited}));
        let limited = self::deployment(&PLAIN, &plan(), &limited, "windgap-edge", "default", &ports, Some(3));
        let set: Vec<_> = limits.iter().map(|name| env(&limited, name).unwrap()).collect();
        assert_eq!(set, [json!("8589934592"), json!("16384"), json!("20000")]);

        let service = service(&plan(), &settings, "windgap-edge", "default", &ports);
        assert_eq!(service["spec"]["type"], "NodePort");
        assert_eq!(service["metadata"]["annotations"]["lb"], "internal");
    }

    #[test]
    fn proxies_run_under_their_own_account_and_show_its_token() {
        let settings = settings(json!({"timeouts": {"idleSeconds": 350, "backendSeconds": 0}}));
        let ports = [Port { port: 80, tls: false }];
        let secure = Controller { endpoint: "https://controller", ca: Some("CA PEM".into()) };
        let deployment = deployment(&secure, &plan(), &settings, "windgap-edge", "default", &ports, Some(2));
        let pod = &deployment["spec"]["template"]["spec"];
        let env = |name: &str| {
            let all = pod["containers"][0]["env"].as_array().unwrap();
            all.iter().find(|e| e["name"] == name).map(|e| e["value"].clone())
        };
        assert_eq!(pod["serviceAccountName"], "windgap-edge");
        // No token for the API server in an internet-facing pod.
        assert_eq!(pod["automountServiceAccountToken"], false);
        let token = &pod["volumes"][0]["projected"]["sources"][0]["serviceAccountToken"];
        assert_eq!(token["audience"], AUDIENCE);
        assert_eq!(pod["containers"][0]["volumeMounts"][0]["mountPath"], TOKEN_DIRECTORY);
        assert_eq!(env("WINDGAP_CONTROLLER_CA"), Some(json!("CA PEM")));
        assert_eq!(env("WINDGAP_TOKEN_FILE"), Some(json!("/var/run/secrets/windgap/token")));
        assert_eq!(env("WINDGAP_IDLE_TIMEOUT_SECONDS"), Some(json!("350")));
        assert_eq!(env("WINDGAP_BACKEND_TIMEOUT_SECONDS"), Some(json!("0")));
        assert_eq!(env("WINDGAP_BACKEND_CONNECT_TIMEOUT_SECONDS"), Some(json!("5")));
        assert_eq!(pod["securityContext"]["seccompProfile"]["type"], "RuntimeDefault");

        let account = service_account(&plan(), "windgap-edge", "default");
        assert_eq!(account["automountServiceAccountToken"], false);
        assert_eq!(account["metadata"]["labels"][MANAGED_BY_LABEL], MANAGED_BY);

        // A plain stream needs no token, and still no API token.
        let plain = super::deployment(&PLAIN, &plan(), &settings, "windgap-edge", "default", &ports, Some(2));
        let pod = &plain["spec"]["template"]["spec"];
        assert!(pod.get("volumes").is_none());
        assert_eq!(pod["automountServiceAccountToken"], false);
    }

    #[test]
    fn gateway_infrastructure_metadata_reaches_every_resource() {
        let mut plan = plan();
        let mut gateway = (*plan.gateway).clone();
        gateway.spec.infrastructure = serde_json::from_value(json!({
            "labels": {"team": "gateway", "app.kubernetes.io/name": "mine"},
            "annotations": {"lb": "from-gateway", "owner": "me"},
        }))
        .unwrap();
        plan.gateway = Arc::new(gateway);
        let settings = settings(json!({
            "pod": {"labels": {"team": "parameters"}},
            "service": {"annotations": {"lb": "from-parameters", "extra": "1"}},
        }));

        let ports = [Port { port: 80, tls: false }];
        let deployment = deployment(&PLAIN, &plan, &settings, "windgap-edge", "default", &ports, Some(2));
        let service = service(&plan, &settings, "windgap-edge", "default", &ports);
        let budget = disruption_budget(&plan, &settings, "windgap-edge", "default");
        for resource in [&deployment, &deployment["spec"]["template"], &service, &budget] {
            // The Gateway wins over the parameters, the controller's labels over both.
            assert_eq!(resource["metadata"]["labels"]["team"], "gateway");
            assert_eq!(resource["metadata"]["labels"]["app.kubernetes.io/name"], "windgap-proxy");
            assert_eq!(resource["metadata"]["annotations"]["owner"], "me");
        }
        assert_eq!(service["metadata"]["annotations"]["lb"], "from-gateway");
        assert_eq!(service["metadata"]["annotations"]["extra"], "1");
    }

    #[test]
    fn overlays_change_the_generated_resources() {
        let settings = settings(json!({"overlays": {
            "deployment": {"spec": {"template": {
                "metadata": {"labels": {"app.kubernetes.io/name": "mine", "extra": "yes"}},
                "spec": {
                    "topologySpreadConstraints": null,
                    "containers": [{"name": "proxy", "env": [{"name": "WINDGAP_LOG", "value": "debug"}]}],
                },
            }}},
            "service": {"spec": {"sessionAffinity": "ClientIP"}},
            "podDisruptionBudget": {"spec": {"maxUnavailable": "50%"}},
        }}));
        let ports = [Port { port: 80, tls: false }];
        let deployment = deployment(&PLAIN, &plan(), &settings, "windgap-edge", "default", &ports, Some(2));
        let pod = &deployment["spec"]["template"];
        let env = pod["spec"]["containers"][0]["env"].as_array().unwrap();
        assert_eq!(env.last().unwrap(), &json!({"name": "WINDGAP_LOG", "value": "debug"}));
        assert!(env.len() > 1 && pod["spec"]["containers"][0]["image"].is_string());
        assert!(pod["spec"].get("topologySpreadConstraints").is_none());
        assert_eq!(pod["metadata"]["labels"]["extra"], "yes");
        assert_eq!(pod["metadata"]["labels"]["app.kubernetes.io/name"], "windgap-proxy");

        let service = service(&plan(), &settings, "windgap-edge", "default", &ports);
        assert_eq!(service["spec"]["sessionAffinity"], "ClientIP");
        let budget = disruption_budget(&plan(), &settings, "windgap-edge", "default");
        assert_eq!(budget["spec"]["maxUnavailable"], "50%");
    }

    #[test]
    fn an_autoscaled_gateway_gets_an_autoscaler_and_no_fixed_replicas() {
        let settings = settings(json!({
            "resources": {"requests": {"cpu": "100m", "memory": "64Mi"}},
            "autoscaling": {"minReplicas": 3, "maxReplicas": 9, "targetMemoryUtilizationPercentage": 70},
        }));
        let hpa = autoscaler(&plan(), &settings, "windgap-edge", "default").unwrap();
        assert_eq!(hpa["spec"]["scaleTargetRef"]["name"], "windgap-edge");
        assert_eq!((&hpa["spec"]["minReplicas"], &hpa["spec"]["maxReplicas"]), (&json!(3), &json!(9)));
        assert_eq!(
            hpa["spec"]["metrics"],
            json!([{"type": "Resource", "resource": {
                "name": "memory", "target": {"type": "Utilization", "averageUtilization": 70},
            }}])
        );

        let deployment = deployment(&PLAIN, &plan(), &settings, "windgap-edge", "default", &[], None);
        assert!(deployment["spec"].get("replicas").is_none());
        assert!(autoscaler(&plan(), &self::settings(json!({"replicas": 2})), "windgap-edge", "default").is_none());
    }

    #[test]
    fn replica_ownership_is_read_from_managed_fields() {
        let deployment = |manager: &str, fields: Value| -> Deployment {
            serde_json::from_value(json!({"metadata": {"managedFields": [
                {"manager": manager, "operation": "Apply", "fieldsV1": fields},
            ]}}))
            .unwrap()
        };
        assert!(owns_replicas(&deployment(FIELD_MANAGER, json!({"f:spec": {"f:replicas": {}}}))));
        assert!(!owns_replicas(&deployment(FIELD_MANAGER, json!({"f:spec": {"f:selector": {}}}))));
        assert!(!owns_replicas(&deployment(SCALE_FIELD_MANAGER, json!({"f:spec": {"f:replicas": {}}}))));
    }

    #[test]
    fn an_apply_holds_until_the_resources_or_the_deployment_change() {
        let applied = Applied { hash: 7, generation: Some(3), refused: None };
        assert!(matches!(applied.holds(7, Some(3), true), Some(Ok(()))));
        // The cache still shows the Deployment from before the apply.
        assert!(matches!(applied.holds(7, Some(2), true), Some(Ok(()))));
        // Other resources, a Deployment someone changed or deleted, an autoscaler that is missing.
        assert!(applied.holds(8, Some(3), true).is_none());
        assert!(applied.holds(7, Some(4), true).is_none());
        assert!(applied.holds(7, None, true).is_none());
        assert!(applied.holds(7, Some(3), false).is_none());

        // What the cluster refused is not sent again as it is.
        let refused: Status = serde_json::from_value(json!({"code": 422, "message": "no such field"})).unwrap();
        let applied = Applied { hash: 7, generation: None, refused: Some(refused) };
        assert!(matches!(applied.holds(7, None, false), Some(Err(kube::Error::Api(status))) if status.code == 422));
        assert!(applied.holds(8, None, false).is_none());
    }
}
