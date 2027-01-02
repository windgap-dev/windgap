//! Writes Gateway API status. A resource is patched only when its status
//! would change, so a status write never triggers another one.
//!
//! The writes run in a task of their own, several at a time, so a pass never
//! waits for them. The task keeps what is still to write. A pass over
//! everything replaces that, a pass over changes adds to it, and when a
//! pass comes in the middle of the writing, the task takes its work in
//! before it goes on, so it never writes what a newer pass already replaced.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use gateway_api::gatewayclasses::GatewayClass;
use gateway_api::gateways::Gateway;
use gateway_api::httproutes::{HttpRoute, HttpRouteParentRefs, HttpRouteStatusParentsParentRef};
use gateway_api::listenersets::ListenerSet;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, Patch, PatchParams};
use kube::{Client, ResourceExt};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::discovery::GatewayKey;
use crate::translate::{
    ClassPlan, GATEWAY_GROUP, GatewayPlan, ListenerPlan, Outcome, ParentPlan, Reason, RoutePlan, key,
};

/// Status writes in flight at one time.
const CONCURRENCY: usize = 16;

/// Routes the writer takes on before it looks for newer work again.
const AT_ONCE: usize = 256;

/// The wait before a failed write is tried again when no pass asks sooner.
const RETRY: Duration = Duration::from_secs(5);

/// What the cluster says about a Gateway's proxies.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Runtime {
    /// At least one proxy is ready.
    pub programmed: bool,
    /// Address type and value.
    pub addresses: Vec<(String, String)>,
    /// Why the cluster refused the generated resources, if it did.
    pub rejected: Option<String>,
}

struct Want {
    kind: &'static str,
    status: bool,
    reason: &'static str,
    message: String,
}

impl Want {
    fn yes(kind: &'static str, reason: &'static str) -> Self {
        Self { kind, status: true, reason, message: String::new() }
    }

    fn no(kind: &'static str, reason: &'static str, message: impl Into<String>) -> Self {
        Self { kind, status: false, reason, message: message.into() }
    }

    /// True with `ok_reason`, or False with the failure's reason.
    fn from(kind: &'static str, ok_reason: &'static str, result: Result<(), &Reason>) -> Self {
        match result {
            Ok(()) => Self::yes(kind, ok_reason),
            Err(r) => Self::no(kind, r.reason, r.message.clone()),
        }
    }
}

/// Builds the wanted conditions, keeping the transition time of those whose
/// status did not flip. Conditions of other types belong to someone else and
/// are kept as they are. The flag says whether anything differs from `existing`.
fn merge(existing: &[Condition], generation: Option<i64>, want: Vec<Want>) -> (Vec<Condition>, bool) {
    let mut changed = false;
    let foreign: Vec<Condition> = existing.iter().filter(|c| want.iter().all(|w| w.kind != c.type_)).cloned().collect();
    let mut conditions: Vec<Condition> = want
        .into_iter()
        .map(|w| {
            let status = if w.status { "True" } else { "False" };
            let old = existing.iter().find(|c| c.type_ == w.kind);
            let same = old.is_some_and(|c| {
                c.status == status
                    && c.reason == w.reason
                    && c.message == w.message
                    && c.observed_generation == generation
            });
            changed |= !same;
            Condition {
                type_: w.kind.to_string(),
                status: status.to_string(),
                reason: w.reason.to_string(),
                message: w.message,
                observed_generation: generation,
                last_transition_time: old
                    .filter(|c| c.status == status)
                    .map_or_else(|| Time(Timestamp::now()), |c| c.last_transition_time.clone()),
            }
        })
        .collect();
    conditions.extend(foreign);
    (conditions, changed)
}

/// A status patch that applies only if the resource is still the version it
/// was computed from. Without this, a write based on a stale cache would
/// erase status that someone else added in between.
fn status_patch<K: kube::Resource>(resource: &K, status: Value) -> Patch<Value> {
    Patch::Merge(json!({"metadata": {"resourceVersion": resource.meta().resource_version}, "status": status}))
}

/// What a pass over everything wants the cluster to say.
pub struct Work {
    pub outcome: Outcome,
    pub runtime: HashMap<GatewayKey, Runtime>,
}

/// Namespace and name of a route.
type RouteKey = (String, String);

/// What the passes left since the writer last looked.
#[derive(Default)]
struct Inbox {
    /// Goes up with everything a pass leaves.
    serial: u64,
    /// From a pass over everything: it replaces what was wanted before.
    /// `Some(None)` when this replica does not lead and writes nothing.
    everything: Option<Option<Work>>,
    /// From the passes over changes since.
    gateways: HashMap<GatewayKey, (GatewayPlan, Runtime)>,
    routes: HashMap<RouteKey, RoutePlan>,
    gone: Vec<RouteKey>,
}

#[derive(Default)]
struct Mail {
    inbox: Mutex<Inbox>,
    wake: Notify,
}

impl Mail {
    fn serial(&self) -> u64 {
        self.inbox.lock().expect("status inbox lock").serial
    }

