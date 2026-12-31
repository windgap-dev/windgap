//! `WindgapParameters`: settings for the proxies of a Gateway.
//!
//! A GatewayClass points at one with `spec.parametersRef`, for all its
//! Gateways. A Gateway points at one in its own namespace with
//! `spec.infrastructure.parametersRef`. The Gateway's values win over the
//! class's, which win over the built-in defaults.

use std::collections::BTreeMap;

use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscalerBehavior;
use k8s_openapi::api::core::v1::{ResourceRequirements, Toleration};
use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GROUP: &str = "gateway.windgap.dev";
pub const KIND: &str = "WindgapParameters";

/// Replicas of a Gateway that sets none anywhere.
const DEFAULT_REPLICAS: u32 = 2;
/// CPU target of an autoscaler that sets no target.
const DEFAULT_CPU_TARGET: u32 = 80;
/// Read buffer of a Gateway that sets none, in bytes.
const DEFAULT_READ_BUFFER: u32 = 16 * 1024;
/// The read buffers a proxy takes, in bytes.
const READ_BUFFERS: std::ops::RangeInclusive<u32> = 4096..=1_048_576;
/// The largest limit for the head of a request, in bytes. A proxy reads no
/// more of an HTTP/1 request before it has the whole head.
const MOST_HEADER_BYTES: u32 = 1_048_576;

#[derive(CustomResource, Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[kube(group = "gateway.windgap.dev", version = "v1alpha1", kind = "WindgapParameters", namespaced)]
#[kube(plural = "windgapparameters", shortname = "wgp")]
#[serde(rename_all = "camelCase")]
pub struct WindgapParametersSpec {
    /// Number of proxy replicas. `replicas` and `autoscaling` are one choice:
    /// a WindgapParameters that sets either one replaces both from the
    /// GatewayClass's parameters and the install's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub replicas: Option<u32>,

    /// Scales the proxies with a HorizontalPodAutoscaler instead of a fixed
    /// number of replicas.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoscaling: Option<Autoscaling>,

    /// Proxy image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    /// Resources of the proxy container. Autoscaling on CPU or memory
    /// utilization needs a request for that resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceRequirements>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown: Option<Shutdown>,

    /// The Service in front of the proxies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<ServiceParameters>,

    /// The proxy pods.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod: Option<PodParameters>,

    /// How long the proxy waits for clients and backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeouts: Option<Timeouts>,

    /// The line a proxy writes for every request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_log: Option<AccessLog>,

    /// The connections of clients to a proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<Connection>,

    /// What a proxy refuses. 0 means no limit, and is the default of each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,

    /// Changes to the generated resources, for what the fields above do not
    /// cover. Not a stable API: an overlay depends on how the controller
    /// builds each resource, which can change between releases.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlays: Option<Overlays>,
}

/// Each overlay has the shape of the resource it changes and is merged into
/// what the controller generates: objects merge key by key, lists of named
/// items (containers, env, volumes, ports) merge by `name`, other lists are
/// replaced. The name, namespace and selector cannot be changed.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Overlays {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "any_object")]
    pub deployment: Option<Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "any_object")]
    pub service: Option<Value>,

    /// Used only with `autoscaling`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "any_object")]
    pub horizontal_pod_autoscaler: Option<Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "any_object")]
    pub pod_disruption_budget: Option<Value>,
}

fn any_object(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": "object", "nullable": true, "x-kubernetes-preserve-unknown-fields": true})
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Autoscaling {
    /// Something else scales the Deployment, such as KEDA or your own
    /// HorizontalPodAutoscaler. The controller creates no autoscaler and
    /// leaves the replica count alone. The other fields are not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,

    /// Defaults to 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub min_replicas: Option<u32>,

    /// Required unless `external` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_replicas: Option<u32>,

    /// Average CPU use, in percent of the container's request. Defaults to
    /// 80 when no memory target is set either.
    #[serde(default, rename = "targetCPUUtilizationPercentage", skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub target_cpu_utilization_percentage: Option<u32>,

    /// Average memory use, in percent of the container's request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub target_memory_utilization_percentage: Option<u32>,

    /// Scaling behavior, passed to the HorizontalPodAutoscaler as it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<HorizontalPodAutoscalerBehavior>,
}

/// Each value is in seconds. 0 means no limit.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Timeouts {
    /// A client connection with no request on it is closed after this long.
    /// Keep it above the idle timeout of a load balancer in front. Defaults
    /// to 90.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_seconds: Option<u64>,

    /// Longest wait for a client to send more of a request or to take more
    /// of a response. Defaults to 60.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_seconds: Option<u64>,

    /// Longest wait for a connection to a backend. Defaults to 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_connect_seconds: Option<u64>,

    /// Longest wait for a backend to send more of a response or to take more
    /// of a request. It also ends a WebSocket or a stream that stays silent
    /// for this long. Defaults to 60.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_seconds: Option<u64>,
}

