//! The chart as Helm renders it: what the controller may do in the cluster
//! and who may reach it.
//!
//! These tests need `helm`. Where it is not installed they check nothing,
//! except in CI, where they fail.

use std::collections::BTreeSet;
use std::process::Command;

use serde_json::{Value, json};

const NAMESPACE: &str = "windgap-system";
const CONTROLLER: &str = "windgap-controller";

/// The resources of the chart, installed as `windgap` with `--set` values.
/// `None` where Helm is not installed.
fn render(sets: &[&str]) -> Option<Vec<Value>> {
    let chart = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/helm/windgap");
    let mut helm = Command::new("helm");
    helm.args(["template", "windgap", chart, "--namespace", NAMESPACE]);
    for set in sets {
        helm.args(["--set", set]);
    }
    let output = match helm.output() {
        Ok(output) => output,
        Err(error) => {
            assert!(std::env::var_os("CI").is_none(), "CI needs helm for the chart tests: {error}");
            eprintln!("not checked: helm is not installed");
            return None;
        }
    };
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let rendered = String::from_utf8(output.stdout).unwrap();
    let resources: Vec<Value> = serde_saphyr::from_multiple(&rendered).unwrap();
    Some(resources.into_iter().filter(|resource| !resource.is_null()).collect())
}

/// The resources of a kind, with a name, in any namespace.
fn all<'a>(chart: &'a [Value], kind: &str, name: &str) -> Vec<&'a Value> {
    chart.iter().filter(|resource| resource["kind"] == kind && resource["metadata"]["name"] == name).collect()
}

fn one<'a>(chart: &'a [Value], kind: &str, name: &str) -> &'a Value {
    let found = all(chart, kind, name);
    assert_eq!(found.len(), 1, "{kind} {name}");
    found[0]
}

/// What a Role or ClusterRole allows, one `group/resource verb` each. A rule
/// for named resources shows the names: `/secrets[a] get`.
fn rights(role: &Value) -> BTreeSet<String> {
    let strings = |value: &Value| -> Vec<String> {
        value.as_array().into_iter().flatten().map(|item| item.as_str().unwrap().to_string()).collect()
    };
    let mut rights = BTreeSet::new();
    for rule in role["rules"].as_array().into_iter().flatten() {
        let names = strings(&rule["resourceNames"]);
        let names = if names.is_empty() { String::new() } else { format!("[{}]", names.join(",")) };
        for group in strings(&rule["apiGroups"]) {
            for resource in strings(&rule["resources"]) {
                for verb in strings(&rule["verbs"]) {
                    rights.insert(format!("{group}/{resource}{names} {verb}"));
                }
            }
        }
    }
    rights
}

/// `group/resource` and its verbs, as [`rights`] writes them.
fn right(resource: &str, verbs: &str) -> Vec<String> {
    verbs.split(' ').map(|verb| format!("{resource} {verb}")).collect()
}

/// What the controller needs wherever it works.
fn in_a_namespace() -> BTreeSet<String> {
    [
        right("gateway.networking.k8s.io/gateways", "get list watch"),
        right("gateway.networking.k8s.io/httproutes", "get list watch"),
        right("gateway.networking.k8s.io/listenersets", "get list watch"),
        right("gateway.networking.k8s.io/referencegrants", "get list watch"),
        right("gateway.networking.k8s.io/gateways/status", "patch update"),
        right("gateway.networking.k8s.io/httproutes/status", "patch update"),
        right("gateway.networking.k8s.io/listenersets/status", "patch update"),
        right("gateway.windgap.dev/windgapparameters", "get list watch"),
        right("discovery.k8s.io/endpointslices", "get list watch"),
        // Certificates of HTTPS listeners: read, never written.
        right("/secrets", "get list watch"),
        right("/services", "get list watch create patch"),
        right("/serviceaccounts", "get create patch"),
        right("apps/deployments", "get list watch create patch"),
        // The pod check of the config stream.
        right("/pods", "get"),
        right("apps/replicasets", "get"),
        right("policy/poddisruptionbudgets", "get create patch"),
        right("autoscaling/horizontalpodautoscalers", "get list watch create patch delete"),
    ]
    .concat()
    .into_iter()
    .collect()
}

/// What it needs in the cluster as a whole.
fn cluster_wide() -> BTreeSet<String> {
    [
        right("gateway.networking.k8s.io/gatewayclasses", "get list watch"),
        right("gateway.networking.k8s.io/gatewayclasses/status", "patch update"),
        right("/namespaces", "get list watch"),
        right("authentication.k8s.io/tokenreviews", "create"),
    ]
    .concat()
    .into_iter()
    .collect()
}