    /// What the passes left, which the inbox no longer holds after this.
    fn take(&self) -> Inbox {
        let mut inbox = self.inbox.lock().expect("status inbox lock");
        let emptied = Inbox { serial: inbox.serial, ..Inbox::default() };
        std::mem::replace(&mut *inbox, emptied)
    }
}

/// Where the passes leave their work.
#[derive(Clone)]
pub struct Sender(Arc<Mail>);

impl Sender {
    /// What a pass over everything wants. `None` when this replica does not
    /// lead.
    pub fn everything(&self, work: Option<Work>) {
        let mut inbox = self.0.inbox.lock().expect("status inbox lock");
        *inbox = Inbox { serial: inbox.serial + 1, everything: Some(work), ..Inbox::default() };
        self.0.wake.notify_one();
    }

    /// What a pass over changes wants, on top of what was wanted before.
    pub fn changes(&self, gateways: Vec<(GatewayPlan, Runtime)>, routes: Vec<RoutePlan>, gone: Vec<RouteKey>) {
        if gateways.is_empty() && routes.is_empty() && gone.is_empty() {
            return;
        }
        let mut inbox = self.0.inbox.lock().expect("status inbox lock");
        inbox.serial += 1;
        for (plan, runtime) in gateways {
            inbox.gateways.insert(key(plan.gateway.as_ref()), (plan, runtime));
        }
        for key in gone {
            inbox.routes.remove(&key);
            inbox.gone.push(key);
        }
        for plan in routes {
            inbox.routes.insert(key(plan.route.as_ref()), plan);
        }
        self.0.wake.notify_one();
    }
}

/// Gateway API features the controller implements, in the order the spec
/// requires: sorted by name. The conformance suite reads this list to decide
/// which tests to run. ListenerSet is named only where the cluster has it.
pub fn supported_features(listener_sets: bool) -> Vec<&'static str> {
    let mut features = vec![
        "Gateway",
        "GatewayAddressEmpty",
        "GatewayHTTPListenerIsolation",
        "GatewayHTTPSListenerDetectMisdirectedRequests",
        "GatewayInfrastructure",
        "GatewayPort8080",
        "HTTPRoute",
        "HTTPRoute303RedirectStatusCode",
        "HTTPRoute307RedirectStatusCode",
        "HTTPRoute308RedirectStatusCode",
        "HTTPRouteBackendProtocolH2C",
        "HTTPRouteBackendProtocolWebSocket",
        "HTTPRouteBackendRequestHeaderModification",
        "HTTPRouteBackendTimeout",
        "HTTPRouteBackendURLRewrite",
        "HTTPRouteCORS",
        "HTTPRouteDestinationPortMatching",
        "HTTPRouteHostRewrite",
        "HTTPRouteMethodMatching",
        "HTTPRouteNamedRouteRule",
        "HTTPRouteParentRefPort",
        "HTTPRoutePathRedirect",
        "HTTPRoutePathRewrite",
        "HTTPRoutePortRedirect",
        "HTTPRouteQueryParamMatching",
        "HTTPRouteRequestMirror",
        "HTTPRouteRequestMultipleMirrors",
        "HTTPRouteRequestPercentageMirror",
        "HTTPRouteRequestTimeout",
        "HTTPRouteResponseHeaderModification",
        "HTTPRouteRetryCodes",
        "HTTPRouteRetryConnectionError",
        "HTTPRouteSchemeRedirect",
        "ReferenceGrant",
    ];
    if listener_sets {
        features.push("ListenerSet");
        features.sort_unstable();
    }
    features
}

/// Starts the task that writes status.
pub fn start(client: Client, controller_name: String, features: Vec<&'static str>) -> Sender {
    let mail = Arc::new(Mail::default());
    let sender = Sender(mail.clone());
    tokio::spawn(async move {
        let writer = Writer { client, controller_name, features };
        let mut pending = Pending::default();
        let mut synced = Synced::new();
        let mut failed = false;
        loop {
            // With routes left over and nothing failed, it goes straight on.
            if failed || pending.routes.is_empty() {
                let retry = tokio::time::sleep(RETRY);
                tokio::select! {
                    () = mail.wake.notified() => {}
                    () = retry, if failed => {}
                }
            }
            let inbox = mail.take();
            let seen = inbox.serial;
            pending.take_in(inbox, &mut synced);
            failed = writer.write(&mut pending, &mut synced, &|| mail.serial() != seen).await;
        }
    });
    sender
}

/// The routes whose status is known to be what the plan wants: the route
/// object that has it, and the plan.
type Synced = HashMap<RouteKey, (Arc<HttpRoute>, Arc<Vec<ParentPlan>>)>;

/// What is still to write.
#[derive(Default)]
struct Pending {
    classes: Vec<ClassPlan>,
    gateways: HashMap<GatewayKey, (GatewayPlan, Runtime)>,
    routes: HashMap<RouteKey, RoutePlan>,
}