/// The access log goes to the proxy's standard output and is written off
/// the request path: when the output cannot keep up, lines are dropped and
/// counted, and no request waits.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccessLog {
    /// Whether a proxy writes the log. Defaults to true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Connection {
    /// Bytes a proxy reads from a client connection in one go. Every open
    /// client connection holds a buffer of this size. It does not limit the
    /// size of a request. From 4096 to 1048576. Defaults to 16384.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 4096, max = 1048576))]
    pub read_buffer_bytes: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    /// Largest body of a request, in bytes. A request with a larger one
    /// gets 413. The data of a WebSocket is not counted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_body_bytes: Option<u64>,

    /// Largest head of a request, in bytes: the request line and the
    /// headers. A request with a larger one gets 431. HTTP/2 adds 32 bytes
    /// for each header when it counts. With 0, an HTTP/1 request may have a
    /// head of 1 MiB and an HTTP/2 request one of 64 KiB. Up to 1048576.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 1048576))]
    pub max_request_header_bytes: Option<u32>,

    /// Most client connections one proxy holds at a time. Another one is
    /// closed at once, without an answer. Every replica counts its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_connections: Option<u32>,
}

/// What a proxy does on SIGTERM.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Shutdown {
    /// Seconds the proxy keeps serving while it reports not ready, so load
    /// balancers stop sending it new connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_seconds: Option<u64>,

    /// Longest wait for requests in flight after that. The proxy exits as
    /// soon as there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_timeout_seconds: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ServiceParameters {
    /// `LoadBalancer`, `NodePort` or `ClusterIP`.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,

    /// For example the annotations that configure a cloud load balancer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<BTreeMap<String, String>>,

    /// `Cluster` or `Local`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_traffic_policy: Option<String>,

    /// Cannot be changed once the Service exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_balancer_class: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PodParameters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<BTreeMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_selector: Option<BTreeMap<String, String>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerations: Option<Vec<Toleration>>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_class_name: Option<String>,
}

/// How many proxies a Gateway runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Scaling {
    Fixed(u32),
    /// The controller runs a HorizontalPodAutoscaler.
    Auto {
        min: u32,
        max: u32,
        cpu: Option<u32>,
        memory: Option<u32>,
        behavior: Option<Value>,
    },
    /// Someone else sets the replica count. `initial` is used when the
    /// Deployment is created.
    External {
        initial: u32,
    },
}

/// The settings of one Gateway's proxies, with every layer applied.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub image: String,
    pub scaling: Scaling,
    pub resources: Option<ResourceRequirements>,
    pub shutdown_delay_seconds: u64,
    pub drain_timeout_seconds: u64,
    pub service: ServiceParameters,
    pub pod: PodParameters,
    pub timeouts: ProxyTimeouts,
    pub access_log: bool,
    pub read_buffer_bytes: u32,
    pub limits: ProxyLimits,
    pub overlays: Overlays,
}

/// What a proxy refuses. 0 means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProxyLimits {
    pub request_body_bytes: u64,
    pub request_header_bytes: u32,
    pub connections: u32,
}

/// The timeouts a proxy runs with, in seconds. 0 means no limit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProxyTimeouts {
    pub idle: u64,
    pub client: u64,
    pub backend_connect: u64,
    pub backend: u64,
}

/// Where a WindgapParameters may set `image` and `overlays`. Both can run any
/// container in the Gateway's namespace.
#[derive(Clone, Copy, Debug, Default, PartialEq, clap::ValueEnum)]
pub enum Customization {
    /// In any WindgapParameters.
    #[default]
    Everywhere,
    /// Only in the one a GatewayClass points at.
    ClassOnly,
    Never,
}