/// Whether a binding gives its role to the controller's account and no one else.
fn binds_the_controller(binding: &Value, role_kind: &str, role: &str) -> bool {
    binding["roleRef"] == json!({"apiGroup": "rbac.authorization.k8s.io", "kind": role_kind, "name": role})
        && binding["subjects"] == json!([{"kind": "ServiceAccount", "name": CONTROLLER, "namespace": NAMESPACE}])
}

fn controller_container(chart: &[Value]) -> &Value {
    &one(chart, "Deployment", CONTROLLER)["spec"]["template"]["spec"]["containers"][0]
}

fn env<'a>(chart: &'a [Value], name: &str) -> Option<&'a str> {
    let env = controller_container(chart)["env"].as_array().unwrap();
    env.iter().find(|variable| variable["name"] == name).and_then(|variable| variable["value"].as_str())
}

#[test]
fn by_default_the_controller_works_in_every_namespace() {
    let Some(chart) = render(&[]) else { return };
    let everywhere: BTreeSet<String> = cluster_wide().union(&in_a_namespace()).cloned().collect();
    assert_eq!(rights(one(&chart, "ClusterRole", CONTROLLER)), everywhere);
    assert!(binds_the_controller(one(&chart, "ClusterRoleBinding", CONTROLLER), "ClusterRole", CONTROLLER));
    assert!(all(&chart, "Role", "windgap-controller-watch").is_empty());
    assert_eq!(env(&chart, "WINDGAP_WATCH_NAMESPACES"), None);
}

#[test]
fn a_namespace_list_takes_the_rights_everywhere_else_away() {
    let Some(chart) = render(&["watchNamespaces={team-b,team-a}"]) else { return };
    // No Secret, pod or Gateway outside the list.
    assert_eq!(rights(one(&chart, "ClusterRole", CONTROLLER)), cluster_wide());

    // The chart's own namespace is added, and the list is sorted.
    let namespaces = ["team-a", "team-b", NAMESPACE];
    let namespace = |resource: &Value| resource["metadata"]["namespace"].as_str().unwrap().to_string();
    let roles = all(&chart, "Role", "windgap-controller-watch");
    let bindings = all(&chart, "RoleBinding", "windgap-controller-watch");
    assert_eq!(roles.iter().map(|role| namespace(role)).collect::<Vec<_>>(), namespaces);
    assert_eq!(bindings.iter().map(|binding| namespace(binding)).collect::<Vec<_>>(), namespaces);
    assert!(roles.iter().all(|role| rights(role) == in_a_namespace()));
    assert!(bindings.iter().all(|binding| binds_the_controller(binding, "Role", "windgap-controller-watch")));

    // The controller and the NetworkPolicy get the same list.
    assert_eq!(env(&chart, "WINDGAP_WATCH_NAMESPACES"), Some("team-a,team-b,windgap-system"));
    let from = &one(&chart, "NetworkPolicy", CONTROLLER)["spec"]["ingress"][0]["from"][0];
    let listed = json!({"matchExpressions": [
        {"key": "kubernetes.io/metadata.name", "operator": "In", "values": namespaces},
    ]});
    assert_eq!(from["namespaceSelector"], listed);
}

#[test]
fn the_stream_certificate_is_the_only_secret_the_controller_writes() {
    let own = |sets: &[&str]| render(sets).map(|chart| rights(one(&chart, "Role", CONTROLLER)));
    let rights_of = |lists: &[Vec<String>]| lists.concat().into_iter().collect::<BTreeSet<String>>();
    let leases = right("coordination.k8s.io/leases", "get create update");

    let Some(kept_by_the_controller) = own(&[]) else { return };
    let certificate = right("/secrets[windgap-config-tls]", "get list watch update");
    assert_eq!(kept_by_the_controller, rights_of(&[leases.clone(), certificate, right("/secrets", "create")]));

    // A certificate from elsewhere is only read.
    let provided = own(&["controller.configStream.tls.existingSecret=mine"]).unwrap();
    assert_eq!(provided, rights_of(&[leases.clone(), right("/secrets[mine]", "get list watch")]));

    let insecure = own(&["controller.configStream.insecure=true"]).unwrap();
    assert_eq!(insecure, rights_of(&[leases]));
}