impl Pending {
    /// Takes in what the passes left. A route that `synced` knows needs no
    /// write.
    fn take_in(&mut self, inbox: Inbox, synced: &mut Synced) {
        let known = |synced: &Synced, key: &RouteKey, plan: &RoutePlan| {
            synced
                .get(key)
                .is_some_and(|(route, parents)| Arc::ptr_eq(route, &plan.route) && Arc::ptr_eq(parents, &plan.parents))
        };
        if let Some(work) = inbox.everything {
            *self = Self::default();
            let Some(Work { outcome, mut runtime }) = work else { return };
            self.classes = outcome.classes;
            for plan in outcome.gateways {
                let key = key(plan.gateway.as_ref());
                let runtime = runtime.remove(&key).unwrap_or_default();
                self.gateways.insert(key, (plan, runtime));
            }
            // Only the routes that are still there stay known.
            let mut still = Synced::with_capacity(outcome.routes.len());
            for plan in outcome.routes {
                let key = key(plan.route.as_ref());
                match synced.remove_entry(&key) {
                    Some((key, entry))
                        if Arc::ptr_eq(&entry.0, &plan.route) && Arc::ptr_eq(&entry.1, &plan.parents) =>
                    {
                        still.insert(key, entry);
                    }
                    _ => drop(self.routes.insert(key, plan)),
                }
            }
            *synced = still;
        }
        for key in inbox.gone {
            synced.remove(&key);
            self.routes.remove(&key);
        }
        self.gateways.extend(inbox.gateways);
        for (key, plan) in inbox.routes {
            if known(synced, &key, &plan) {
                self.routes.remove(&key);
            } else {
                self.routes.insert(key, plan);
            }
        }
    }
}

/// How one write went.
enum Done {
    /// The status is what the plan wants.
    AsWanted,
    /// Patched: the new version of the object comes back through the watch.
    Written,
    Failed,
    /// Not tried: a pass left newer work, which is taken in first.
    Left,
}

/// A conflict needs no action: the newer version is on its way through the
/// watch and gets its own pass. Neither does a resource that is gone.
fn report(kind: &str, name: String, result: kube::Result<bool>) -> Done {
    match result {
        Ok(true) => Done::AsWanted,
        Ok(false) => Done::Written,
        Err(kube::Error::Api(status)) if matches!(status.code, 404 | 409) => {
            tracing::debug!(kind, name, code = status.code, "status write skipped, the resource changed or is gone");
            Done::Written
        }
        Err(error) => {
            tracing::warn!(kind, name, %error, "writing status failed");
            Done::Failed
        }
    }
}

fn params() -> PatchParams {
    PatchParams::default()
}

fn name_of<K: kube::Resource>(resource: &K) -> String {
    format!("{}/{}", resource.namespace().unwrap_or_default(), resource.name_any())
}

struct Writer {
    client: Client,
    controller_name: String,
    features: Vec<&'static str>,
}

impl Writer {
    /// Writes what is pending, of the routes at most [`AT_ONCE`], and says
    /// whether a write failed. What is written leaves `pending`. Stops early
    /// when `newer` says that a pass left other work.
    async fn write(&self, pending: &mut Pending, synced: &mut Synced, newer: &(dyn Fn() -> bool + Sync)) -> bool {
        let mut failed = false;
        for class in std::mem::take(&mut pending.classes) {
            let done = report("GatewayClass", class.class.name_any(), self.write_class(&class).await);
            if matches!(done, Done::Failed) {
                failed = true;
                pending.classes.push(class);
            }
        }

        for (key, (plan, runtime)) in std::mem::take(&mut pending.gateways) {
            let done = report("Gateway", name_of(plan.gateway.as_ref()), self.write_gateway(&plan, &runtime).await);
            let mut again = matches!(done, Done::Failed);
            failed |= again;
            {
                let writes = (0..plan.sets.len()).map(|index| self.set_done(&plan, index, runtime.programmed, newer));
                let writes = futures::stream::iter(writes).buffer_unordered(CONCURRENCY);
                futures::pin_mut!(writes);
                while let Some(done) = writes.next().await {
                    failed |= matches!(done, Done::Failed);
                    again |= matches!(done, Done::Failed | Done::Left);
                }
            }
            // Newer work for this Gateway replaces it when it is taken in.
            if again {
                pending.gateways.insert(key, (plan, runtime));
            }
        }

        let some: Vec<RouteKey> = pending.routes.keys().take(AT_ONCE).cloned().collect();
        let routes: Vec<(RouteKey, RoutePlan)> =
            some.into_iter().filter_map(|key| pending.routes.remove_entry(&key)).collect();
        let mut again = vec![false; routes.len()];
        {
            let mut writes = Vec::with_capacity(routes.len());
            for (index, (_, plan)) in routes.iter().enumerate() {
                writes.push(self.route_done(index, plan, newer));
            }
            let writes = futures::stream::iter(writes).buffer_unordered(CONCURRENCY);
            futures::pin_mut!(writes);
            while let Some((index, done)) = writes.next().await {
                let (key, plan) = &routes[index];
                match done {
                    Done::AsWanted => drop(synced.insert(key.clone(), (plan.route.clone(), plan.parents.clone()))),
                    // The new version of the route comes back through the watch.
                    Done::Written => drop(synced.remove(key)),
                    Done::Failed => (failed, again[index]) = (true, true),
                    Done::Left => again[index] = true,
                }
            }
        }
        let left = routes.into_iter().zip(again).filter_map(|(route, again)| again.then_some(route));
        pending.routes.extend(left);
        failed
    }