impl WindgapParametersSpec {
    /// Whether it sets a field that [`Customization`] guards.
    pub fn customizes(&self) -> bool {
        self.image.is_some() || self.overlays.is_some()
    }
}

/// Fields of the generated resources that an overlay cannot set.
const PROTECTED: &[&[&str]] =
    &[&["apiVersion"], &["kind"], &["metadata", "name"], &["metadata", "namespace"], &["spec", "selector"]];

/// Key of an instruction in an overlay. `delete` removes the field it sits
/// in, `replace` puts the rest of its object in place of the field.
const DIRECTIVE: &str = "$patch";

fn directive(value: &Value) -> Option<&str> {
    value.get(DIRECTIVE).and_then(Value::as_str)
}

/// The first instruction in an overlay that is not one of the two known ones.
fn unknown_directive(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => map.iter().find_map(|(key, value)| match key.as_str() {
            DIRECTIVE => (!matches!(value.as_str(), Some("delete" | "replace"))).then_some(value),
            _ => unknown_directive(value),
        }),
        Value::Array(items) => items.iter().find_map(unknown_directive),
        _ => None,
    }
}

fn check_overlay(name: &str, overlay: Option<&Value>, also_protected: &[&[&str]]) -> Result<(), String> {
    let Some(overlay) = overlay else { return Ok(()) };
    if !overlay.is_object() {
        return Err(format!("overlays.{name} must be an object"));
    }
    if let Some(value) = unknown_directive(overlay) {
        return Err(format!("overlays.{name}: {DIRECTIVE} must be delete or replace, not {value}"));
    }
    let at = |path: &[&str]| path.iter().try_fold(overlay, |value, key| value.get(key));
    for path in PROTECTED.iter().chain(also_protected).copied() {
        if at(path).is_some() {
            return Err(format!("overlays.{name} cannot set {}", path.join(".")));
        }
        // Replacing or deleting a parent would take the protected field with it.
        for end in 0..path.len() {
            if at(&path[..end]).is_some_and(|parent| parent.get(DIRECTIVE).is_some()) {
                let parent = if end == 0 { "the whole resource".to_string() } else { path[..end].join(".") };
                return Err(format!("overlays.{name} cannot use {DIRECTIVE} on {parent}"));
            }
        }
    }
    Ok(())
}