#[test]
fn only_proxies_reach_the_controller_and_only_its_config_port() {
    let Some(chart) = render(&[]) else { return };
    let controller_pods = json!({"app.kubernetes.io/name": CONTROLLER, "app.kubernetes.io/instance": "windgap"});
    let proxies = json!({"app.kubernetes.io/name": "windgap-proxy", "app.kubernetes.io/managed-by": "windgap"});
    let policy = one(&chart, "NetworkPolicy", CONTROLLER);
    assert_eq!(policy["metadata"]["namespace"], NAMESPACE);
    assert_eq!(
        policy["spec"],
        json!({
            "podSelector": {"matchLabels": controller_pods},
            "policyTypes": ["Ingress"],
            "ingress": [{
                "ports": [{"port": "config", "protocol": "TCP"}],
                "from": [{"podSelector": {"matchLabels": proxies}, "namespaceSelector": {}}],
            }],
        })
    );

    // The policy selects the controller's pods, names a port they have, and
    // lets in the pods the controller makes for a Gateway.
    let deployment = one(&chart, "Deployment", CONTROLLER);
    assert_eq!(deployment["spec"]["template"]["metadata"]["labels"], controller_pods);
    let ports = &controller_container(&chart)["ports"];
    assert_eq!(*ports, json!([{"name": "config", "containerPort": 18000}, {"name": "health", "containerPort": 8081}]));
    assert_eq!(ports[1]["containerPort"], crate::health::PORT);
    let made = crate::deploy::labels("edge");
    for (label, value) in proxies.as_object().unwrap() {
        assert_eq!(made[label], *value, "{label}");
    }

    let Some(open) = render(&["networkPolicy.enabled=false"]) else { return };
    assert!(all(&open, "NetworkPolicy", CONTROLLER).is_empty());
}

#[test]
fn the_controller_pod_runs_without_privileges() {
    let Some(chart) = render(&[]) else { return };
    let pod = &one(&chart, "Deployment", CONTROLLER)["spec"]["template"]["spec"];
    assert_eq!(pod["serviceAccountName"], CONTROLLER);
    assert_eq!(pod["securityContext"], json!({"seccompProfile": {"type": "RuntimeDefault"}}));
    assert_eq!(
        controller_container(&chart)["securityContext"],
        json!({
            "allowPrivilegeEscalation": false,
            "readOnlyRootFilesystem": true,
            "runAsNonRoot": true,
            "capabilities": {"drop": ["ALL"]},
        })
    );
}

#[test]
fn the_roles_for_people_join_the_built_in_ones_unless_told_not_to() {
    let Some(chart) = render(&[]) else { return };
    let view = one(&chart, "ClusterRole", "windgap-parameters-view");
    let edit = one(&chart, "ClusterRole", "windgap-parameters-edit");
    assert_eq!(rights(view), right("gateway.windgap.dev/windgapparameters", "get list watch").into_iter().collect());
    let changes = "get list watch create update patch delete deletecollection";
    assert_eq!(rights(edit), right("gateway.windgap.dev/windgapparameters", changes).into_iter().collect());
    let joined = |role: &Value, to: &str| {
        role["metadata"]["labels"][format!("rbac.authorization.k8s.io/aggregate-to-{to}")] == "true"
    };
    assert!(joined(view, "view") && joined(edit, "edit") && joined(edit, "admin"));
    // Reading parameters does not come with changing them.
    assert!(!joined(view, "edit") && !joined(view, "admin"));

    let Some(apart) = render(&["rbac.aggregateRoles=false"]) else { return };
    for name in ["windgap-parameters-view", "windgap-parameters-edit"] {
        let labels = one(&apart, "ClusterRole", name)["metadata"]["labels"].as_object().unwrap();
        assert!(labels.keys().all(|label| !label.contains("aggregate-to")), "{name}");
    }
}

#[test]
fn the_access_log_setting_reaches_the_default_parameters() {
    let Some(chart) = render(&[]) else { return };
    let defaults = |chart: &[Value]| {
        let parameters: Vec<&Value> = chart.iter().filter(|object| object["kind"] == "WindgapParameters").collect();
        assert_eq!(parameters.len(), 1);
        parameters[0]["spec"]["accessLog"]["enabled"].clone()
    };
    assert_eq!(defaults(&chart), Value::Bool(true));
    let quiet = render(&["proxy.accessLog.enabled=false"]).unwrap();
    assert_eq!(defaults(&quiet), Value::Bool(false));
}