    async fn route_done(&self, index: usize, plan: &RoutePlan, newer: &(dyn Fn() -> bool + Sync)) -> (usize, Done) {
        let done = if newer() {
            Done::Left
        } else {
            report("HTTPRoute", name_of(plan.route.as_ref()), self.write_route(plan).await)
        };
        (index, done)
    }

    async fn set_done(
        &self,
        plan: &GatewayPlan,
        index: usize,
        proxies_ready: bool,
        newer: &(dyn Fn() -> bool + Sync),
    ) -> Done {
        if newer() {
            return Done::Left;
        }
        let name = name_of(plan.sets[index].set.as_ref());
        report("ListenerSet", name, self.write_set(plan, index, proxies_ready).await)
    }

    /// Each write says whether the status was what the plan wants already.
    async fn write_class(&self, plan: &ClassPlan) -> kube::Result<bool> {
        let class = plan.class.as_ref();
        let status = class.status.clone().unwrap_or_default();
        let (conditions, mut changed) = merge(
            &status.conditions.unwrap_or_default(),
            class.metadata.generation,
            vec![Want::from("Accepted", "Accepted", plan.parameters.as_ref().copied())],
        );
        let published = status.supported_features.unwrap_or_default();
        changed |= !published.iter().map(|f| f.name.as_str()).eq(self.features.iter().copied());
        if changed {
            let features: Vec<Value> = self.features.iter().map(|name| json!({"name": name})).collect();
            let patch = json!({"status": {"conditions": conditions, "supportedFeatures": features}});
            Api::<GatewayClass>::all(self.client.clone())
                .patch_status(&class.name_any(), &params(), &Patch::Merge(patch))
                .await?;
        }
        Ok(!changed)
    }

    async fn write_gateway(&self, plan: &GatewayPlan, runtime: &Runtime) -> kube::Result<bool> {
        let gateway = plan.gateway.as_ref();
        let generation = gateway.metadata.generation;
        let status = gateway.status.clone().unwrap_or_default();
        let served = plan.listeners.iter().filter(|l| l.programmed()).count();
        let own: Vec<&ListenerPlan> = plan.listeners.iter().filter(|l| l.set.is_none()).collect();
        let own_served = own.iter().filter(|l| l.programmed()).count();

        let programmed = if served == 0 {
            Want::no("Programmed", "Invalid", "no listener can be served")
        } else if runtime.programmed {
            Want::yes("Programmed", "Programmed")
        } else {
            Want::no("Programmed", "Pending", "waiting for a proxy to become ready")
        };
        let accepted = if let Err(reason) = &plan.settings {
            Want::no("Accepted", reason.reason, reason.message.clone())
        } else if let Some(message) = &runtime.rejected {
            Want::no("Accepted", "InvalidParameters", format!("the cluster refused the generated resources: {message}"))
        } else if own_served < own.len() {
            Want {
                kind: "Accepted",
                status: served > 0,
                reason: "ListenersNotValid",
                message: format!("{} of {} listeners cannot be served", own.len() - own_served, own.len()),
            }
        } else {
            Want::yes("Accepted", "Accepted")
        };
        let (conditions, mut changed) =
            merge(&status.conditions.unwrap_or_default(), generation, vec![accepted, programmed]);

        let old_listeners = status.listeners.unwrap_or_default();
        changed |= old_listeners.len() != own.len();
        let listeners: Vec<Value> = own
            .iter()
            .map(|l| {
                let old = old_listeners.iter().find(|o| o.name == l.name);
                let old_kinds = old.map(|o| o.supported_kinds.iter().flatten().map(|k| k.kind.as_str()).collect());
                let (listener, listener_changed) = listener_status(
                    l,
                    generation,
                    old.map(|o| (o.conditions.as_slice(), o.attached_routes)),
                    old_kinds,
                    false,
                );
                changed |= listener_changed;
                listener
            })
            .collect();

        let old_addresses: Vec<(String, String)> = status
            .addresses
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.r#type.unwrap_or_else(|| "IPAddress".into()), a.value))
            .collect();
        changed |= old_addresses != runtime.addresses;
        let addresses: Vec<Value> =
            runtime.addresses.iter().map(|(kind, value)| json!({"type": kind, "value": value})).collect();

        let attached_sets = (0..plan.sets.len()).filter(|index| set_accepted(plan, *index)).count();
        let attached_sets = i32::try_from(attached_sets).unwrap_or(i32::MAX);
        changed |= status.attached_listener_sets.unwrap_or(0) != attached_sets;

        if changed {
            let mut status = json!({"conditions": conditions, "listeners": listeners, "addresses": addresses});
            // Left out where there never was one, for clusters whose Gateway has no such field.
            if attached_sets > 0 || gateway.status.as_ref().is_some_and(|s| s.attached_listener_sets.is_some()) {
                status["attachedListenerSets"] = json!(attached_sets);
            }
            let api = Api::<Gateway>::namespaced(self.client.clone(), &gateway.namespace().unwrap_or_default());
            api.patch_status(&gateway.name_any(), &params(), &status_patch(gateway, status)).await?;
        }
        Ok(!changed)
    }