/// Applies the layers in order, the last one winning, and checks the result.
pub fn resolve(layers: &[&WindgapParametersSpec]) -> Result<Settings, String> {
    let mut merged = Value::Object(serde_json::Map::new());
    for layer in layers {
        let layer = serde_json::to_value(layer).map_err(|e| e.to_string())?;
        if layer.get("replicas").is_some() || layer.get("autoscaling").is_some() {
            // One choice, see `WindgapParametersSpec::replicas`.
            let below = merged.as_object_mut().expect("an object");
            below.remove("replicas");
            below.remove("autoscaling");
        }
        merge(&mut merged, layer, Directives::Keep);
    }
    let spec: WindgapParametersSpec = serde_json::from_value(merged).map_err(|e| e.to_string())?;

    let scaling = match &spec.autoscaling {
        None => Scaling::Fixed(spec.replicas.unwrap_or(DEFAULT_REPLICAS)),
        Some(a) if a.external == Some(true) => Scaling::External { initial: spec.replicas.unwrap_or(DEFAULT_REPLICAS) },
        Some(a) => {
            let min = a.min_replicas.unwrap_or(DEFAULT_REPLICAS);
            let max = a.max_replicas.ok_or("autoscaling.maxReplicas is required")?;
            if max < min {
                return Err(format!("autoscaling.maxReplicas ({max}) is below minReplicas ({min})"));
            }
            let memory = a.target_memory_utilization_percentage;
            let cpu = a.target_cpu_utilization_percentage.or(memory.is_none().then_some(DEFAULT_CPU_TARGET));
            for (resource, target) in [("cpu", cpu), ("memory", memory)] {
                let requested = spec.resources.as_ref().and_then(|r| r.requests.as_ref()?.get(resource));
                if target.is_some() && requested.is_none() {
                    return Err(format!("autoscaling on {resource} needs resources.requests.{resource}"));
                }
            }
            let behavior = a.behavior.as_ref().map(serde_json::to_value).transpose().map_err(|e| e.to_string())?;
            Scaling::Auto { min, max, cpu, memory, behavior }
        }
    };
    if matches!(scaling, Scaling::Fixed(0) | Scaling::External { initial: 0 } | Scaling::Auto { min: 0, .. }) {
        return Err("a Gateway needs at least one replica".to_string());
    }

    let overlays = spec.overlays.unwrap_or_default();
    // The pods' account is how the controller knows the proxies of a Gateway.
    let pod = ["spec", "template", "spec"];
    let account: [&[&str]; 3] = [
        &["spec", "replicas"],
        &[pod[0], pod[1], pod[2], "serviceAccountName"],
        &[pod[0], pod[1], pod[2], "serviceAccount"],
    ];
    check_overlay("deployment", overlays.deployment.as_ref(), &account)?;
    check_overlay("service", overlays.service.as_ref(), &[])?;
    check_overlay(
        "horizontalPodAutoscaler",
        overlays.horizontal_pod_autoscaler.as_ref(),
        &[&["spec", "scaleTargetRef"]],
    )?;
    check_overlay("podDisruptionBudget", overlays.pod_disruption_budget.as_ref(), &[])?;

    let shutdown = spec.shutdown.unwrap_or_default();
    let timeouts = spec.timeouts.unwrap_or_default();
    let read_buffer_bytes = spec.connection.and_then(|c| c.read_buffer_bytes).unwrap_or(DEFAULT_READ_BUFFER);
    if !READ_BUFFERS.contains(&read_buffer_bytes) {
        let (least, most) = (READ_BUFFERS.start(), READ_BUFFERS.end());
        return Err(format!("connection.readBufferBytes ({read_buffer_bytes}) must be from {least} to {most}"));
    }
    let limits = spec.limits.unwrap_or_default();
    let request_header_bytes = limits.max_request_header_bytes.unwrap_or(0);
    if request_header_bytes > MOST_HEADER_BYTES {
        return Err(format!(
            "limits.maxRequestHeaderBytes ({request_header_bytes}) must be at most {MOST_HEADER_BYTES}"
        ));
    }
    Ok(Settings {
        image: spec.image.unwrap_or_default(),
        scaling,
        resources: spec.resources,
        shutdown_delay_seconds: shutdown.delay_seconds.unwrap_or(5),
        drain_timeout_seconds: shutdown.drain_timeout_seconds.unwrap_or(60),
        service: spec.service.unwrap_or_default(),
        pod: spec.pod.unwrap_or_default(),
        timeouts: ProxyTimeouts {
            idle: timeouts.idle_seconds.unwrap_or(90),
            client: timeouts.client_seconds.unwrap_or(60),
            backend_connect: timeouts.backend_connect_seconds.unwrap_or(5),
            backend: timeouts.backend_seconds.unwrap_or(60),
        },
        access_log: spec.access_log.and_then(|log| log.enabled).unwrap_or(true),
        read_buffer_bytes,
        limits: ProxyLimits {
            request_body_bytes: limits.max_request_body_bytes.unwrap_or(0),
            request_header_bytes,
            connections: limits.max_connections.unwrap_or(0),
        },
        overlays,
    })
}

/// What a `$patch` instruction in the upper value does.
#[derive(Clone, Copy, PartialEq)]
pub enum Directives {
    /// It stays in the result: between layers, so it reaches the resource.
    Keep,
    /// It is carried out: when an overlay is merged into a resource.
    Apply,
}

/// Deep merge of `top` into `base`. Objects merge key by key. Lists whose
/// items all have a `name` merge by that name. Everything else is replaced.
pub fn merge(base: &mut Value, top: Value, directives: Directives) {
    let apply = directives == Directives::Apply;
    match (base, top) {
        (Value::Object(base), Value::Object(top)) => {
            for (key, value) in top {
                match directive(&value) {
                    Some("delete") if apply => drop(base.remove(&key)),
                    Some(_) => drop(base.insert(key, settle(value, directives))),
                    None => merge(base.entry(key).or_insert(Value::Null), value, directives),
                }
            }
        }
        (Value::Array(base), Value::Array(top)) if named(base) && named(&top) => {
            for item in top {
                let position = base.iter().position(|existing| existing["name"] == item["name"]);
                match (directive(&item), position) {
                    (Some("delete"), Some(index)) if apply => drop(base.remove(index)),
                    (Some("delete"), None) if apply => {}
                    (Some(_), Some(index)) => base[index] = settle(item, directives),
                    (None, Some(index)) => merge(&mut base[index], item, directives),
                    (_, None) => base.push(settle(item, directives)),
                }
            }
        }
        (base, top) => *base = settle(top, directives),
    }
}