    async fn write_set(&self, plan: &GatewayPlan, index: usize, proxies_ready: bool) -> kube::Result<bool> {
        let set = plan.sets[index].set.as_ref();
        let generation = set.metadata.generation;
        let status = set.status.clone().unwrap_or_default();

        let (accepted, programmed) = if !plan.sets[index].allowed {
            let message = "the Gateway does not take ListenerSets from this namespace";
            (Want::no("Accepted", "NotAllowed", message), Want::no("Programmed", "NotAllowed", message))
        } else if !set_accepted(plan, index) {
            let message = "none of the listeners can be served";
            (Want::no("Accepted", "ListenersNotValid", message), Want::no("Programmed", "ListenersNotValid", message))
        } else if proxies_ready {
            (Want::yes("Accepted", "Accepted"), Want::yes("Programmed", "Programmed"))
        } else {
            let pending = Want::no("Programmed", "Pending", "waiting for a proxy to become ready");
            (Want::yes("Accepted", "Accepted"), pending)
        };
        let (conditions, mut changed) =
            merge(&status.conditions.unwrap_or_default(), generation, vec![accepted, programmed]);

        let old_listeners = status.listeners.unwrap_or_default();
        let wanted: Vec<&ListenerPlan> = plan.listeners_of(index).collect();
        changed |= old_listeners.len() != wanted.len();
        let listeners: Vec<Value> = wanted
            .iter()
            .map(|l| {
                let old = old_listeners.iter().find(|o| o.name == l.name);
                let old_kinds = old.map(|o| o.supported_kinds.iter().flatten().map(|k| k.kind.as_str()).collect());
                let (listener, listener_changed) = listener_status(
                    l,
                    generation,
                    old.map(|o| (o.conditions.as_slice(), o.attached_routes)),
                    old_kinds,
                    true,
                );
                changed |= listener_changed;
                listener
            })
            .collect();

        if changed {
            let patch = status_patch(set, json!({"conditions": conditions, "listeners": listeners}));
            let api = Api::<ListenerSet>::namespaced(self.client.clone(), &set.namespace().unwrap_or_default());
            api.patch_status(&set.name_any(), &params(), &patch).await?;
        }
        Ok(!changed)
    }

    async fn write_route(&self, plan: &RoutePlan) -> kube::Result<bool> {
        let route = plan.route.as_ref();
        let Some(patch) = route_status(&self.controller_name, plan) else { return Ok(true) };
        let api = Api::<HttpRoute>::namespaced(self.client.clone(), &route.namespace().unwrap_or_default());
        api.patch_status(&route.name_any(), &params(), &status_patch(route, patch)).await?;
        Ok(false)
    }
}

/// Whether a ListenerSet counts as attached: the Gateway takes it and serves
/// at least one of its listeners.
fn set_accepted(plan: &GatewayPlan, index: usize) -> bool {
    plan.sets[index].allowed && plan.listeners_of(index).any(ListenerPlan::programmed)
}

/// The status entry of a listener and whether it differs from the old one,
/// given as its conditions and attached routes, and its supported kinds.
/// A ListenerSet's listener that lost a conflict is not accepted; a
/// Gateway's own is, and only says that it is in conflict.
fn listener_status(
    l: &ListenerPlan,
    generation: Option<i64>,
    old: Option<(&[Condition], i32)>,
    old_kinds: Option<Vec<&str>>,
    of_set: bool,
) -> (Value, bool) {
    let refuse = l.conflict.as_ref().filter(|_| of_set);
    let accepted = match refuse {
        Some(conflict) => Want::no("Accepted", conflict.reason, conflict.message.clone()),
        None => Want::from("Accepted", "Accepted", l.accepted.as_ref().copied()),
    };
    let programmed = match refuse {
        Some(conflict) => Want::no("Programmed", conflict.reason, conflict.message.clone()),
        None if l.programmed() => Want::yes("Programmed", "Programmed"),
        None => Want::no("Programmed", "Invalid", "the listener cannot be served, see the other conditions"),
    };
    let conflicted = match &l.conflict {
        Some(c) => Want { kind: "Conflicted", status: true, reason: c.reason, message: c.message.clone() },
        None => Want::no("Conflicted", "NoConflicts", ""),
    };
    let (conditions, mut changed) = merge(
        old.map_or(&[][..], |(conditions, _)| conditions),
        generation,
        vec![
            accepted,
            programmed,
            Want::from("ResolvedRefs", "ResolvedRefs", l.resolved_refs.as_ref().copied()),
            conflicted,
        ],
    );
    let kinds: &[&str] = if l.http_routes { &["HTTPRoute"] } else { &[] };
    changed |= old.is_none_or(|(_, attached)| attached != l.attached_routes) || old_kinds.as_deref() != Some(kinds);
    let status = json!({
        "name": l.name,
        "attachedRoutes": l.attached_routes,
        "supportedKinds": kinds.iter().map(|kind| json!({"group": GATEWAY_GROUP, "kind": kind})).collect::<Vec<_>>(),
        "conditions": conditions,
    });
    (status, changed)
}