/// A value that lands where there is nothing to merge it with. Instructions
/// inside it are carried out here, when they are to be carried out at all.
fn settle(value: Value, directives: Directives) -> Value {
    if directives == Directives::Keep {
        return value;
    }
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(key, value)| key != DIRECTIVE && directive(value) != Some("delete"))
                .map(|(key, value)| (key, settle(value, directives)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|item| directive(item) != Some("delete"))
                .map(|item| settle(item, directives))
                .collect(),
        ),
        other => other,
    }
}

fn named(items: &[Value]) -> bool {
    !items.is_empty() && items.iter().all(|item| item.get("name").is_some_and(Value::is_string))
}

#[cfg(test)]
mod tests {
    use kube::CustomResourceExt;
    use serde_json::json;

    use super::*;

    fn spec(value: Value) -> WindgapParametersSpec {
        serde_json::from_value(value).expect("valid parameters")
    }

    #[test]
    fn later_layers_win_field_by_field() {
        let defaults = spec(json!({
            "replicas": 2, "image": "proxy:1",
            "service": {"type": "LoadBalancer", "annotations": {"a": "1"}},
        }));
        let class = spec(json!({"service": {"annotations": {"b": "2"}}, "shutdown": {"delaySeconds": 20}}));
        let gateway = spec(json!({"replicas": 5, "service": {"type": "ClusterIP"}}));
        let settings = resolve(&[&defaults, &class, &gateway]).unwrap();

        assert_eq!(settings.scaling, Scaling::Fixed(5));
        assert_eq!(settings.image, "proxy:1");
        assert_eq!(settings.service.type_.as_deref(), Some("ClusterIP"));
        assert_eq!(settings.service.annotations.unwrap().len(), 2);
        assert_eq!((settings.shutdown_delay_seconds, settings.drain_timeout_seconds), (20, 60));
    }

    #[test]
    fn the_access_log_is_on_until_a_layer_turns_it_off() {
        let off = spec(json!({"accessLog": {"enabled": false}}));
        let on = spec(json!({"accessLog": {"enabled": true}}));
        let silent = spec(json!({"replicas": 2}));
        assert!(resolve(&[&silent]).unwrap().access_log);
        assert!(!resolve(&[&silent, &off]).unwrap().access_log);
        assert!(!resolve(&[&off, &silent]).unwrap().access_log);
        assert!(resolve(&[&off, &on]).unwrap().access_log);
    }

    #[test]
    fn the_read_buffer_is_16_kib_until_a_layer_sets_another() {
        let size = |bytes: u32| spec(json!({"connection": {"readBufferBytes": bytes}}));
        let silent = spec(json!({"replicas": 2}));
        assert_eq!(resolve(&[&silent]).unwrap().read_buffer_bytes, 16 * 1024);
        assert_eq!(resolve(&[&size(65536), &silent]).unwrap().read_buffer_bytes, 65536);
        assert_eq!(resolve(&[&size(65536), &size(32768)]).unwrap().read_buffer_bytes, 32768);
        assert_eq!(resolve(&[&size(4096)]).unwrap().read_buffer_bytes, 4096);
        assert_eq!(resolve(&[&size(1_048_576)]).unwrap().read_buffer_bytes, 1_048_576);
        for bad in [0, 4095, 1_048_577] {
            let error = resolve(&[&size(bad)]).unwrap_err();
            assert!(error.contains("connection.readBufferBytes"), "{error}");
        }
    }