fn same_parent(status: &HttpRouteStatusParentsParentRef, spec: &HttpRouteParentRefs) -> bool {
    status.name == spec.name
        && status.namespace == spec.namespace
        && status.section_name == spec.section_name
        && status.port == spec.port
        && status.kind == spec.kind
        && status.group == spec.group
}

/// The `status` a route should get, or `None` when it has it. The entries of
/// other controllers stay as they are.
fn route_status(controller_name: &str, plan: &RoutePlan) -> Option<Value> {
    let route = plan.route.as_ref();
    let parents = route.status.as_ref().map_or(&[][..], |s| s.parents.as_slice());
    let mine = || parents.iter().filter(|p| p.controller_name == controller_name);

    let mut changed = mine().count() != plan.parents.len();
    let mut wanted = Vec::with_capacity(plan.parents.len());
    for parent in plan.parents.iter() {
        let old = mine().find(|p| same_parent(&p.parent_ref, &parent.parent_ref));
        let (conditions, parent_changed) = merge(
            old.map_or(&[][..], |p| &p.conditions),
            route.metadata.generation,
            vec![
                Want::from("Accepted", "Accepted", parent.accepted.as_ref().copied()),
                Want::from("ResolvedRefs", "ResolvedRefs", parent.resolved_refs.as_ref().copied()),
            ],
        );
        changed |= parent_changed;
        wanted.push((parent, conditions));
    }
    if !changed {
        return None;
    }
    let mut entries: Vec<Value> =
        parents.iter().filter(|p| p.controller_name != controller_name).map(|p| json!(p)).collect();
    entries.extend(wanted.into_iter().map(|(parent, conditions)| {
        json!({"parentRef": parent.parent_ref, "controllerName": controller_name, "conditions": conditions})
    }));
    Some(json!({"parents": entries}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_features_are_sorted_and_named_once() {
        for listener_sets in [false, true] {
            let features = supported_features(listener_sets);
            assert!(features.windows(2).all(|pair| pair[0] < pair[1]), "{features:?}");
            for claimed in [
                "GatewayAddressEmpty",
                "GatewayHTTPListenerIsolation",
                "GatewayHTTPSListenerDetectMisdirectedRequests",
                "GatewayPort8080",
                "HTTPRoute303RedirectStatusCode",
                "HTTPRoute307RedirectStatusCode",
                "HTTPRoute308RedirectStatusCode",
                "HTTPRouteBackendProtocolH2C",
                "HTTPRouteBackendProtocolWebSocket",
                "HTTPRouteBackendRequestHeaderModification",
                "HTTPRouteBackendTimeout",
                "HTTPRouteBackendURLRewrite",
                "HTTPRouteCORS",
                "HTTPRouteDestinationPortMatching",
                "HTTPRouteHostRewrite",
                "HTTPRouteMethodMatching",
                "HTTPRouteNamedRouteRule",
                "HTTPRouteParentRefPort",
                "HTTPRoutePathRedirect",
                "HTTPRoutePathRewrite",
                "HTTPRoutePortRedirect",
                "HTTPRouteQueryParamMatching",
                "HTTPRouteRequestMirror",
                "HTTPRouteRequestMultipleMirrors",
                "HTTPRouteRequestPercentageMirror",
                "HTTPRouteRequestTimeout",
                "HTTPRouteResponseHeaderModification",
                "HTTPRouteRetryCodes",
                "HTTPRouteRetryConnectionError",
                "HTTPRouteSchemeRedirect",
            ] {
                assert!(features.contains(&claimed), "{claimed}");
            }
            assert_eq!(features.contains(&"ListenerSet"), listener_sets);
            // The most a GatewayClass status holds.
            assert!(features.len() <= 64, "{}", features.len());
        }
    }

    #[test]
    fn merge_reports_change_and_keeps_transition_time() {
        let (first, changed) = merge(&[], Some(1), vec![Want::yes("Accepted", "Accepted")]);
        assert!(changed);

        let (same, changed) = merge(&first, Some(1), vec![Want::yes("Accepted", "Accepted")]);
        assert!(!changed);
        assert_eq!(same[0].last_transition_time, first[0].last_transition_time);

        // A new generation is a change, but not a transition.
        let (bumped, changed) = merge(&first, Some(2), vec![Want::yes("Accepted", "Accepted")]);
        assert!(changed);
        assert_eq!(bumped[0].last_transition_time, first[0].last_transition_time);

        let (flipped, changed) = merge(&first, Some(2), vec![Want::no("Accepted", "Invalid", "bad")]);
        assert!(changed);
        assert_eq!(flipped[0].status, "False");
    }

    #[test]
    fn merge_keeps_conditions_of_other_owners() {
        let (mut existing, _) = merge(&[], Some(1), vec![Want::yes("Accepted", "Accepted")]);
        let foreign = Condition { type_: "example.com/Other".into(), ..existing[0].clone() };
        existing.push(foreign.clone());

        let (same, changed) = merge(&existing, Some(1), vec![Want::yes("Accepted", "Accepted")]);
        assert!(!changed);
        assert_eq!(same, existing);

        // A new generation updates ours and leaves the other one alone.
        let (bumped, changed) = merge(&existing, Some(2), vec![Want::yes("Accepted", "Accepted")]);
        assert!(changed);
        assert_eq!(bumped[0].observed_generation, Some(2));
        assert_eq!(bumped[1], foreign);
    }

    use crate::translate::tests::{CONTROLLER, from_all, from_json, gateway_taking_sets, listener_set, route, world};
    use crate::translate::translate;

    /// The route as the cluster returns it after `status` was written.
    fn with_status(plan: &RoutePlan, status: &Value) -> RoutePlan {
        let mut object = serde_json::to_value(plan.route.as_ref()).unwrap();
        object["status"] = status.clone();
        RoutePlan { route: from_json(object), parents: plan.parents.clone() }
    }

    #[test]
    fn the_writer_keeps_what_is_still_to_write() {
        let to_web =
            || json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "web", "port": 80}]}]});
        let w = world(vec![route("a", to_web()), route("b", to_web()), route("c", to_web())]);
        let pass = || Some(Work { outcome: translate(&w, CONTROLLER), runtime: HashMap::new() });
        let named = |name: &str| ("default".to_string(), name.to_string());
        let sorted = |routes: &HashMap<RouteKey, RoutePlan>| {
            let mut names: Vec<String> = routes.keys().map(|key| key.1.clone()).collect();
            names.sort();
            names.join(" ")
        };
        let sender = Sender(Arc::default());
        let mut pending = Pending::default();
        let mut synced = Synced::new();

        // A pass over everything wants all of it written.
        sender.everything(pass());
        assert_eq!(sender.0.serial(), 1);
        pending.take_in(sender.0.take(), &mut synced);
        assert_eq!((pending.classes.len(), pending.gateways.len(), sorted(&pending.routes).as_str()), (1, 1, "a b c"));

        // The writer got as far as "a" and "b", which had their status.
        for name in ["a", "b"] {
            let plan = pending.routes.remove(&named(name)).unwrap();
            synced.insert(named(name), (plan.route, plan.parents));
        }
        pending.classes.clear();
        pending.gateways.clear();

        // A pass over changes: "a" as it is known, "b" as a newer object, "c" gone, "d" new.
        let of = |synced: &Synced, name: &str| {
            let (route, parents) = &synced[&named(name)];
            RoutePlan { route: route.clone(), parents: parents.clone() }
        };
        let known = of(&synced, "a");
        let newer = RoutePlan { route: route("b", to_web()), ..of(&synced, "b") };
        let new = RoutePlan { route: route("d", to_web()), ..of(&synced, "a") };
        sender.changes(Vec::new(), vec![known, newer, new], vec![named("c")]);
        // Nothing to say is no news.
        sender.changes(Vec::new(), Vec::new(), Vec::new());
        assert_eq!(sender.0.serial(), 2);
        pending.take_in(sender.0.take(), &mut synced);
        assert_eq!(sorted(&pending.routes), "b d");
        assert!(pending.gateways.is_empty());

        // A route that goes after it was noted, and one that comes back after it went.
        let again = || RoutePlan { route: route("e", to_web()), parents: Arc::new(Vec::new()) };
        sender.changes(Vec::new(), vec![again()], Vec::new());
        sender.changes(Vec::new(), Vec::new(), vec![named("e"), named("b")]);
        sender.changes(Vec::new(), vec![RoutePlan { route: route("b", to_web()), ..again() }], Vec::new());
        pending.take_in(sender.0.take(), &mut synced);
        assert_eq!(sorted(&pending.routes), "b d");
        assert!(!synced.contains_key(&named("b")));

        // The next pass over everything replaces what was pending. It knows "a" only.
        let whole = pass().unwrap();
        let mut outcome = whole.outcome;
        outcome.routes.retain(|plan| plan.route.name_any() != "a");
        outcome.routes.push(of(&synced, "a"));
        sender.everything(Some(Work { outcome, runtime: HashMap::new() }));
        pending.take_in(sender.0.take(), &mut synced);
        assert_eq!(sorted(&pending.routes), "b c");
        assert_eq!(synced.keys().collect::<Vec<_>>(), [&named("a")]);
        assert_eq!((pending.classes.len(), pending.gateways.len()), (1, 1));

        // A replica that does not lead writes nothing.
        sender.changes(Vec::new(), vec![again()], Vec::new());
        sender.everything(None);
        pending.take_in(sender.0.take(), &mut synced);
        assert!(pending.classes.is_empty() && pending.gateways.is_empty() && pending.routes.is_empty());
    }

    #[test]
    fn a_route_is_patched_until_its_status_is_what_the_plan_wants() {
        let spec =
            json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "gone", "port": 80}]}]});
        let out = translate(&world(vec![route("web", spec)]), CONTROLLER);
        let plan = &out.routes[0];

        let status = route_status(CONTROLLER, plan).expect("a route without status needs one");
        let entry = &status["parents"][0];
        assert_eq!(entry["controllerName"], CONTROLLER);
        assert_eq!(entry["parentRef"]["name"], "edge");
        let conditions: Vec<_> =
            entry["conditions"].as_array().unwrap().iter().map(|c| (&c["type"], &c["status"], &c["reason"])).collect();
        assert_eq!(
            format!("{conditions:?}"),
            r#"[(String("Accepted"), String("True"), String("Accepted")), (String("ResolvedRefs"), String("False"), String("BackendNotFound"))]"#
        );
        let written = with_status(plan, &status);
        assert_eq!(route_status(CONTROLLER, &written), None);

        // What another controller wrote stays, and so does ours next to it.
        let mut shared = status.clone();
        let theirs = json!({"parentRef": {"name": "edge"}, "controllerName": "example.com/other", "conditions": []});
        shared["parents"].as_array_mut().unwrap().insert(0, theirs.clone());
        assert_eq!(route_status(CONTROLLER, &with_status(plan, &shared)), None);
        let theirs_only = with_status(plan, &json!({"parents": [theirs]}));
        let both = route_status(CONTROLLER, &theirs_only).unwrap();
        assert_eq!(both["parents"][0]["controllerName"], "example.com/other");
        assert_eq!(both["parents"][1]["controllerName"], CONTROLLER);

        // A route that is no longer ours loses our entry.
        let dropped = RoutePlan { route: written.route.clone(), parents: Arc::new(Vec::new()) };
        assert_eq!(route_status(CONTROLLER, &dropped), Some(json!({"parents": []})));
    }

    #[test]
    fn a_listener_of_a_set_that_lost_a_conflict_is_not_accepted() {
        let http =
            |name: &str, hostname: &str| json!({"name": name, "port": 80, "protocol": "HTTP", "hostname": hostname});
        let mut w = world(vec![]);
        w.gateways = vec![gateway_taking_sets(from_all(), http("http", "taken.example"))];
        w.listener_sets = vec![
            listener_set(
                "team-a",
                "mixed",
                "2026-01-01T00:00:00Z",
                json!([http("own", "own.example"), http("taken", "taken.example")]),
            ),
            listener_set("team-a", "lost", "2026-01-02T00:00:00Z", json!([http("own", "own.example")])),
        ];
        let out = translate(&w, CONTROLLER);
        let plan = &out.gateways[0];
        assert!(set_accepted(plan, 0));
        assert!(!set_accepted(plan, 1));

        let conditions = |listener: &ListenerPlan, of_set: bool| -> String {
            let (status, changed) = listener_status(listener, Some(1), None, None, of_set);
            assert!(changed);
            let conditions = status["conditions"].as_array().unwrap();
            let short: Vec<String> = conditions
                .iter()
                .map(|c| format!("{}={}/{}", c["type"], c["status"], c["reason"]).replace('"', ""))
                .collect();
            short.join(" ")
        };
        let listeners: Vec<&ListenerPlan> = plan.listeners_of(0).collect();
        assert_eq!(
            conditions(listeners[0], true),
            "Accepted=True/Accepted Programmed=True/Programmed ResolvedRefs=True/ResolvedRefs Conflicted=False/NoConflicts"
        );
        assert_eq!(
            conditions(listeners[1], true),
            "Accepted=False/HostnameConflict Programmed=False/HostnameConflict ResolvedRefs=True/ResolvedRefs \
             Conflicted=True/HostnameConflict"
        );
        // A Gateway's own listener in conflict stays accepted.
        assert!(conditions(listeners[1], false).starts_with("Accepted=True/Accepted Programmed=False/Invalid"));

        // The same status again is no change.
        let (status, _) = listener_status(listeners[0], Some(1), None, None, true);
        let old: Vec<Condition> = serde_json::from_value(status["conditions"].clone()).unwrap();
        assert!(!listener_status(listeners[0], Some(1), Some((&old, 0)), Some(vec!["HTTPRoute"]), true).1);
        assert!(listener_status(listeners[0], Some(1), Some((&old, 3)), Some(vec!["HTTPRoute"]), true).1);
    }
}