    #[test]
    fn nothing_is_refused_until_a_layer_sets_a_limit() {
        let limits = |layers: &[Value]| {
            let layers: Vec<_> = layers.iter().cloned().map(spec).collect();
            resolve(&layers.iter().collect::<Vec<_>>()).map(|settings| settings.limits)
        };
        assert_eq!(limits(&[json!({"replicas": 2})]), Ok(ProxyLimits::default()));
        let class = json!({"limits": {"maxRequestBodyBytes": 1_048_576, "maxConnections": 10000}});
        let gateway = json!({"limits": {"maxRequestBodyBytes": 0, "maxRequestHeaderBytes": 16384}});
        assert_eq!(
            limits(std::slice::from_ref(&class)),
            Ok(ProxyLimits { request_body_bytes: 1_048_576, request_header_bytes: 0, connections: 10000 })
        );
        // A Gateway takes a limit of its class away with 0 and keeps the others.
        assert_eq!(
            limits(&[class, gateway]),
            Ok(ProxyLimits { request_body_bytes: 0, request_header_bytes: 16384, connections: 10000 })
        );
        // More than a browser sends in one request, and more than 4 GiB.
        let large = json!({"limits": {"maxRequestBodyBytes": 10_737_418_240_u64, "maxRequestHeaderBytes": 1_048_576}});
        assert_eq!(limits(&[large]).unwrap().request_body_bytes, 10_737_418_240);
        let error = limits(&[json!({"limits": {"maxRequestHeaderBytes": 1_048_577}})]).unwrap_err();
        assert!(error.contains("limits.maxRequestHeaderBytes"), "{error}");
    }

    #[test]
    fn the_closest_scaling_choice_replaces_the_others() {
        let requests = json!({"requests": {"cpu": "100m"}});
        let defaults = spec(json!({"replicas": 2, "resources": requests}));
        let auto = spec(json!({"autoscaling": {"maxReplicas": 6}}));
        let fixed = spec(json!({"replicas": 3}));
        let external = spec(json!({"replicas": 4, "autoscaling": {"external": true}}));

        let scaling = |layers: &[&WindgapParametersSpec]| resolve(layers).unwrap().scaling;
        assert_eq!(scaling(&[&defaults]), Scaling::Fixed(2));
        assert_eq!(
            scaling(&[&defaults, &auto]),
            Scaling::Auto { min: 2, max: 6, cpu: Some(80), memory: None, behavior: None }
        );
        // A Gateway can go back to a fixed count under a class that autoscales.
        assert_eq!(scaling(&[&defaults, &auto, &fixed]), Scaling::Fixed(3));
        assert_eq!(scaling(&[&defaults, &auto, &external]), Scaling::External { initial: 4 });
    }

    #[test]
    fn settings_that_cannot_work_are_rejected() {
        let error = |value: Value| resolve(&[&spec(value)]).unwrap_err();
        assert!(error(json!({"autoscaling": {"minReplicas": 3}})).contains("maxReplicas is required"));
        assert!(error(json!({"autoscaling": {"minReplicas": 3, "maxReplicas": 2}})).contains("below"));
        assert!(error(json!({"autoscaling": {"maxReplicas": 4}})).contains("resources.requests.cpu"));
        assert!(error(json!({"replicas": 0})).contains("at least one"));
        let overlay = |deployment: Value| error(json!({"overlays": {"deployment": deployment}}));
        assert!(overlay(json!({"spec": {"replicas": 9}})).contains("cannot set spec.replicas"));
        assert!(overlay(json!({"metadata": {"name": "other"}})).contains("cannot set metadata.name"));
        assert!(overlay(json!({"spec": {"selector": {}}})).contains("cannot set spec.selector"));
        // Another account would get another Gateway's snapshot, or none.
        let pod = |spec: Value| overlay(json!({"spec": {"template": {"spec": spec}}}));
        assert!(pod(json!({"serviceAccountName": "other"})).contains("serviceAccountName"));
        assert!(pod(json!({"$patch": "replace", "containers": []})).contains("on spec.template.spec"));
    }

    #[test]
    fn timeouts_have_defaults_and_can_be_turned_off() {
        let timeouts = |value: Value| resolve(&[&spec(value)]).unwrap().timeouts;
        assert_eq!(timeouts(json!({})), ProxyTimeouts { idle: 90, client: 60, backend_connect: 5, backend: 60 });
        let set = timeouts(json!({"timeouts": {"idleSeconds": 350, "backendSeconds": 0}}));
        assert_eq!(set, ProxyTimeouts { idle: 350, client: 60, backend_connect: 5, backend: 0 });
    }

    #[test]
    fn overlays_merge_named_lists_and_replace_others() {
        let mut resource = json!({"spec": {
            "nodeSelector": {"pool": "a"},
            "affinity": {"nodeAffinity": {"a": 1}, "podAffinity": {"b": 2}},
            "tolerations": [{"key": "a"}],
            "containers": [
                {"name": "proxy", "image": "proxy:1", "env": [{"name": "A", "value": "1"}, {"name": "C", "value": "4"}]},
                {"name": "helper", "image": "helper:1", "args": ["x"]},
                {"name": "old", "image": "old:1"},
            ],
        }});
        let overlay = json!({"spec": {
            "nodeSelector": {"$patch": "delete"},
            "affinity": {"$patch": "replace", "podAntiAffinity": {"c": 3}},
            "tolerations": [{"key": "b"}],
            "containers": [
                {"name": "proxy", "env": [
                    {"name": "A", "value": "2"},
                    {"name": "B", "value": "3"},
                    {"name": "C", "$patch": "delete"},
                ]},
                {"name": "helper", "$patch": "replace", "image": "helper:2"},
                {"name": "old", "$patch": "delete"},
                {"name": "sidecar", "image": "sidecar:1", "lifecycle": {"$patch": "delete"}},
            ],
        }});
        merge(&mut resource, overlay, Directives::Apply);
        assert_eq!(
            resource,
            json!({"spec": {
                "affinity": {"podAntiAffinity": {"c": 3}},
                "tolerations": [{"key": "b"}],
                "containers": [
                    {"name": "proxy", "image": "proxy:1", "env": [{"name": "A", "value": "2"}, {"name": "B", "value": "3"}]},
                    {"name": "helper", "image": "helper:2"},
                    {"name": "sidecar", "image": "sidecar:1"},
                ],
            }})
        );
    }

    #[test]
    fn overlays_of_two_layers_are_combined() {
        let class = spec(json!({"overlays": {"deployment": {"spec": {"minReadySeconds": 5, "paused": true}}}}));
        let gateway = spec(json!({"overlays": {
            "deployment": {"spec": {"paused": {"$patch": "delete"}}},
            "service": {"spec": {"x": 1}},
        }}));
        let overlays = resolve(&[&class, &gateway]).unwrap().overlays;
        // The instruction stays, so it still removes the field from the Deployment.
        assert_eq!(overlays.deployment, Some(json!({"spec": {"minReadySeconds": 5, "paused": {"$patch": "delete"}}})));
        assert_eq!(overlays.service, Some(json!({"spec": {"x": 1}})));
    }

    #[test]
    fn overlay_instructions_are_checked() {
        let rejected = |overlays: Value| resolve(&[&spec(json!({"overlays": overlays}))]).unwrap_err();
        assert!(rejected(json!({"service": {"spec": {"ports": {"$patch": "merge"}}}})).contains("delete or replace"));
        assert!(rejected(json!({"service": {"spec": {"$patch": "replace", "type": "NodePort"}}})).contains("on spec"));
        assert!(rejected(json!({"deployment": {"$patch": "delete"}})).contains("the whole resource"));
        assert!(rejected(json!({"podDisruptionBudget": {"metadata": {"$patch": "replace"}}})).contains("on metadata"));
    }

    /// The CRD chart ships the CRD as a file. `task crd` rewrites it from the types.
    #[test]
    fn the_crd_in_the_chart_matches_the_types() {
        let path =
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/helm/windgap-crds/templates/windgapparameters.yaml");
        let header = "# Generated from crates/windgap-controller/src/parameters.rs by `task crd`.\n";
        let mut crd = WindgapParameters::crd();
        // Removing the chart must not delete every WindgapParameters in the cluster.
        crd.metadata.annotations = Some([("helm.sh/resource-policy".to_string(), "keep".to_string())].into());
        let generated = format!("{header}{}", serde_saphyr::to_string(&crd).unwrap());
        if std::env::var_os("WINDGAP_WRITE_CRD").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        let shipped = std::fs::read_to_string(path).unwrap_or_default();
        assert!(shipped == generated, "{path} is out of date, run `task crd`");
    }
}
