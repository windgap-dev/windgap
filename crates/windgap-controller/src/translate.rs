//! Turns Gateway API resources into one snapshot per Gateway, plus the status
//! each resource should report. Pure: no Kubernetes calls, so it is unit tested.
//!
//! There are two kinds of pass, see [`Memo`]. One looks at every resource,
//! and translates a route again only when the route or something it reads
//! changed. The other looks only at the routes, Services and endpoints that
//! changed, and at the routes that use them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use gateway_api::gatewayclasses::GatewayClass;
use gateway_api::gateways::{
    Gateway, GatewayAllowedListenersNamespacesFrom as SetsFrom, GatewayListeners, GatewayListenersAllowedRoutes,
    GatewayListenersAllowedRoutesKinds, GatewayListenersAllowedRoutesNamespaces,
    GatewayListenersAllowedRoutesNamespacesFrom as From, GatewayListenersAllowedRoutesNamespacesSelector as Selector,
    GatewayListenersAllowedRoutesNamespacesSelectorMatchExpressions as SelectorExpression, GatewayListenersTls,
    GatewayListenersTlsCertificateRefs, GatewayListenersTlsMode,
};
use gateway_api::httproutes::{
    HttpRoute, HttpRouteParentRefs, HttpRouteRules, HttpRouteRulesBackendRefs,
    HttpRouteRulesBackendRefsFiltersType as BackendFilterType,
    HttpRouteRulesBackendRefsFiltersUrlRewritePathType as BackendRewritePathType, HttpRouteRulesFiltersCors,
    HttpRouteRulesFiltersRequestMirror, HttpRouteRulesFiltersRequestRedirectPathType as RedirectPathType,
    HttpRouteRulesFiltersType as FilterType, HttpRouteRulesFiltersUrlRewritePathType as RewritePathType,
    HttpRouteRulesMatches, HttpRouteRulesMatchesHeadersType, HttpRouteRulesMatchesPathType,
    HttpRouteRulesMatchesQueryParamsType,
};
use gateway_api::listenersets::{
    ListenerSet, ListenerSetListeners, ListenerSetListenersAllowedRoutesNamespacesFrom as SetRoutesFrom,
    ListenerSetListenersTlsMode,
};
use gateway_api::referencegrants::ReferenceGrant;
use http::{HeaderName, HeaderValue, StatusCode};
use k8s_openapi::api::core::v1::{Namespace, Secret, Service};
use k8s_openapi::api::discovery::v1::EndpointSlice;
use k8s_openapi::jiff::Timestamp;
use kube::ResourceExt;
use prost::Message;
use windgap_core as core;
use windgap_proto::v1alpha1 as pb;

use crate::certificate;
use crate::deploy::ADMIN_PORT;
use crate::fnv::{Fnv, fnv1a};
use crate::parameters::{self, Customization, Settings, WindgapParameters, WindgapParametersSpec};

pub const GATEWAY_GROUP: &str = "gateway.networking.k8s.io";
const SERVICE_NAME_LABEL: &str = "kubernetes.io/service-name";

/// The cluster state translation reads.
#[derive(Default)]
pub struct World {
    pub classes: Vec<Arc<GatewayClass>>,
    pub gateways: Vec<Arc<Gateway>>,
    pub listener_sets: Vec<Arc<ListenerSet>>,
    pub routes: Vec<Arc<HttpRoute>>,
    pub services: Vec<Arc<Service>>,
    pub slices: Vec<Arc<EndpointSlice>>,
    /// Only Secrets of type `kubernetes.io/tls`.
    pub secrets: Vec<Arc<Secret>>,
    pub grants: Vec<Arc<ReferenceGrant>>,
    pub namespaces: Vec<Arc<Namespace>>,
    pub parameters: Vec<Arc<WindgapParameters>>,
    /// The install's proxy settings, under those of any WindgapParameters.
    pub defaults: WindgapParametersSpec,
    /// Where `image` and `overlays` may be set.
    pub allow: Customization,
}

#[derive(Default)]
pub struct Outcome {
    /// GatewayClasses this controller owns.
    pub classes: Vec<ClassPlan>,
    pub gateways: Vec<GatewayPlan>,
    /// One entry per HTTPRoute in the cluster; `parents` is empty when none is ours.
    pub routes: Vec<RoutePlan>,
}

pub struct ClassPlan {
    pub class: Arc<GatewayClass>,
    /// Whether the class's `parametersRef` can be used.
    pub parameters: Result<(), Reason>,
}

#[derive(Clone)]
pub struct GatewayPlan {
    pub gateway: Arc<Gateway>,
    /// How to run the proxies. On an error the controller leaves the
    /// Gateway's Deployment as it is.
    pub settings: Result<Settings, Reason>,
    /// Its version is a hash of what it holds, so every replica of the
    /// controller gives the same content the same version.
    pub snapshot: core::Snapshot,
    /// The Gateway's own listeners, then those of its ListenerSets.
    pub listeners: Vec<ListenerPlan>,
    /// The ListenerSets that name this Gateway as their parent, in the order
    /// their listeners take precedence: oldest first.
    pub sets: Vec<SetPlan>,
    /// For each of `listeners`, its place in the snapshot when the proxy
    /// serves it.
    served: Vec<Option<usize>>,
    /// For each listener of the snapshot, what a pass over changes needs.
    lists: Vec<Listed>,
}

/// What the controller keeps about the routes of a snapshot's listener.
#[derive(Clone, Default)]
struct Listed {
    /// For each entry of the listener's routes, the route it is of. The
    /// entries are in the order of these.
    owners: Vec<Arc<RouteKey>>,
    /// A hash of the listener without its routes.
    frame: u64,
    /// The sum of what the entries weigh. With `frame` it makes the version.
    weight: u64,
}

impl Listed {
    /// Where the entries of a route start, or would go in.
    fn first(&self, key: &RouteKey) -> usize {
        self.owners.partition_point(|owner| **owner < *key)
    }
}

/// What orders the routes of a listener: the oldest first, then by namespace
/// and name. The Gateway API tie-break between equal matches.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RouteKey {
    created: Option<Timestamp>,
    namespace: Option<String>,
    name: Option<String>,
    /// A hash of the fields above.
    mark: u64,
}

impl RouteKey {
    fn of(metadata: &kube::api::ObjectMeta) -> Self {
        let created = metadata.creation_timestamp.as_ref().map(|time| time.0);
        let mut hash = Fnv::default();
        hash.number(created.map_or(0, |at| at.as_nanosecond() as u64));
        hash.text(metadata.namespace.as_deref().unwrap_or_default());
        hash.text(metadata.name.as_deref().unwrap_or_default());
        Self { created, namespace: metadata.namespace.clone(), name: metadata.name.clone(), mark: hash.0 }
    }
}

/// What an entry adds to the version of its snapshot: the rule, and its
/// place in the order, which is that of its route and then its own in it.
fn weigh(rule: u64, route: &RouteKey, index: usize) -> u64 {
    let mut hash = Fnv::default();
    hash.number(rule);
    hash.number(route.mark);
    hash.number(index as u64);
    hash.0
}

/// The version of a snapshot with these listeners.
fn version(lists: &[Listed]) -> String {
    let mut hash = Fnv::default();
    for listed in lists {
        hash.number(listed.frame);
        hash.number(listed.weight);
    }
    format!("{:016x}", hash.0)
}

/// A hash of a snapshot's listener without its routes.
fn frame(listener: &ListenerPlan) -> u64 {
    let mut hash = Fnv::default();
    hash.text(&listener.key);
    hash.number(u64::from(listener.port));
    hash.text(listener.hostname.as_deref().unwrap_or_default());
    match &listener.tls {
        Some(tls) => {
            hash.text(&tls.certificate);
            hash.text(&tls.private_key);
        }
        None => hash.number(0),
    }
    hash.0
}

#[derive(Clone)]
pub struct SetPlan {
    pub set: Arc<ListenerSet>,
    /// Whether the Gateway takes ListenerSets from the set's namespace. The
    /// listeners of a set it does not take are not in the plan.
    pub allowed: bool,
}

#[derive(Clone, PartialEq)]
pub struct ListenerPlan {
    /// The name routes use as `sectionName`.
    pub name: String,
    /// The ListenerSet the listener is of, as a position in the plan's
    /// `sets`. `None` for a listener of the Gateway itself.
    pub set: Option<usize>,
    pub port: u16,
    pub hostname: Option<String>,
    /// Why the listener cannot be configured at all.
    pub accepted: Result<(), Reason>,
    /// Set when an earlier listener already took this port and hostname, or
    /// uses the port with another protocol.
    pub conflict: Option<Reason>,
    /// Problems with the certificate or with `allowedRoutes.kinds`.
    pub resolved_refs: Result<(), Reason>,
    /// Whether HTTPRoutes may attach.
    pub http_routes: bool,
    pub https: bool,
    /// The certificate of an HTTPS listener, once it resolves.
    pub tls: Option<core::Tls>,
    pub attached_routes: i32,
    /// The namespaces routes may come from.
    routes_from: RoutesFrom,
    /// The listener's name in the snapshot, which no other listener of the
    /// Gateway and its ListenerSets has.
    key: String,
}

/// `allowedRoutes.namespaces` of a listener.
#[derive(Clone, PartialEq)]
enum RoutesFrom {
    /// Only the namespace of the Gateway or ListenerSet the listener is of.
    Same(String),
    All,
    Selector(Option<Selector>),
}

impl ListenerPlan {
    /// Routes can attach, even while the proxy cannot serve the listener.
    pub fn valid(&self) -> bool {
        self.accepted.is_ok() && self.conflict.is_none()
    }

    /// The proxy serves the listener.
    pub fn programmed(&self) -> bool {
        self.valid() && (!self.https || self.tls.is_some())
    }
}

pub struct RoutePlan {
    pub route: Arc<HttpRoute>,
    /// Shared with the pass before when nothing about them changed.
    pub parents: Arc<Vec<ParentPlan>>,
}

#[derive(Debug, PartialEq)]
pub struct ParentPlan {
    pub parent_ref: HttpRouteParentRefs,
    pub accepted: Result<(), Reason>,
    pub resolved_refs: Result<(), Reason>,
}

/// A condition reason from the Gateway API spec, with a message for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason {
    pub reason: &'static str,
    pub message: String,
}

impl Reason {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self { reason, message: message.into() }
    }
}

/// A Gateway port the proxy listens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Port {
    pub port: u16,
    pub tls: bool,
}

impl GatewayPlan {
    /// A plan with no route attached yet.
    pub fn new(
        gateway: Arc<Gateway>,
        settings: Result<Settings, Reason>,
        listeners: Vec<ListenerPlan>,
        sets: Vec<SetPlan>,
    ) -> Self {
        let snapshot = core::Snapshot::default();
        Self { gateway, settings, snapshot, listeners, sets, served: Vec::new(), lists: Vec::new() }
    }

    /// The plan without its snapshot: all that status reads.
    pub fn without_routes(&self) -> Self {
        Self::new(self.gateway.clone(), self.settings.clone(), self.listeners.clone(), self.sets.clone())
    }

    /// The ports of the listeners the proxy serves, in order.
    pub fn ports(&self) -> Vec<Port> {
        let mut ports: Vec<Port> =
            self.listeners.iter().filter(|l| l.programmed()).map(|l| Port { port: l.port, tls: l.https }).collect();
        ports.sort_unstable();
        ports.dedup();
        ports
    }

    /// The listeners of one of the plan's ListenerSets.
    pub fn listeners_of(&self, set: usize) -> impl Iterator<Item = &ListenerPlan> {
        self.listeners.iter().filter(move |l| l.set == Some(set))
    }
}

/// The port a proxy binds for a Gateway port. Proxies do not run as root, so
/// privileged ports are moved up; the Service maps them back.
pub fn bind_port(gateway_port: u16) -> u16 {
    if gateway_port < 1024 { gateway_port + 10_000 } else { gateway_port }
}

/// What the passes before worked out.
///
/// A pass over everything, [`translate_with`], takes a route's result from
/// here when the route is the same object and so is everything it read: the
/// listeners of its parents, the namespaces, the ReferenceGrants, and the
/// Services and EndpointSlices of its backends. "The same" is the same
/// allocation: the caches hand out a new one for every change of an object.
///
/// A pass over changes, [`Memo::changed`], goes on from what the last pass
/// left here: it translates the routes that changed and those that use a
/// Service or endpoints that did, and moves only their entries.
///
/// A result that is worked out again and comes out equal keeps the
/// allocations of the one before, so whoever compares two passes can do it
/// by address.
#[derive(Default)]
pub struct Memo {
    context: Context,
    /// By namespace and name.
    routes: HashMap<(String, String), Translated>,
    refs: Refs,
    pass: u64,
    /// Results made under an older number are worked out again.
    generation: u64,
    /// The plans of the last pass over everything, as the passes over
    /// changes left them.
    gateways: Vec<GatewayPlan>,
    parents: Parents,
    /// The names of the classes of this controller.
    classes: HashSet<String>,
    /// For each Service, the routes that name it.
    users: HashMap<(String, String), Vec<(String, String)>>,
    /// Set by a pass over everything: a pass over changes can go on from it.
    whole: bool,
}

impl Memo {
    /// Makes the next pass one over everything that works out every route again.
    pub fn invalidate(&mut self) {
        self.generation += 1;
        self.refs.certificates.get_mut().clear();
        self.whole = false;
    }

    /// The plans as they are now, in the order of the last [`Outcome`].
    pub fn gateways(&self) -> &[GatewayPlan] {
        &self.gateways
    }
}

/// What changed in the cluster since the last pass, by namespace and name.
#[derive(Default, Debug)]
pub struct Changes {
    /// Something a pass over changes cannot follow.
    pub everything: bool,
    pub gateways: HashSet<(String, String)>,
    pub routes: HashSet<(String, String)>,
    pub services: HashSet<(String, String)>,
    pub slices: HashSet<(String, String)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        let Self { everything, gateways, routes, services, slices } = self;
        !everything && gateways.is_empty() && routes.is_empty() && services.is_empty() && slices.is_empty()
    }
}

/// The cluster as a pass over changes reads it: one object at a time.
pub trait Cluster {
    fn gateway(&self, key: &(String, String)) -> Option<Arc<Gateway>>;
    fn route(&self, key: &(String, String)) -> Option<Arc<HttpRoute>>;
    fn service(&self, key: &(String, String)) -> Option<Arc<Service>>;
    fn slice(&self, key: &(String, String)) -> Option<Arc<EndpointSlice>>;
}

/// What a pass over changes did.
#[derive(Default)]
pub struct Delta {
    /// The change to a Gateway's snapshot, with the Gateway's place in
    /// [`Memo::gateways`].
    pub patches: Vec<(usize, core::Patch)>,
    /// The places of the Gateways whose status may be another now.
    pub gateways: Vec<usize>,
    /// The routes whose status may be another now.
    pub routes: Vec<RoutePlan>,
    /// The routes that are gone.
    pub gone: Vec<(String, String)>,
}

/// Above this many routes to translate, a pass over changes is not worth it
/// when they are more than a quarter of all routes.
const FEW: usize = 64;

/// Whether everything translation reads of a Gateway is the same in both.
fn same_but_status(a: &Gateway, b: &Gateway) -> bool {
    a.spec == b.spec
        && a.metadata.labels == b.metadata.labels
        && a.metadata.annotations == b.metadata.annotations
        && a.metadata.deletion_timestamp == b.metadata.deletion_timestamp
}

impl Memo {
    /// A pass over what changed. `None` when it takes a pass over
    /// everything: after a change to anything but routes, Services and
    /// endpoints, or to more of a Gateway than its status.
    pub fn changed(&mut self, changes: &Changes, cluster: &impl Cluster) -> Option<Delta> {
        if changes.everything || !self.whole {
            return None;
        }
        let mut delta = Delta::default();
        let mut status = BTreeSet::new();
        let mut refreshed = Vec::new();
        for key in &changes.gateways {
            match (self.parents.gateways.get(key), cluster.gateway(key)) {
                (None, None) => {}
                // Of another controller.
                (None, Some(gateway)) if !self.classes.contains(&gateway.spec.gateway_class_name) => {}
                (Some(place), Some(gateway)) if same_but_status(&self.gateways[*place].gateway, &gateway) => {
                    refreshed.push((*place, gateway));
                }
                _ => return None,
            }
        }
        for (place, gateway) in refreshed {
            self.gateways[place].gateway = gateway;
            status.insert(place);
        }

        // The Services and endpoints first, so that a route translated below
        // reads them as they are now.
        let mut dirty: BTreeSet<(String, String)> = changes.routes.iter().cloned().collect();
        for key in &changes.services {
            match cluster.service(key) {
                Some(service) => drop(self.refs.services.insert(key.clone(), service)),
                None => drop(self.refs.services.remove(key)),
            }
            dirty.extend(self.users.get(key).into_iter().flatten().cloned());
        }
        for key in &changes.slices {
            for service in self.refs.put_slice(key, cluster.slice(key)) {
                dirty.extend(self.users.get(&service).into_iter().flatten().cloned());
            }
        }
        if dirty.len() > FEW && dirty.len() * 4 > self.routes.len() {
            self.whole = false;
            return None;
        }

        // Translate, and note where everything that goes is while the lists
        // are still as the proxies have them.
        type Edits = (Vec<u32>, Vec<(u32, Arc<core::Route>)>);
        let mut edits: BTreeMap<(usize, usize), Edits> = BTreeMap::new();
        let mut turns = Vec::with_capacity(dirty.len());
        for id in dirty {
            let before = self.routes.get(&id);
            let now = cluster.route(&id).map(|route| {
                let mut translated = translate_route(&route, &self.gateways, &self.parents, &self.refs);
                translated.generation = self.generation;
                translated.pass = self.pass;
                translated.settle(before);
                translated
            });
            // The entries that stay: the same rule of the same route at the same listener.
            let mut stay = Vec::new();
            for (gateway, listener, rules) in before.iter().flat_map(|before| &before.attached) {
                let Some(place) = self.gateways[*gateway].served[*listener] else { continue };
                let start = self.gateways[*gateway].lists[place].first(&before.expect("has rules").key);
                for (index, rule) in rules.iter().enumerate() {
                    let stays = now.as_ref().is_some_and(|now| {
                        now.key == before.expect("has rules").key && now.has(*gateway, *listener, index, rule)
                    });
                    if stays {
                        stay.push((*gateway, *listener, index));
                    } else {
                        edits.entry((*gateway, place)).or_default().0.push((start + index) as u32);
                    }
                }
            }
            turns.push((id, now, stay));
        }

        // Take the old entries out, then put the new ones in.
        let mut counted: BTreeMap<(usize, usize), i32> = BTreeMap::new();
        for (id, _, _) in &turns {
            let Some(before) = self.routes.remove(id) else { continue };
            for (gateway, listener, rules) in &before.attached {
                *counted.entry((*gateway, *listener)).or_default() -= 1;
                let plan = &mut self.gateways[*gateway];
                let Some(place) = plan.served[*listener] else { continue };
                let listed = &mut plan.lists[place];
                let start = listed.first(&before.key);
                listed.owners.drain(start..start + rules.len());
                plan.snapshot.listeners[place].routes.drain(start..start + rules.len());
                for (index, rule) in rules.iter().enumerate() {
                    listed.weight = listed.weight.wrapping_sub(weigh(rule.hash, &before.key, index));
                }
            }
            for used in &before.services {
                if let Some(users) = self.users.get_mut(&used.key) {
                    users.retain(|user| user != id);
                    if users.is_empty() {
                        self.users.remove(&used.key);
                    }
                }
            }
        }
        let mut put = Vec::with_capacity(turns.len());
        for (id, now, stay) in turns {
            let Some(translated) = now else {
                delta.gone.push(id);
                continue;
            };
            for (gateway, listener, rules) in &translated.attached {
                *counted.entry((*gateway, *listener)).or_default() += 1;
                let plan = &mut self.gateways[*gateway];
                let Some(place) = plan.served[*listener] else { continue };
                let listed = &mut plan.lists[place];
                let start = listed.first(&translated.key);
                listed.owners.splice(start..start, rules.iter().map(|_| translated.key.clone()));
                plan.snapshot.listeners[place].routes.splice(start..start, rules.iter().map(|rule| rule.route.clone()));
                for (index, rule) in rules.iter().enumerate() {
                    listed.weight = listed.weight.wrapping_add(weigh(rule.hash, &translated.key, index));
                }
            }
            for used in &translated.services {
                self.users.entry(used.key.clone()).or_default().push(id.clone());
            }
            delta.routes.push(RoutePlan { route: translated.route.clone(), parents: translated.parents.clone() });
            self.routes.insert(id.clone(), translated);
            put.push((id, stay));
        }

        // Where everything that came is, now that the lists are as they will be.
        for (id, stay) in put {
            let translated = &self.routes[&id];
            for (gateway, listener, rules) in &translated.attached {
                let Some(place) = self.gateways[*gateway].served[*listener] else { continue };
                let start = self.gateways[*gateway].lists[place].first(&translated.key);
                for (index, rule) in rules.iter().enumerate() {
                    if !stay.contains(&(*gateway, *listener, index)) {
                        let at = (start + index) as u32;
                        edits.entry((*gateway, place)).or_default().1.push((at, rule.route.clone()));
                    }
                }
            }
        }

        let mut patches: BTreeMap<usize, Vec<core::RoutesPatch>> = BTreeMap::new();
        for ((gateway, place), (mut remove, mut put)) in edits {
            if remove.is_empty() && put.is_empty() {
                continue;
            }
            remove.sort_unstable();
            put.sort_unstable_by_key(|(at, _)| *at);
            patches.entry(gateway).or_default().push(core::RoutesPatch { listener: place as u32, remove, put });
        }
        for (gateway, routes) in patches {
            let plan = &mut self.gateways[gateway];
            let base = std::mem::replace(&mut plan.snapshot.version, version(&plan.lists));
            let version = plan.snapshot.version.clone();
            delta.patches.push((gateway, core::Patch { base, version, remove: Vec::new(), put: Vec::new(), routes }));
        }
        for ((gateway, listener), change) in counted {
            if change != 0 {
                self.gateways[gateway].listeners[listener].attached_routes += change;
                status.insert(gateway);
            }
        }
        delta.gateways = status.into_iter().collect();
        Some(delta)
    }
}

/// The certificate of a Secret, or what is wrong with it.
struct Parsed {
    /// Keeps the address from going to another Secret.
    _secret: Arc<Secret>,
    tls: Result<core::Tls, String>,
    /// The last pass that used it.
    pass: u64,
}

/// What every route's translation reads.
#[derive(Default)]
struct Context {
    gateways: Vec<Parent>,
    namespaces: Vec<Arc<Namespace>>,
    grants: Vec<Arc<ReferenceGrant>>,
}

/// A Gateway as routes see it.
#[derive(PartialEq)]
struct Parent {
    gateway: (String, String),
    /// Before any route attached.
    listeners: Vec<ListenerPlan>,
    sets: Vec<(String, String)>,
}

impl Context {
    fn of(world: &World, gateways: &[GatewayPlan]) -> Self {
        let mut namespaces = world.namespaces.clone();
        namespaces.sort_unstable_by_key(|namespace| Arc::as_ptr(namespace) as usize);
        let mut grants = world.grants.clone();
        grants.sort_unstable_by_key(|grant| Arc::as_ptr(grant) as usize);
        let gateways = gateways
            .iter()
            .map(|plan| Parent {
                gateway: key(plan.gateway.as_ref()),
                listeners: plan.listeners.clone(),
                sets: plan.sets.iter().map(|set| key(set.set.as_ref())).collect(),
            })
            .collect();
        Self { gateways, namespaces, grants }
    }

    fn same(&self, other: &Self) -> bool {
        self.gateways == other.gateways
            && same_objects(&self.namespaces, &other.namespaces)
            && same_objects(&self.grants, &other.grants)
    }
}

/// Whether two lists hold the same allocations in the same order.
fn same_objects<T>(a: &[Arc<T>], b: &[Arc<T>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b))
}

/// A rule of a route as it goes into a snapshot.
#[derive(Clone)]
struct Rule {
    route: Arc<core::Route>,
    /// A hash of `route`, set by [`Translated::settle`].
    hash: u64,
}

/// The result for one route.
struct Translated {
    route: Arc<HttpRoute>,
    key: Arc<RouteKey>,
    parents: Arc<Vec<ParentPlan>>,
    /// Gateway and listener, as positions in the outcome, with the rules
    /// that attached there.
    attached: Vec<(usize, usize, Vec<Rule>)>,
    /// The backends it read.
    services: Vec<ServiceUse>,
    /// The last pass that used it.
    pass: u64,
    generation: u64,
}

impl Translated {
    /// Finishes a new result: takes the allocations of `before` for
    /// everything that came out equal, and hashes the rules that are new.
    fn settle(&mut self, before: Option<&Translated>) {
        if let Some(before) = before {
            if *self.parents == *before.parents {
                self.parents = before.parents.clone();
            }
            if *self.key == *before.key {
                self.key = before.key.clone();
            }
        }
        for (gateway, listener, rules) in &mut self.attached {
            let before = before.and_then(|before| before.rules_at(*gateway, *listener)).unwrap_or_default();
            for (index, rule) in rules.iter_mut().enumerate() {
                match before.get(index) {
                    Some(same) if *same.route == *rule.route => *rule = same.clone(),
                    _ => rule.hash = fnv1a(&pb::Route::from(rule.route.as_ref()).encode_to_vec()),
                }
            }
        }
    }

    fn rules_at(&self, gateway: usize, listener: usize) -> Option<&[Rule]> {
        let same_place = self.attached.iter().find(|(g, l, _)| *g == gateway && *l == listener);
        same_place.map(|(_, _, rules)| rules.as_slice())
    }

    /// Whether this result has the allocation of `rule` at the same place.
    fn has(&self, gateway: usize, listener: usize, index: usize, rule: &Rule) -> bool {
        let here = self.rules_at(gateway, listener).and_then(|rules| rules.get(index));
        here.is_some_and(|here| Arc::ptr_eq(&here.route, &rule.route))
    }
}

/// A Service a route's backendRef names, as the translation found it.
struct ServiceUse {
    key: (String, String),
    service: Option<Arc<Service>>,
    slices: Vec<Arc<EndpointSlice>>,
}

impl ServiceUse {
    fn read(refs: &Refs, key: (String, String)) -> Self {
        let service = refs.services.get(&key).map(Arc::clone);
        let slices = refs.slices.get(&key).into_iter().flatten().map(Arc::clone).collect();
        Self { key, service, slices }
    }

    fn current(&self, refs: &Refs) -> bool {
        let slices = refs.slices.get(&self.key).map_or(&[][..], Vec::as_slice);
        let same_service = match (&self.service, refs.services.get(&self.key)) {
            (Some(before), Some(now)) => Arc::ptr_eq(before, now),
            (None, None) => true,
            _ => false,
        };
        same_service
            && self.slices.len() == slices.len()
            && self.slices.iter().zip(slices).all(|(before, now)| Arc::ptr_eq(before, now))
    }
}

/// Translates with nothing kept from an earlier pass.
#[cfg(test)]
pub fn translate(world: &World, controller_name: &str) -> Outcome {
    translate_with(world, controller_name, &mut Memo::default())
}

pub fn translate_with(world: &World, controller_name: &str, memo: &mut Memo) -> Outcome {
    let parameters: Parameters<'_> = world.parameters.iter().map(|p| (key(p.as_ref()), &p.spec)).collect();
    let mut class_layers = HashMap::new();
    let mut classes = Vec::new();
    for class in world.classes.iter().filter(|c| c.spec.controller_name == controller_name) {
        let layer = match &class.spec.parameters_ref {
            Some(r) => find_parameters(&parameters, &r.group, &r.kind, r.namespace.as_deref(), &r.name)
                .and_then(|spec| permitted(spec, true, world.allow).map(|()| Some(spec))),
            None => Ok(None),
        };
        classes.push(ClassPlan { class: class.clone(), parameters: layer.clone().map(|_| ()) });
        class_layers.insert(class.name_any(), layer);
    }
    let class_names: HashSet<String> = classes.iter().map(|c| c.class.name_any()).collect();
    memo.pass += 1;
    let refs = Refs::index(world, std::mem::take(memo.refs.certificates.get_mut()), memo.pass);

    // ListenerSets by the Gateway they name, oldest first.
    let mut sets: HashMap<(String, String), Vec<&Arc<ListenerSet>>> = HashMap::new();
    for set in &world.listener_sets {
        let parent = &set.spec.parent_ref;
        if parent.group.as_deref().unwrap_or(GATEWAY_GROUP) == GATEWAY_GROUP
            && parent.kind.as_deref().unwrap_or("Gateway") == "Gateway"
        {
            let namespace = parent.namespace.clone().or_else(|| set.namespace()).unwrap_or_default();
            sets.entry((namespace, parent.name.clone())).or_default().push(set);
        }
    }
    for of_gateway in sets.values_mut() {
        of_gateway.sort_by(|a, b| age_then_name(&a.metadata).cmp(&age_then_name(&b.metadata)));
    }

    let mut gateways: Vec<GatewayPlan> = world
        .gateways
        .iter()
        .filter(|g| class_names.contains(&g.spec.gateway_class_name))
        .map(|g| {
            let of_gateway = sets.get(&key(g.as_ref())).map_or(&[][..], Vec::as_slice);
            let (listeners, sets) = plan_listeners(g, of_gateway, &refs);
            let settings = settings(g, world, &class_layers[&g.spec.gateway_class_name], &parameters);
            GatewayPlan::new(g.clone(), settings, listeners, sets)
        })
        .collect();
    gateways.sort_by_key(|p| key(p.gateway.as_ref()));
    let mut parents = Parents::default();
    for (gateway_index, plan) in gateways.iter().enumerate() {
        parents.gateways.insert(key(plan.gateway.as_ref()), gateway_index);
        for (set_index, set) in plan.sets.iter().enumerate() {
            parents.sets.insert(key(set.set.as_ref()), (gateway_index, set_index));
        }
    }

    let context = Context::of(world, &gateways);
    if !memo.context.same(&context) {
        memo.generation += 1;
    }
    memo.context = context;

    // Oldest route first: the Gateway API tie-break between equal matches.
    let mut sorted: Vec<&Arc<HttpRoute>> = world.routes.iter().collect();
    sorted.sort_by(|a, b| age_then_name(&a.metadata).cmp(&age_then_name(&b.metadata)));

    // Routes are collected per (gateway, listener), then moved into snapshots.
    type Entries = (Vec<Arc<core::Route>>, Listed);
    let mut attached: BTreeMap<(usize, usize), Entries> = BTreeMap::new();
    let mut users: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    let mut routes = Vec::with_capacity(sorted.len());
    for route in sorted {
        let id = key(route.as_ref());
        let before = memo.routes.get(&id);
        let kept = before.is_some_and(|t| {
            t.generation == memo.generation
                && Arc::ptr_eq(&t.route, route)
                && t.services.iter().all(|used| used.current(&refs))
        });
        if !kept {
            let mut translated = translate_route(route, &gateways, &parents, &refs);
            translated.generation = memo.generation;
            translated.settle(before);
            memo.routes.insert(id.clone(), translated);
        }
        let translated = memo.routes.get_mut(&id).expect("just looked up or put in");
        translated.pass = memo.pass;
        for (gateway_index, listener_index, rules) in &translated.attached {
            gateways[*gateway_index].listeners[*listener_index].attached_routes += 1;
            let (entries, listed) = attached.entry((*gateway_index, *listener_index)).or_default();
            for (index, rule) in rules.iter().enumerate() {
                entries.push(rule.route.clone());
                listed.owners.push(translated.key.clone());
                listed.weight = listed.weight.wrapping_add(weigh(rule.hash, &translated.key, index));
            }
        }
        for used in &translated.services {
            users.entry(used.key.clone()).or_default().push(id.clone());
        }
        routes.push(RoutePlan { route: translated.route.clone(), parents: translated.parents.clone() });
    }
    if memo.routes.len() != routes.len() {
        let pass = memo.pass;
        memo.routes.retain(|_, translated| translated.pass == pass);
    }
    refs.certificates.borrow_mut().retain(|_, parsed| parsed.pass == memo.pass);

    for (gateway_index, plan) in gateways.iter_mut().enumerate() {
        plan.served = vec![None; plan.listeners.len()];
        for (listener_index, l) in plan.listeners.iter().enumerate().filter(|(_, l)| l.programmed()) {
            let (routes, mut listed) = attached.remove(&(gateway_index, listener_index)).unwrap_or_default();
            listed.frame = frame(l);
            plan.served[listener_index] = Some(plan.lists.len());
            plan.lists.push(listed);
            plan.snapshot.listeners.push(core::Listener {
                name: l.key.clone(),
                port: l.port,
                hostname: l.hostname.clone(),
                tls: l.tls.clone(),
                routes,
            });
        }
        plan.snapshot.version = version(&plan.lists);
    }

    memo.refs = refs;
    memo.parents = parents;
    memo.classes = class_names;
    memo.users = users;
    memo.gateways = gateways.clone();
    memo.whole = true;
    Outcome { classes, gateways, routes }
}

/// Where the Gateways and ListenerSets a route can name are in the outcome.
#[derive(Default)]
struct Parents {
    gateways: HashMap<(String, String), usize>,
    /// The Gateway of the set, and the set's position in that plan.
    sets: HashMap<(String, String), (usize, usize)>,
}

/// The order of precedence between objects of one kind: the oldest first,
/// then by namespace and name.
fn age_then_name(metadata: &kube::api::ObjectMeta) -> impl Ord + '_ {
    (metadata.creation_timestamp.as_ref().map(|t| &t.0), metadata.namespace.as_deref(), metadata.name.as_deref())
}

/// Translates one route against every parent of ours that it names.
fn translate_route(route: &Arc<HttpRoute>, gateways: &[GatewayPlan], parents: &Parents, refs: &Refs) -> Translated {
    let namespace = route.namespace().unwrap_or_default();
    let mut plans = Vec::new();
    let mut attached = Vec::new();
    for parent_ref in route.spec.parent_refs.iter().flatten() {
        if parent_ref.group.as_deref().unwrap_or(GATEWAY_GROUP) != GATEWAY_GROUP {
            continue;
        }
        let parent_key = (parent_ref.namespace.clone().unwrap_or_else(|| namespace.clone()), parent_ref.name.clone());
        let (gateway_index, set) = match parent_ref.kind.as_deref().unwrap_or("Gateway") {
            "Gateway" => match parents.gateways.get(&parent_key) {
                Some(gateway_index) => (*gateway_index, None),
                None => continue,
            },
            "ListenerSet" => match parents.sets.get(&parent_key) {
                Some((gateway_index, set_index)) => (*gateway_index, Some(*set_index)),
                None => continue,
            },
            _ => continue,
        };
        let (accepted, resolved_refs) = match attach(route, parent_ref, &gateways[gateway_index], set, refs) {
            Ok((per_listener, resolved_refs)) => {
                attached.extend(per_listener.into_iter().map(|(listener, rules)| {
                    let rules = rules.into_iter().map(|route| Rule { route, hash: 0 }).collect();
                    (gateway_index, listener, rules)
                }));
                (Ok(()), resolved_refs)
            }
            Err(reason) => (Err(reason), Ok(())),
        };
        plans.push(ParentPlan { parent_ref: parent_ref.clone(), accepted, resolved_refs });
    }

    // Every Service a rule names, for its requests or for their copies,
    // whether or not the rule could use it.
    let mut services = Vec::new();
    if !plans.is_empty() {
        let rules = || route.spec.rules.iter().flatten();
        let backends = rules().flat_map(|rule| rule.backend_refs.iter().flatten());
        let backends = backends.map(|to| (to.namespace.as_ref(), &to.name));
        let mirrors = rules().flat_map(|rule| rule.filters.iter().flatten());
        let mirrors = mirrors.filter_map(|filter| filter.request_mirror.as_ref());
        let mirrors = mirrors.map(|mirror| (mirror.backend_ref.namespace.as_ref(), &mirror.backend_ref.name));
        for (of, name) in backends.chain(mirrors) {
            let used = (of.cloned().unwrap_or_else(|| namespace.clone()), name.clone());
            if !services.iter().any(|known: &ServiceUse| known.key == used) {
                services.push(ServiceUse::read(refs, used));
            }
        }
    }
    let key = Arc::new(RouteKey::of(&route.metadata));
    Translated { route: route.clone(), key, parents: Arc::new(plans), attached, services, pass: 0, generation: 0 }
}

/// WindgapParameters by namespace and name.
type Parameters<'a> = HashMap<(String, String), &'a WindgapParametersSpec>;

fn find_parameters<'a>(
    parameters: &Parameters<'a>,
    group: &str,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
) -> Result<&'a WindgapParametersSpec, Reason> {
    let invalid = |message: String| Reason::new("InvalidParameters", message);
    if group != parameters::GROUP || kind != parameters::KIND {
        return Err(invalid(format!(
            "parametersRef must be a {}/{}, not {group}/{kind}",
            parameters::GROUP,
            parameters::KIND
        )));
    }
    let Some(namespace) = namespace else { return Err(invalid("parametersRef needs a namespace".into())) };
    let found = parameters.get(&(namespace.to_string(), name.to_string())).copied();
    found.ok_or_else(|| invalid(format!("WindgapParameters {namespace}/{name} not found")))
}

/// Refuses `image` and `overlays` where this install does not take them.
fn permitted(spec: &WindgapParametersSpec, of_class: bool, allow: Customization) -> Result<(), Reason> {
    let refused = match allow {
        Customization::Everywhere => false,
        Customization::ClassOnly => !of_class,
        Customization::Never => true,
    };
    if refused && spec.customizes() {
        let place = if of_class { "anywhere" } else { "in a Gateway's WindgapParameters" };
        return Err(Reason::new("InvalidParameters", format!("this install does not take image and overlays {place}")));
    }
    Ok(())
}

/// A Gateway's proxy settings: the defaults, then its class's parameters,
/// then its own.
fn settings(
    gateway: &Gateway,
    world: &World,
    class_layer: &Result<Option<&WindgapParametersSpec>, Reason>,
    parameters: &Parameters<'_>,
) -> Result<Settings, Reason> {
    let class_layer = class_layer.clone().map_err(|r| Reason::new(r.reason, format!("GatewayClass: {}", r.message)))?;
    let own = match gateway.spec.infrastructure.as_ref().and_then(|i| i.parameters_ref.as_ref()) {
        Some(r) => Some(find_parameters(parameters, &r.group, &r.kind, gateway.namespace().as_deref(), &r.name)?),
        None => None,
    };
    if let Some(own) = own {
        permitted(own, false, world.allow)?;
    }
    let layers: Vec<&WindgapParametersSpec> = [Some(&world.defaults), class_layer, own].into_iter().flatten().collect();
    parameters::resolve(&layers).map_err(|message| Reason::new("InvalidParameters", message))
}

pub fn key<K: kube::Resource>(resource: &K) -> (String, String) {
    (resource.namespace().unwrap_or_default(), resource.name_any())
}

/// The listeners of a Gateway and of the ListenerSets it takes, in their
/// order of precedence: the Gateway's own first, then set by set. A listener
/// that wants a port and hostname an earlier one has is in conflict.
fn plan_listeners(gateway: &Gateway, sets: &[&Arc<ListenerSet>], refs: &Refs) -> (Vec<ListenerPlan>, Vec<SetPlan>) {
    let gateway_namespace = gateway.namespace().unwrap_or_default();
    let mut taken = Taken { bound: HashMap::from([(bind_port(ADMIN_PORT), 0)]), ports: HashMap::new() };
    let owner = Owner { kind: "Gateway", namespace: &gateway_namespace, set: None };
    let mut listeners: Vec<ListenerPlan> =
        gateway.spec.listeners.iter().map(|l| plan_listener(l, &owner, &mut taken, refs)).collect();

    let mut plans = Vec::with_capacity(sets.len());
    for (position, set) in sets.iter().enumerate() {
        let namespace = set.namespace().unwrap_or_default();
        let allowed = refs.takes_sets_from(gateway, &namespace, &gateway_namespace);
        if allowed {
            let owner = Owner { kind: "ListenerSet", namespace: &namespace, set: Some((position, set.name_any())) };
            listeners.extend(
                set.spec.listeners.iter().map(|l| plan_listener(&as_gateway_listener(l), &owner, &mut taken, refs)),
            );
        }
        plans.push(SetPlan { set: Arc::clone(set), allowed });
    }
    (listeners, plans)
}

/// The ports and hostnames the listeners planned so far have.
struct Taken {
    /// Bind port to the Gateway port that took it.
    bound: HashMap<u16, u16>,
    /// Gateway port to its protocol and the hostnames taken on it.
    ports: HashMap<u16, (String, HashSet<Option<String>>)>,
}

/// The Gateway or ListenerSet a listener is of.
struct Owner<'a> {
    /// For ReferenceGrants.
    kind: &'static str,
    namespace: &'a str,
    /// The position and name of a ListenerSet.
    set: Option<(usize, String)>,
}

fn plan_listener(l: &GatewayListeners, owner: &Owner<'_>, taken: &mut Taken, refs: &Refs) -> ListenerPlan {
    let port = u16::try_from(l.port).unwrap_or_default();
    let hostname = l.hostname.as_deref().filter(|h| !h.is_empty());
    let https = l.protocol == "HTTPS";

    let accepted = if !https && l.protocol != "HTTP" {
        Err(Reason::new("UnsupportedProtocol", format!("protocol {} is not supported", l.protocol)))
    } else if port == 0 {
        Err(Reason::new("PortUnavailable", format!("port {} is out of range", l.port)))
    } else if *taken.bound.entry(bind_port(port)).or_insert(port) != port {
        Err(Reason::new("PortUnavailable", format!("port {port} is taken inside the proxy")))
    } else {
        Ok(())
    };

    let mut conflict = None;
    if accepted.is_ok() {
        let (protocol, hostnames) = taken.ports.entry(port).or_insert_with(|| (l.protocol.clone(), HashSet::new()));
        if *protocol != l.protocol {
            conflict = Some(Reason::new(
                "ProtocolConflict",
                format!("port {port} already serves {protocol} for another listener"),
            ));
        } else if !hostnames.insert(hostname.map(str::to_string)) {
            conflict = Some(Reason::new(
                "HostnameConflict",
                format!("another listener already uses port {port} with this hostname"),
            ));
        }
    } else if let Some((protocol, _)) = taken.ports.get(&port).filter(|(protocol, _)| *protocol != l.protocol) {
        // A protocol the proxy does not serve takes no port, but it cannot
        // have one that another protocol has.
        conflict = Some(Reason::new(
            "ProtocolConflict",
            format!("port {port} already serves {protocol} for another listener"),
        ));
    }

    let (http_routes, kinds) = allowed_kinds(l);
    let (tls, certificate) = match https.then(|| refs.certificate(l.tls.as_ref(), owner)) {
        Some(Ok(tls)) => (Some(tls), Ok(())),
        Some(Err(reason)) => (None, Err(reason)),
        None => (None, Ok(())),
    };
    let namespaces = l.allowed_routes.as_ref().and_then(|a| a.namespaces.as_ref());
    let routes_from = match namespaces.and_then(|n| n.from.as_ref()) {
        Some(From::All) => RoutesFrom::All,
        Some(From::Selector) => RoutesFrom::Selector(namespaces.and_then(|n| n.selector.clone())),
        Some(From::Same) | None => RoutesFrom::Same(owner.namespace.to_string()),
    };

    ListenerPlan {
        name: l.name.clone(),
        set: owner.set.as_ref().map(|(position, _)| *position),
        port,
        hostname: hostname.map(str::to_string),
        http_routes: http_routes && accepted.is_ok(),
        accepted,
        conflict,
        resolved_refs: certificate.and(kinds),
        https,
        tls,
        attached_routes: 0,
        routes_from,
        key: match &owner.set {
            Some((_, set)) => format!("{}/{set}/{}", owner.namespace, l.name),
            None => l.name.clone(),
        },
    }
}

/// A ListenerSet's listener in the form of a Gateway's: the two have the
/// same fields under different type names.
fn as_gateway_listener(l: &ListenerSetListeners) -> GatewayListeners {
    let allowed_routes = l.allowed_routes.as_ref().map(|allowed| GatewayListenersAllowedRoutes {
        kinds: allowed.kinds.as_ref().map(|kinds| {
            kinds
                .iter()
                .map(|k| GatewayListenersAllowedRoutesKinds { group: k.group.clone(), kind: k.kind.clone() })
                .collect()
        }),
        namespaces: allowed.namespaces.as_ref().map(|namespaces| GatewayListenersAllowedRoutesNamespaces {
            from: namespaces.from.as_ref().map(|from| match from {
                SetRoutesFrom::All => From::All,
                SetRoutesFrom::Selector => From::Selector,
                SetRoutesFrom::Same => From::Same,
            }),
            selector: namespaces.selector.as_ref().map(|selector| Selector {
                match_labels: selector.match_labels.clone(),
                match_expressions: selector.match_expressions.as_ref().map(|expressions| {
                    expressions
                        .iter()
                        .map(|e| SelectorExpression {
                            key: e.key.clone(),
                            operator: e.operator.clone(),
                            values: e.values.clone(),
                        })
                        .collect()
                }),
            }),
        }),
    });
    let tls = l.tls.as_ref().map(|tls| GatewayListenersTls {
        certificate_refs: tls.certificate_refs.as_ref().map(|refs| {
            refs.iter()
                .map(|r| GatewayListenersTlsCertificateRefs {
                    group: r.group.clone(),
                    kind: r.kind.clone(),
                    name: r.name.clone(),
                    namespace: r.namespace.clone(),
                })
                .collect()
        }),
        mode: tls.mode.as_ref().map(|mode| match mode {
            ListenerSetListenersTlsMode::Terminate => GatewayListenersTlsMode::Terminate,
            ListenerSetListenersTlsMode::Passthrough => GatewayListenersTlsMode::Passthrough,
        }),
        options: tls.options.clone(),
    });
    GatewayListeners {
        allowed_routes,
        hostname: l.hostname.clone(),
        name: l.name.clone(),
        port: l.port,
        protocol: l.protocol.clone(),
        tls,
    }
}

/// Whether HTTPRoutes may attach, and the problem with `allowedRoutes.kinds`, if any.
fn allowed_kinds(listener: &GatewayListeners) -> (bool, Result<(), Reason>) {
    let kinds = listener.allowed_routes.as_ref().and_then(|a| a.kinds.as_ref()).filter(|k| !k.is_empty());
    let Some(kinds) = kinds else { return (true, Ok(())) };
    let (supported, unsupported): (Vec<_>, Vec<_>) = kinds
        .iter()
        .partition(|k| k.kind == "HTTPRoute" && k.group.as_deref().unwrap_or(GATEWAY_GROUP) == GATEWAY_GROUP);
    let result = match unsupported.first() {
        Some(kind) => Err(Reason::new("InvalidRouteKinds", format!("route kind {} is not supported", kind.kind))),
        None => Ok(()),
    };
    (!supported.is_empty(), result)
}

type Attached = (Vec<(usize, Vec<Arc<core::Route>>)>, Result<(), Reason>);

/// Attaches a route to the listeners of one parent: a Gateway's own
/// listeners, or those of one of its ListenerSets.
fn attach(
    route: &HttpRoute,
    parent_ref: &HttpRouteParentRefs,
    plan: &GatewayPlan,
    set: Option<usize>,
    refs: &Refs,
) -> Result<Attached, Reason> {
    let namespace = route.namespace().unwrap_or_default();

    let candidates: Vec<(usize, &ListenerPlan)> = plan
        .listeners
        .iter()
        .enumerate()
        .filter(|(_, l)| {
            l.set == set
                && l.valid()
                && parent_ref.section_name.as_ref().is_none_or(|s| *s == l.name)
                && parent_ref.port.is_none_or(|p| p == i32::from(l.port))
        })
        .collect();
    if candidates.is_empty() {
        return Err(Reason::new("NoMatchingParent", "no listener matches the parentRef"));
    }

    let allowed: Vec<(usize, &ListenerPlan)> =
        candidates.into_iter().filter(|(_, l)| l.http_routes && refs.allows_namespace(l, &namespace)).collect();
    if allowed.is_empty() {
        return Err(Reason::new("NotAllowedByListeners", "no listener allows this route"));
    }

    let route_hostnames = route.spec.hostnames.clone().unwrap_or_default();
    let matched: Vec<(usize, Vec<String>)> = allowed
        .into_iter()
        .filter_map(|(i, l)| Some((i, intersect_hostnames(l.hostname.as_deref(), &route_hostnames)?)))
        .collect();
    if matched.is_empty() {
        return Err(Reason::new("NoMatchingListenerHostname", "no listener hostname matches the route hostnames"));
    }

    let mut resolved_refs = Ok(());
    let mut rules = Vec::new();
    for (rule_index, rule) in route.spec.rules.iter().flatten().enumerate() {
        let matches = rule_matches(rule)?;
        let filters = rule_filters(rule)?;
        let mut replaces_prefix = filters.replaces_prefix();
        let mut backends = Vec::new();
        // A redirect answers by itself.
        let backend_refs = rule.backend_refs.iter().flatten().filter(|_| filters.redirect.is_none());
        for backend_ref in backend_refs {
            let own = backend_filters(backend_ref)?;
            replaces_prefix |= own.replaces_prefix();
            let (name, resolved, endpoints, protocol) = match refs.backend(BackendRef::of(backend_ref), &namespace) {
                Ok((name, endpoints, protocol)) => (name, true, endpoints, protocol),
                Err(reason) => {
                    resolved_refs = resolved_refs.and(Err(reason));
                    (backend_ref.name.clone(), false, vec![], core::BackendProtocol::default())
                }
            };
            backends.push(core::Backend {
                name,
                weight: u32::try_from(backend_ref.weight.unwrap_or(1)).unwrap_or(0),
                resolved,
                endpoints,
                request_headers: own.request_headers,
                response_headers: own.response_headers,
                rewrite: own.rewrite,
                protocol,
            });
        }
        let mut mirrors = Vec::new();
        for mirror in &filters.mirrors {
            let (numerator, denominator) = mirror_share(mirror)?;
            let to = &mirror.backend_ref;
            let (group, kind, namespace_of) = (to.group.as_deref(), to.kind.as_deref(), to.namespace.as_deref());
            let to = BackendRef { group, kind, namespace: namespace_of, name: &to.name, port: to.port };
            // A mirror that cannot be found gets nothing: the route still serves.
            match refs.backend(to, &namespace) {
                Ok((name, endpoints, protocol)) => {
                    mirrors.push(core::Mirror { name, endpoints, protocol, numerator, denominator });
                }
                Err(reason) => resolved_refs = resolved_refs.and(Err(reason)),
            }
        }
        if replaces_prefix && matches.iter().any(|m| !matches!(m.path, core::PathMatch::Prefix(_))) {
            return Err(Reason::new(
                "UnsupportedValue",
                "replacePrefixMatch needs a rule whose matches are all path prefixes",
            ));
        }
        rules.push(core::Route {
            name: format!("{namespace}/{}/{rule_index}", route.name_any()),
            hostnames: vec![],
            matches,
            request_headers: filters.request_headers,
            response_headers: filters.response_headers,
            redirect: filters.redirect,
            rewrite: filters.rewrite,
            backends,
            timeouts: rule_timeouts(rule)?,
            retry: rule_retry(rule)?,
            cors: filters.cors,
            mirrors,
        });
    }

    let per_listener = matched
        .into_iter()
        .map(|(listener_index, hostnames)| {
            let routes = rules
                .iter()
                .map(|rule| Arc::new(core::Route { hostnames: hostnames.clone(), ..rule.clone() }))
                .collect();
            (listener_index, routes)
        })
        .collect();
    Ok((per_listener, resolved_refs))
}

/// Hostnames a route serves on a listener. `None` means they share no host;
/// `Some(vec![])` means every host.
fn intersect_hostnames(listener: Option<&str>, route: &[String]) -> Option<Vec<String>> {
    let Some(listener) = listener.filter(|l| !l.is_empty()) else {
        return Some(route.to_vec());
    };
    if route.is_empty() {
        return Some(vec![listener.to_string()]);
    }
    let both: Vec<String> = route.iter().filter_map(|r| intersect(listener, r)).collect();
    (!both.is_empty()).then_some(both)
}

fn intersect(a: &str, b: &str) -> Option<String> {
    match (a.strip_prefix('*'), b.strip_prefix('*')) {
        (None, None) => (a == b).then(|| a.to_string()),
        (Some(suffix), None) => (b.len() > suffix.len() && b.ends_with(suffix)).then(|| b.to_string()),
        (None, Some(suffix)) => (a.len() > suffix.len() && a.ends_with(suffix)).then(|| a.to_string()),
        // The longer wildcard is the narrower one.
        (Some(sa), Some(sb)) if sa.ends_with(sb) => Some(a.to_string()),
        (Some(sa), Some(sb)) if sb.ends_with(sa) => Some(b.to_string()),
        _ => None,
    }
}

fn unsupported(what: impl std::fmt::Display) -> Reason {
    Reason::new("UnsupportedValue", format!("{what} is not supported yet"))
}

/// The wait before the first new try when the route names none.
const RETRY_BACKOFF: Duration = Duration::from_millis(25);

/// A Gateway API duration such as `500ms` or `1m30s`. Zero is no limit.
fn duration(what: &str, value: &str) -> Result<Option<Duration>, Reason> {
    let parsed: gateway_api::Duration =
        value.parse().map_err(|_| Reason::new("UnsupportedValue", format!("{what}: {value:?} is not a duration")))?;
    let millis = u64::try_from(parsed.as_millis()).unwrap_or(u64::MAX);
    Ok((millis > 0).then(|| Duration::from_millis(millis)))
}

fn rule_timeouts(rule: &HttpRouteRules) -> Result<core::Timeouts, Reason> {
    let Some(timeouts) = &rule.timeouts else { return Ok(core::Timeouts::default()) };
    let read = |what, value: &Option<String>| value.as_deref().map_or(Ok(None), |v| duration(what, v));
    Ok(core::Timeouts {
        request: read("timeouts.request", &timeouts.request)?,
        backend_request: read("timeouts.backendRequest", &timeouts.backend_request)?,
    })
}

fn rule_retry(rule: &HttpRouteRules) -> Result<Option<core::Retry>, Reason> {
    let Some(retry) = &rule.retry else { return Ok(None) };
    // The CRD's default is one.
    let attempts = u32::try_from(retry.attempts.unwrap_or(1)).unwrap_or(0).min(core::Retry::MAX_ATTEMPTS);
    if attempts == 0 {
        return Ok(None);
    }
    let codes = retry.codes.iter().flatten().map(|code| match u16::try_from(*code) {
        Ok(code) if (400..600).contains(&code) => Ok(code),
        _ => Err(Reason::new("UnsupportedValue", format!("retry.codes: {code} is not a status to retry"))),
    });
    let backoff = match retry.backoff.as_deref() {
        Some(value) => duration("retry.backoff", value)?.unwrap_or_default(),
        None => RETRY_BACKOFF,
    };
    Ok(Some(core::Retry { codes: codes.collect::<Result<_, _>>()?, attempts, backoff }))
}

fn rule_matches(rule: &HttpRouteRules) -> Result<Vec<core::RouteMatch>, Reason> {
    let Some(matches) = rule.matches.as_ref().filter(|m| !m.is_empty()) else {
        return Ok(vec![core::RouteMatch::default()]);
    };
    matches.iter().map(rule_match).collect()
}

fn rule_match(m: &HttpRouteRulesMatches) -> Result<core::RouteMatch, Reason> {
    let value = m.path.as_ref().and_then(|p| p.value.clone()).unwrap_or_else(|| "/".into());
    let path = match m.path.as_ref().and_then(|p| p.r#type.as_ref()) {
        Some(HttpRouteRulesMatchesPathType::Exact) => core::PathMatch::Exact(value),
        Some(HttpRouteRulesMatchesPathType::PathPrefix) | None => core::PathMatch::Prefix(value),
        Some(HttpRouteRulesMatchesPathType::RegularExpression) => {
            core::path_regex(&value).map_err(|error| {
                Reason::new("UnsupportedValue", format!("the path expression {value:?} cannot be used: {error}"))
            })?;
            core::PathMatch::Regex(value)
        }
    };

    let mut query: Vec<core::QueryMatch> = Vec::new();
    for q in m.query_params.iter().flatten() {
        if matches!(q.r#type, Some(HttpRouteRulesMatchesQueryParamsType::RegularExpression)) {
            return Err(unsupported("a regular expression query parameter"));
        }
        // Of the entries with one name, the first counts.
        if query.iter().all(|seen| seen.name != q.name) {
            query.push(core::QueryMatch { name: q.name.clone(), value: q.value.clone() });
        }
    }

    let method = match &m.method {
        Some(method) => Some(enum_name(method).and_then(|m| m.parse().ok()).ok_or_else(|| unsupported("this method"))?),
        None => None,
    };

    let mut headers = Vec::new();
    for h in m.headers.iter().flatten() {
        if matches!(h.r#type, Some(HttpRouteRulesMatchesHeadersType::RegularExpression)) {
            return Err(unsupported("a regular expression header"));
        }
        headers.push(core::HeaderMatch { name: header_name(&h.name)?, value: h.value.clone() });
    }

    Ok(core::RouteMatch { path, method, headers, query })
}

/// The name a Gateway API enum has in YAML.
fn enum_name<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value).ok()?.as_str().map(str::to_string)
}

fn header_name(name: &str) -> Result<HeaderName, Reason> {
    name.parse().map_err(|_| Reason::new("UnsupportedValue", format!("invalid header name {name:?}")))
}

fn header(name: &str, value: &str) -> Result<(HeaderName, HeaderValue), Reason> {
    let parsed =
        value.parse().map_err(|_| Reason::new("UnsupportedValue", format!("invalid value for header {name}")))?;
    Ok((header_name(name)?, parsed))
}

/// What a route or a mirror names as a backend.
#[derive(Clone, Copy)]
struct BackendRef<'a> {
    group: Option<&'a str>,
    kind: Option<&'a str>,
    namespace: Option<&'a str>,
    name: &'a str,
    port: Option<i32>,
}

impl<'a> BackendRef<'a> {
    fn of(r: &'a HttpRouteRulesBackendRefs) -> Self {
        let (group, kind, namespace) = (r.group.as_deref(), r.kind.as_deref(), r.namespace.as_deref());
        Self { group, kind, namespace, name: &r.name, port: r.port }
    }
}

/// The filters of a rule, or of one of its backendRefs.
#[derive(Default)]
struct Filters<'a> {
    request_headers: core::HeaderModifier,
    response_headers: core::HeaderModifier,
    redirect: Option<core::Redirect>,
    rewrite: Option<core::Rewrite>,
    cors: Option<core::Cors>,
    /// The backends are looked up where the references are at hand.
    mirrors: Vec<&'a HttpRouteRulesFiltersRequestMirror>,
}

/// The CORS filter of a rule. The API server has checked the origins and
/// the methods.
fn cors(filter: &HttpRouteRulesFiltersCors) -> Result<core::Cors, Reason> {
    let names = |names: &Option<Vec<String>>| {
        let names = names.clone().unwrap_or_default();
        names.iter().filter(|name| *name != "*").try_for_each(|name| header_name(name).map(drop))?;
        Ok(names)
    };
    Ok(core::Cors {
        allow_origins: filter.allow_origins.clone().unwrap_or_default(),
        allow_credentials: filter.allow_credentials.unwrap_or_default(),
        allow_methods: filter.allow_methods.clone().unwrap_or_default(),
        allow_headers: names(&filter.allow_headers)?,
        expose_headers: names(&filter.expose_headers)?,
        max_age: filter.max_age.and_then(|seconds| u32::try_from(seconds).ok()).unwrap_or(CORS_MAX_AGE),
    })
}

/// Seconds a browser may keep the answer to a preflight when the filter
/// names none: the default of the Gateway API.
const CORS_MAX_AGE: u32 = 5;

/// The share of a route's requests that a mirror gets: so many of so many.
fn mirror_share(mirror: &HttpRouteRulesFiltersRequestMirror) -> Result<(u32, u32), Reason> {
    let (share, of) = match (&mirror.fraction, mirror.percent) {
        (Some(fraction), _) => (fraction.numerator, fraction.denominator.unwrap_or(100)),
        (None, Some(percent)) => (percent, 100),
        (None, None) => (1, 1),
    };
    match (u32::try_from(share), u32::try_from(of)) {
        (Ok(share), Ok(of)) if of > 0 && share <= of => Ok((share, of)),
        _ => Err(Reason::new("UnsupportedValue", format!("a mirror cannot get {share} of {of} requests"))),
    }
}

impl Filters<'_> {
    /// Whether a filter puts a new prefix in place of the matched one.
    fn replaces_prefix(&self) -> bool {
        let redirect = self.redirect.as_ref().and_then(|redirect| redirect.path.as_ref());
        let rewrite = self.rewrite.as_ref().and_then(|rewrite| rewrite.path.as_ref());
        redirect.into_iter().chain(rewrite).any(|path| matches!(path, core::PathModifier::Prefix(_)))
    }
}

/// The path of a redirect or of a rewrite.
fn path_modifier(
    prefix: bool,
    full: Option<&String>,
    replacement: Option<&String>,
) -> Result<core::PathModifier, Reason> {
    let value = if prefix { replacement } else { full }.cloned().unwrap_or_default();
    let is_path =
        value.starts_with('/') && !value.contains(['?', '#']) && value.parse::<http::uri::PathAndQuery>().is_ok();
    if !value.is_empty() && !is_path {
        return Err(Reason::new("UnsupportedValue", format!("{value:?} is not a path to send a request to")));
    }
    Ok(if prefix { core::PathModifier::Prefix(value) } else { core::PathModifier::Full(value) })
}

/// The filters of a backendRef: header changes and a rewrite.
fn backend_filters(backend_ref: &HttpRouteRulesBackendRefs) -> Result<Filters<'_>, Reason> {
    let mut filters = Filters::default();
    for filter in backend_ref.filters.iter().flatten() {
        match filter.r#type {
            BackendFilterType::RequestHeaderModifier => {
                let Some(modifier) = &filter.request_header_modifier else { continue };
                header_changes(
                    &mut filters.request_headers,
                    modifier.set.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.add.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.remove.iter().flatten(),
                )?;
            }
            BackendFilterType::ResponseHeaderModifier => {
                let Some(modifier) = &filter.response_header_modifier else { continue };
                header_changes(
                    &mut filters.response_headers,
                    modifier.set.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.add.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.remove.iter().flatten(),
                )?;
            }
            BackendFilterType::UrlRewrite => {
                let Some(r) = &filter.url_rewrite else { continue };
                let path = match &r.path {
                    Some(path) => Some(path_modifier(
                        path.r#type == BackendRewritePathType::ReplacePrefixMatch,
                        path.replace_full_path.as_ref(),
                        path.replace_prefix_match.as_ref(),
                    )?),
                    None => None,
                };
                filters.rewrite = Some(core::Rewrite { hostname: r.hostname.clone().filter(|h| !h.is_empty()), path });
            }
            ref other => {
                let name = enum_name(other).unwrap_or_else(|| "this".into());
                return Err(unsupported(format!("the {name} filter on a backendRef")));
            }
        }
    }
    Ok(filters)
}

/// Adds the changes of one header filter to `into`.
fn header_changes<'a>(
    into: &mut core::HeaderModifier,
    set: impl Iterator<Item = (&'a String, &'a String)>,
    add: impl Iterator<Item = (&'a String, &'a String)>,
    remove: impl Iterator<Item = &'a String>,
) -> Result<(), Reason> {
    for (name, value) in set {
        into.set.push(header(name, value)?);
    }
    for (name, value) in add {
        into.add.push(header(name, value)?);
    }
    for name in remove {
        into.remove.push(header_name(name)?);
    }
    Ok(())
}

fn rule_filters(rule: &HttpRouteRules) -> Result<Filters<'_>, Reason> {
    let mut filters = Filters::default();
    for filter in rule.filters.iter().flatten() {
        match filter.r#type {
            FilterType::RequestHeaderModifier => {
                let Some(modifier) = &filter.request_header_modifier else { continue };
                header_changes(
                    &mut filters.request_headers,
                    modifier.set.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.add.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.remove.iter().flatten(),
                )?;
            }
            FilterType::ResponseHeaderModifier => {
                let Some(modifier) = &filter.response_header_modifier else { continue };
                header_changes(
                    &mut filters.response_headers,
                    modifier.set.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.add.iter().flatten().map(|h| (&h.name, &h.value)),
                    modifier.remove.iter().flatten(),
                )?;
            }
            FilterType::RequestRedirect => {
                let Some(r) = &filter.request_redirect else { continue };
                let path = match &r.path {
                    Some(path) => Some(path_modifier(
                        path.r#type == RedirectPathType::ReplacePrefixMatch,
                        path.replace_full_path.as_ref(),
                        path.replace_prefix_match.as_ref(),
                    )?),
                    None => None,
                };
                let port = match r.port {
                    Some(port) => Some(u16::try_from(port).map_err(|_| unsupported(format!("redirect port {port}")))?),
                    None => None,
                };
                let code = r.status_code.unwrap_or(302);
                let status = u16::try_from(code)
                    .ok()
                    .and_then(|code| StatusCode::from_u16(code).ok())
                    .filter(StatusCode::is_redirection)
                    .ok_or_else(|| unsupported(format!("redirect status {code}")))?;
                filters.redirect = Some(core::Redirect {
                    scheme: r.scheme.as_ref().and_then(enum_name),
                    hostname: r.hostname.clone().filter(|h| !h.is_empty()),
                    port,
                    path,
                    status,
                });
            }
            FilterType::UrlRewrite => {
                let Some(r) = &filter.url_rewrite else { continue };
                let path = match &r.path {
                    Some(path) => Some(path_modifier(
                        path.r#type == RewritePathType::ReplacePrefixMatch,
                        path.replace_full_path.as_ref(),
                        path.replace_prefix_match.as_ref(),
                    )?),
                    None => None,
                };
                filters.rewrite = Some(core::Rewrite { hostname: r.hostname.clone().filter(|h| !h.is_empty()), path });
            }
            FilterType::Cors => filters.cors = filter.cors.as_ref().map(cors).transpose()?,
            FilterType::RequestMirror => filters.mirrors.extend(&filter.request_mirror),
            ref other => {
                let name = enum_name(other).unwrap_or_else(|| "this".into());
                return Err(unsupported(format!("the {name} filter")));
            }
        }
    }
    if filters.redirect.is_some() && filters.rewrite.is_some() {
        return Err(Reason::new("UnsupportedValue", "a rule cannot have both a redirect and a URL rewrite"));
    }
    Ok(filters)
}

/// Everything a Gateway or a route can point at, indexed for lookups. A pass
/// over everything makes it again; a pass over changes keeps it up to date
/// for Services and EndpointSlices.
#[derive(Default)]
struct Refs {
    services: HashMap<(String, String), Arc<Service>>,
    /// The slices of each Service, in an order that stays while they do.
    slices: HashMap<(String, String), Vec<Arc<EndpointSlice>>>,
    /// The Service each slice is filed under, by the slice's namespace and name.
    slice_owner: HashMap<(String, String), String>,
    secrets: HashMap<(String, String), Arc<Secret>>,
    /// Certificates parsed in this pass and the ones before, by the address
    /// of the Secret, which the entry keeps alive.
    certificates: std::cell::RefCell<HashMap<usize, Parsed>>,
    pass: u64,
    /// By the namespace the grant is in, which is the namespace it opens.
    grants: HashMap<String, Vec<Arc<ReferenceGrant>>>,
    namespaces: HashMap<String, Arc<Namespace>>,
}

/// One side of a reference between namespaces.
struct Object<'a> {
    group: &'a str,
    kind: &'a str,
    namespace: &'a str,
    name: &'a str,
}

impl Refs {
    fn index(world: &World, certificates: HashMap<usize, Parsed>, pass: u64) -> Self {
        let mut slices: HashMap<(String, String), Vec<Arc<EndpointSlice>>> = HashMap::new();
        let mut slice_owner = HashMap::new();
        for slice in &world.slices {
            if let Some(service) = slice.labels().get(SERVICE_NAME_LABEL) {
                slices.entry((slice.namespace().unwrap_or_default(), service.clone())).or_default().push(slice.clone());
                slice_owner.insert(key(slice.as_ref()), service.clone());
            }
        }
        for of_service in slices.values_mut() {
            of_service.sort_unstable_by_key(|slice| Arc::as_ptr(slice) as usize);
        }
        let mut grants: HashMap<String, Vec<Arc<ReferenceGrant>>> = HashMap::new();
        for grant in &world.grants {
            grants.entry(grant.namespace().unwrap_or_default()).or_default().push(grant.clone());
        }
        Self {
            services: world.services.iter().map(|s| (key(s.as_ref()), s.clone())).collect(),
            slices,
            slice_owner,
            secrets: world.secrets.iter().map(|s| (key(s.as_ref()), s.clone())).collect(),
            certificates: certificates.into(),
            pass,
            grants,
            namespaces: world.namespaces.iter().map(|n| (n.name_any(), n.clone())).collect(),
        }
    }

    /// Files a slice as it is now, or takes it out when it is gone. Returns
    /// the Services whose slices this changed.
    fn put_slice(&mut self, slice: &(String, String), now: Option<Arc<EndpointSlice>>) -> Vec<(String, String)> {
        let mut changed = Vec::new();
        if let Some(service) = self.slice_owner.remove(slice) {
            let service = (slice.0.clone(), service);
            if let Some(of_service) = self.slices.get_mut(&service) {
                of_service.retain(|known| known.metadata.name.as_deref() != Some(slice.1.as_str()));
                if of_service.is_empty() {
                    self.slices.remove(&service);
                }
            }
            changed.push(service);
        }
        if let Some(now) = now
            && let Some(name) = now.labels().get(SERVICE_NAME_LABEL).cloned()
        {
            let service = (slice.0.clone(), name.clone());
            let of_service = self.slices.entry(service.clone()).or_default();
            of_service.push(now);
            of_service.sort_unstable_by_key(|slice| Arc::as_ptr(slice) as usize);
            self.slice_owner.insert(slice.clone(), name);
            if !changed.contains(&service) {
                changed.push(service);
            }
        }
        changed
    }

    /// The labels of a namespace that has some.
    fn labels(&self, namespace: &str) -> Option<&BTreeMap<String, String>> {
        self.namespaces.get(namespace)?.metadata.labels.as_ref()
    }

    /// Whether `from` may point at `to`. Always true inside one namespace;
    /// across namespaces a ReferenceGrant next to `to` has to allow it.
    fn permits(&self, from: &Object<'_>, to: &Object<'_>) -> bool {
        if from.namespace == to.namespace {
            return true;
        }
        self.grants.get(to.namespace).into_iter().flatten().any(|grant| {
            let from_ok = grant
                .spec
                .from
                .iter()
                .any(|f| f.group == from.group && f.kind == from.kind && f.namespace == from.namespace);
            from_ok
                && grant.spec.to.iter().any(|t| {
                    t.group == to.group
                        && t.kind == to.kind
                        && t.name.as_deref().filter(|n| !n.is_empty()).is_none_or(|n| n == to.name)
                })
        })
    }

    /// The certificate an HTTPS listener serves: its first certificateRef.
    /// Every ref has to be valid.
    fn certificate(&self, tls: Option<&GatewayListenersTls>, owner: &Owner<'_>) -> Result<core::Tls, Reason> {
        let invalid = |message: String| Reason::new("InvalidCertificateRef", message);
        let Some(tls) = tls else {
            return Err(invalid("an HTTPS listener needs tls.certificateRefs".into()));
        };
        if matches!(tls.mode, Some(GatewayListenersTlsMode::Passthrough)) {
            return Err(invalid("an HTTPS listener cannot use TLS mode Passthrough".into()));
        }
        let mut certificates = Vec::new();
        for cert_ref in tls.certificate_refs.iter().flatten() {
            let group = cert_ref.group.as_deref().unwrap_or_default();
            let kind = cert_ref.kind.as_deref().unwrap_or("Secret");
            let name = cert_ref.name.as_str();
            if !group.is_empty() || kind != "Secret" {
                return Err(invalid(format!("certificate kind {group}/{kind} is not supported")));
            }
            let namespace = cert_ref.namespace.as_deref().unwrap_or(owner.namespace);
            let from = Object { group: GATEWAY_GROUP, kind: owner.kind, namespace: owner.namespace, name: "" };
            if !self.permits(&from, &Object { group: "", kind: "Secret", namespace, name }) {
                return Err(Reason::new(
                    "RefNotPermitted",
                    format!("no ReferenceGrant in {namespace} allows this {} to use Secret {name}", owner.kind),
                ));
            }
            let secret = self
                .secrets
                .get(&(namespace.to_string(), name.to_string()))
                .ok_or_else(|| invalid(format!("Secret {namespace}/{name} of type kubernetes.io/tls not found")))?;
            let mut known = self.certificates.borrow_mut();
            let parsed = known.entry(Arc::as_ptr(secret) as usize).or_insert_with(|| Parsed {
                _secret: Arc::clone(secret),
                tls: certificate::parse(secret),
                pass: self.pass,
            });
            parsed.pass = self.pass;
            let tls = parsed.tls.clone();
            certificates.push(tls.map_err(|error| invalid(format!("Secret {namespace}/{name}: {error}")))?);
        }
        certificates.into_iter().next().ok_or_else(|| invalid("tls.certificateRefs is empty".into()))
    }

    /// Whether a listener takes routes from `route_namespace`.
    fn allows_namespace(&self, listener: &ListenerPlan, route_namespace: &str) -> bool {
        match &listener.routes_from {
            RoutesFrom::All => true,
            RoutesFrom::Same(namespace) => route_namespace == namespace,
            RoutesFrom::Selector(selector) => {
                let labels = self.labels(route_namespace);
                selector.as_ref().zip(labels).is_some_and(|(selector, labels)| selects(selector, labels))
            }
        }
    }

    /// Whether a Gateway takes ListenerSets from `namespace`. It takes none
    /// unless `allowedListeners` says so.
    fn takes_sets_from(&self, gateway: &Gateway, namespace: &str, gateway_namespace: &str) -> bool {
        let namespaces = gateway.spec.allowed_listeners.as_ref().and_then(|a| a.namespaces.as_ref());
        match namespaces.and_then(|n| n.from.as_ref()) {
            Some(SetsFrom::All) => true,
            Some(SetsFrom::Same) => namespace == gateway_namespace,
            Some(SetsFrom::Selector) => {
                let selector = namespaces.and_then(|n| n.selector.as_ref()).map(|selector| Selector {
                    match_labels: selector.match_labels.clone(),
                    match_expressions: selector.match_expressions.as_ref().map(|expressions| {
                        expressions
                            .iter()
                            .map(|e| SelectorExpression {
                                key: e.key.clone(),
                                operator: e.operator.clone(),
                                values: e.values.clone(),
                            })
                            .collect()
                    }),
                });
                let labels = self.labels(namespace);
                selector.as_ref().zip(labels).is_some_and(|(selector, labels)| selects(selector, labels))
            }
            Some(SetsFrom::None) | None => false,
        }
    }

    fn backend(
        &self,
        backend_ref: BackendRef<'_>,
        route_namespace: &str,
    ) -> Result<(String, Vec<SocketAddr>, core::BackendProtocol), Reason> {
        let group = backend_ref.group.unwrap_or_default();
        let kind = backend_ref.kind.unwrap_or("Service");
        if !group.is_empty() || kind != "Service" {
            return Err(Reason::new("InvalidKind", format!("backend kind {group}/{kind} is not supported")));
        }
        let namespace = backend_ref.namespace.unwrap_or(route_namespace);
        let name = backend_ref.name;
        let from = Object { group: GATEWAY_GROUP, kind: "HTTPRoute", namespace: route_namespace, name: "" };
        if !self.permits(&from, &Object { group: "", kind: "Service", namespace, name }) {
            return Err(Reason::new(
                "RefNotPermitted",
                format!("no ReferenceGrant in {namespace} allows this route to use Service {name}"),
            ));
        }
        let not_found = |what: String| Reason::new("BackendNotFound", what);

        let Some(port) = backend_ref.port else {
            return Err(not_found(format!("backendRef {name} has no port")));
        };
        let service = self
            .services
            .get(&(namespace.to_string(), name.to_string()))
            .ok_or_else(|| not_found(format!("service {namespace}/{name} not found")))?;
        let service_port = service
            .spec
            .iter()
            .flat_map(|s| s.ports.iter().flatten())
            .find(|p| p.port == port)
            .ok_or_else(|| not_found(format!("service {namespace}/{name} has no port {port}")))?;
        let port_name = service_port.name.as_deref().unwrap_or_default();
        let protocol = match service_port.app_protocol.as_deref() {
            Some("kubernetes.io/h2c") => core::BackendProtocol::H2c,
            _ => core::BackendProtocol::Http1,
        };

        let mut endpoints = Vec::new();
        for slice in self.slices.get(&(namespace.to_string(), name.to_string())).into_iter().flatten() {
            let Some(target) = slice
                .ports
                .iter()
                .flatten()
                .find(|p| p.name.as_deref().unwrap_or_default() == port_name)
                .and_then(|p| u16::try_from(p.port?).ok())
            else {
                continue;
            };
            for endpoint in slice.endpoints.iter().flatten() {
                if endpoint.conditions.as_ref().and_then(|c| c.ready) == Some(false) {
                    continue;
                }
                // FQDN slices do not parse and are skipped.
                endpoints.extend(
                    endpoint
                        .addresses
                        .iter()
                        .filter_map(|a| a.parse::<IpAddr>().ok())
                        .map(|ip| SocketAddr::new(ip, target)),
                );
            }
        }
        endpoints.sort_unstable();
        endpoints.dedup();
        Ok((format!("{namespace}/{name}:{port}"), endpoints, protocol))
    }
}

/// Kubernetes label selector semantics. An empty selector selects everything.
fn selects(selector: &Selector, labels: &BTreeMap<String, String>) -> bool {
    let by_labels = selector.match_labels.iter().flatten().all(|(key, value)| labels.get(key) == Some(value));
    by_labels
        && selector.match_expressions.iter().flatten().all(|expression| {
            let value = labels.get(&expression.key);
            let listed = || value.is_some_and(|v| expression.values.iter().flatten().any(|listed| listed == v));
            match expression.operator.as_str() {
                "In" => listed(),
                "NotIn" => !listed(),
                "Exists" => value.is_some(),
                "DoesNotExist" => value.is_none(),
                _ => false,
            }
        })
}

#[cfg(test)]
pub mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::certificate::tests::{secret, self_signed};

    pub const CONTROLLER: &str = "windgap.dev/gateway-controller";

    pub fn from_json<T: serde::de::DeserializeOwned>(value: Value) -> Arc<T> {
        Arc::new(serde_json::from_value(value).expect("valid test resource"))
    }

    fn class(name: &str, controller: &str) -> Arc<GatewayClass> {
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "GatewayClass",
            "metadata": {"name": name},
            "spec": {"controllerName": controller},
        }))
    }

    fn gateway(listeners: Value) -> Arc<Gateway> {
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
            "metadata": {"name": "edge", "namespace": "default"},
            "spec": {"gatewayClassName": "windgap", "listeners": listeners},
        }))
    }

    fn route_in(namespace: &str, name: &str, spec: Value) -> Arc<HttpRoute> {
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
            "metadata": {"name": name, "namespace": namespace},
            "spec": spec,
        }))
    }

    pub fn route(name: &str, spec: Value) -> Arc<HttpRoute> {
        route_in("default", name, spec)
    }

    fn service(namespace: &str, name: &str) -> Arc<Service> {
        from_json(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": name, "namespace": namespace},
            "spec": {"ports": [{"name": "http", "port": 80, "targetPort": 8080}]},
        }))
    }

    fn slice(service: &str, endpoints: Value) -> Arc<EndpointSlice> {
        from_json(json!({
            "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
            "metadata": {"name": format!("{service}-abc"), "namespace": "default", "labels": {SERVICE_NAME_LABEL: service}},
            "addressType": "IPv4",
            "ports": [{"name": "http", "port": 8080}],
            "endpoints": endpoints,
        }))
    }

    fn namespace(name: &str, labels: Value) -> Arc<Namespace> {
        from_json(json!({"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": name, "labels": labels}}))
    }

    fn grant(namespace: &str, from: Value, to: Value) -> Arc<ReferenceGrant> {
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "ReferenceGrant",
            "metadata": {"name": "grant", "namespace": namespace},
            "spec": {"from": [from], "to": [to]},
        }))
    }

    pub fn world(routes: Vec<Arc<HttpRoute>>) -> World {
        World {
            classes: vec![class("windgap", CONTROLLER), class("other", "example.com/other")],
            gateways: vec![gateway(json!([{"name": "http", "port": 80, "protocol": "HTTP"}]))],
            routes,
            services: vec![service("default", "web")],
            slices: vec![slice(
                "web",
                json!([
                    {"addresses": ["10.0.0.2"], "conditions": {"ready": true}},
                    {"addresses": ["10.0.0.1"]},
                    {"addresses": ["10.0.0.3"], "conditions": {"ready": false}},
                ]),
            )],
            ..World::default()
        }
    }

    fn to_web() -> Value {
        json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "web", "port": 80}]}]})
    }

    fn https(extra: Value) -> Value {
        let mut listener = json!({"name": "https", "port": 443, "protocol": "HTTPS"});
        listener.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        listener
    }

    fn reason(result: &Result<(), Reason>) -> &'static str {
        result.as_ref().map_or_else(|r| r.reason, |()| "ok")
    }

    #[test]
    fn route_reaches_ready_endpoints_on_the_target_port() {
        let out = translate(&world(vec![route("web", to_web())]), CONTROLLER);

        assert_eq!(out.classes.len(), 1);
        let plan = &out.gateways[0];
        assert_eq!(plan.ports(), vec![Port { port: 80, tls: false }]);
        assert_eq!(plan.listeners[0].attached_routes, 1);

        let routes = &plan.snapshot.listeners[0].routes;
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name, "default/web/0");
        assert_eq!(routes[0].matches[0].path, core::PathMatch::Prefix("/".into()));
        let backend = &routes[0].backends[0];
        assert!(backend.resolved);
        assert_eq!(backend.endpoints, vec!["10.0.0.1:8080".parse().unwrap(), "10.0.0.2:8080".parse().unwrap()]);

        let parent = &out.routes[0].parents[0];
        assert_eq!(parent.accepted, Ok(()));
        assert_eq!(parent.resolved_refs, Ok(()));
    }

    #[test]
    fn missing_service_is_reported_and_kept_as_unresolved() {
        let out = translate(
            &world(vec![route(
                "web",
                json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "gone", "port": 80}]}]}),
            )]),
            CONTROLLER,
        );
        let parent = &out.routes[0].parents[0];
        assert_eq!(parent.accepted, Ok(()));
        assert_eq!(reason(&parent.resolved_refs), "BackendNotFound");
        assert!(!out.gateways[0].snapshot.listeners[0].routes[0].backends[0].resolved);
    }

    #[test]
    fn route_for_another_controller_is_ignored() {
        let mut w = world(vec![route("web", json!({"parentRefs": [{"name": "edge"}]}))]);
        w.classes = vec![class("windgap", "example.com/other")];
        let out = translate(&w, CONTROLLER);
        assert!(out.gateways.is_empty());
        assert!(out.routes[0].parents.is_empty());
    }

    #[test]
    fn section_name_and_unsupported_features_reject_a_route() {
        let out = translate(
            &world(vec![
                route("a", json!({"parentRefs": [{"name": "edge", "sectionName": "https"}]})),
                route(
                    "b",
                    json!({"parentRefs": [{"name": "edge"}], "rules": [{
                        "matches": [{"path": {"type": "RegularExpression", "value": "/a("}}],
                    }]}),
                ),
                route(
                    "c",
                    json!({"parentRefs": [{"name": "edge"}], "rules": [{
                        "filters": [{"type": "ExtensionRef", "extensionRef": {
                            "group": "example.com", "kind": "Thing", "name": "one",
                        }}],
                    }]}),
                ),
            ]),
            CONTROLLER,
        );
        assert_eq!(reason(&out.routes[0].parents[0].accepted), "NoMatchingParent");
        assert_eq!(reason(&out.routes[1].parents[0].accepted), "UnsupportedValue");
        assert_eq!(reason(&out.routes[2].parents[0].accepted), "UnsupportedValue");
        assert_eq!(out.gateways[0].listeners[0].attached_routes, 0);
    }

    #[test]
    fn a_parent_ref_port_picks_the_listeners_of_that_port() {
        let mut w = world(vec![
            route("on-80", json!({"parentRefs": [{"name": "edge", "port": 80}]})),
            route("on-8080", json!({"parentRefs": [{"name": "edge", "port": 8080}]})),
            route("section-and-port", json!({"parentRefs": [{"name": "edge", "sectionName": "http", "port": 8080}]})),
            route("no-such-port", json!({"parentRefs": [{"name": "edge", "port": 9000}]})),
        ]);
        w.gateways = vec![gateway(json!([
            {"name": "http", "port": 80, "protocol": "HTTP"},
            {"name": "other", "port": 8080, "protocol": "HTTP"},
        ]))];
        let out = translate(&w, CONTROLLER);

        let mut reasons: Vec<(String, &str)> =
            out.routes.iter().map(|plan| (plan.route.name_any(), reason(&plan.parents[0].accepted))).collect();
        reasons.sort_unstable();
        let wanted = [
            ("no-such-port", "NoMatchingParent"),
            ("on-80", "ok"),
            ("on-8080", "ok"),
            ("section-and-port", "NoMatchingParent"),
        ];
        assert_eq!(reasons, wanted.map(|(name, reason)| (name.to_string(), reason)));
        let attached: Vec<i32> = out.gateways[0].listeners.iter().map(|l| l.attached_routes).collect();
        assert_eq!(attached, [1, 1]);
    }

    #[test]
    fn timeouts_and_retries_of_a_rule_reach_the_proxy() {
        let rule = |extra: Value| {
            let mut rule = json!({"backendRefs": [{"name": "web", "port": 80}]});
            rule.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            route("r", json!({"parentRefs": [{"name": "edge"}], "rules": [rule]}))
        };
        let translated = |extra: Value| {
            let out = translate(&world(vec![rule(extra)]), CONTROLLER);
            assert_eq!(reason(&out.routes[0].parents[0].accepted), "ok");
            out.gateways[0].snapshot.listeners[0].routes[0].clone()
        };

        let plain = translated(json!({}));
        assert_eq!((plain.timeouts, plain.retry.clone()), (core::Timeouts::default(), None));

        let route = translated(json!({
            "timeouts": {"request": "1m30s", "backendRequest": "500ms"},
            "retry": {"codes": [502, 503], "attempts": 3, "backoff": "100ms"},
        }));
        assert_eq!(route.timeouts.request, Some(Duration::from_secs(90)));
        assert_eq!(route.timeouts.backend_request, Some(Duration::from_millis(500)));
        let retry = core::Retry { codes: vec![502, 503], attempts: 3, backoff: Duration::from_millis(100) };
        assert_eq!(route.retry, Some(retry));

        // Zero turns a timeout off, and zero attempts turn retries off.
        let off = translated(json!({"timeouts": {"request": "0s"}, "retry": {"attempts": 0, "codes": [500]}}));
        assert_eq!((off.timeouts.request, off.retry.clone()), (None, None));

        // Without numbers: one new try, on connection failures only.
        let bare = translated(json!({"retry": {}})).retry.clone().unwrap();
        assert_eq!((bare.attempts, bare.codes, bare.backoff), (1, vec![], RETRY_BACKOFF));

        // No more tries than the proxy makes, and no wait when the route says so.
        let many = translated(json!({"retry": {"attempts": 100_000, "backoff": "0s"}})).retry.clone().unwrap();
        assert_eq!((many.attempts, many.backoff), (core::Retry::MAX_ATTEMPTS, Duration::ZERO));

        // Values that cannot work reject the route.
        for bad in [
            json!({"timeouts": {"request": "soon"}}),
            json!({"timeouts": {"backendRequest": "1.5s"}}),
            json!({"retry": {"backoff": "fast"}}),
            json!({"retry": {"codes": [200]}}),
            json!({"retry": {"codes": [503, 600]}}),
            json!({"retry": {"codes": [-1]}}),
        ] {
            let out = translate(&world(vec![rule(bad.clone())]), CONTROLLER);
            assert_eq!(reason(&out.routes[0].parents[0].accepted), "UnsupportedValue", "{bad}");
            assert!(out.gateways[0].snapshot.listeners[0].routes.is_empty(), "{bad}");
        }
    }

    #[test]
    fn unsupported_protocols_and_conflicts_are_not_served() {
        let mut w = world(vec![]);
        w.gateways = vec![gateway(json!([
            {"name": "http", "port": 80, "protocol": "HTTP"},
            {"name": "tcp", "port": 1111, "protocol": "TCP"},
            {"name": "same-host", "port": 80, "protocol": "HTTP"},
            {"name": "other-host", "port": 80, "protocol": "HTTP", "hostname": "a.example"},
            {"name": "admin", "port": ADMIN_PORT, "protocol": "HTTP"},
        ]))];
        let plan = &translate(&w, CONTROLLER).gateways[0];
        let l = &plan.listeners;
        assert_eq!(plan.ports(), vec![Port { port: 80, tls: false }]);
        assert_eq!(reason(&l[1].accepted), "UnsupportedProtocol");
        assert!(!l[1].http_routes);
        assert_eq!(l[2].conflict.as_ref().unwrap().reason, "HostnameConflict");
        assert!(l[3].programmed());
        assert_eq!(reason(&l[4].accepted), "PortUnavailable");
        assert_eq!(plan.snapshot.listeners.len(), 2);
    }

    #[test]
    fn https_listener_serves_the_certificate_of_its_secret() {
        let (certificate, key) = self_signed("example.org");
        let mut w = world(vec![route("web", to_web())]);
        w.gateways = vec![gateway(json!([https(json!({"tls": {"certificateRefs": [{"name": "cert"}]}}))]))];
        w.secrets = vec![Arc::new(secret("default", "cert", &certificate, &key))];

        let plan = &translate(&w, CONTROLLER).gateways[0];
        assert_eq!(plan.ports(), vec![Port { port: 443, tls: true }]);
        assert_eq!(plan.listeners[0].resolved_refs, Ok(()));
        let listener = &plan.snapshot.listeners[0];
        assert_eq!(&*listener.tls.as_ref().unwrap().certificate, certificate);
        assert_eq!(listener.routes.len(), 1);
    }

    #[test]
    fn https_listener_without_a_usable_certificate_is_not_served_but_counts_routes() {
        let (certificate, key) = self_signed("example.org");
        let listener = |refs: Value| https(json!({"tls": {"certificateRefs": refs}}));
        let check = |listener: Value, secrets: Vec<Secret>, grants: Vec<Arc<ReferenceGrant>>| {
            let mut w = world(vec![route("web", to_web())]);
            w.gateways = vec![gateway(json!([listener]))];
            w.secrets = secrets.into_iter().map(Arc::new).collect();
            w.grants = grants;
            let out = translate(&w, CONTROLLER);
            let l = &out.gateways[0].listeners[0];
            assert_eq!(l.accepted, Ok(()));
            assert_eq!(l.attached_routes, 1);
            assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
            assert_eq!(l.programmed(), l.resolved_refs.is_ok());
            assert_eq!(out.gateways[0].snapshot.listeners.len(), usize::from(l.programmed()));
            reason(&l.resolved_refs)
        };
        let good = || secret("default", "cert", &certificate, &key);
        let elsewhere = || secret("certs", "cert", &certificate, &key);
        let from = json!({"group": GATEWAY_GROUP, "kind": "Gateway", "namespace": "default"});

        assert_eq!(check(listener(json!([{"name": "cert"}])), vec![], vec![]), "InvalidCertificateRef");
        assert_eq!(check(https(json!({})), vec![good()], vec![]), "InvalidCertificateRef");
        assert_eq!(
            check(listener(json!([{"name": "cert", "kind": "ConfigMap"}])), vec![good()], vec![]),
            "InvalidCertificateRef"
        );
        assert_eq!(
            check(listener(json!([{"name": "cert", "group": "example.com"}])), vec![good()], vec![]),
            "InvalidCertificateRef"
        );
        let broken = secret("default", "cert", "Hello world\n", "Hello world\n");
        assert_eq!(check(listener(json!([{"name": "cert"}])), vec![broken], vec![]), "InvalidCertificateRef");

        // Another namespace needs a grant, checked before the Secret is looked at.
        let other = || listener(json!([{"name": "cert", "namespace": "certs"}]));
        assert_eq!(check(other(), vec![elsewhere()], vec![]), "RefNotPermitted");
        assert_eq!(check(other(), vec![], vec![]), "RefNotPermitted");
        let to = |to: Value| vec![grant("certs", from.clone(), to)];
        assert_eq!(check(other(), vec![elsewhere()], to(json!({"group": "", "kind": "Secret"}))), "ok");
        assert_eq!(check(other(), vec![elsewhere()], to(json!({"group": "", "kind": "Secret", "name": "cert"}))), "ok");
        assert_eq!(
            check(other(), vec![elsewhere()], to(json!({"group": "", "kind": "Secret", "name": "another"}))),
            "RefNotPermitted"
        );
        assert_eq!(check(other(), vec![elsewhere()], to(json!({"group": "", "kind": "Service"}))), "RefNotPermitted");
        let wrong_from = json!({"group": GATEWAY_GROUP, "kind": "HTTPRoute", "namespace": "default"});
        let wrong = vec![grant("certs", wrong_from, json!({"group": "", "kind": "Secret"}))];
        assert_eq!(check(other(), vec![elsewhere()], wrong), "RefNotPermitted");
        let misplaced = vec![grant("default", from.clone(), json!({"group": "", "kind": "Secret"}))];
        assert_eq!(check(other(), vec![elsewhere()], misplaced), "RefNotPermitted");
    }

    #[test]
    fn allowed_route_kinds_are_checked() {
        let listener =
            |kinds: Value| json!({"name": "http", "port": 80, "protocol": "HTTP", "allowedRoutes": {"kinds": kinds}});
        let check = |kinds: Value| {
            let mut w = world(vec![route("web", to_web())]);
            w.gateways = vec![gateway(json!([listener(kinds)]))];
            let out = translate(&w, CONTROLLER);
            let l = &out.gateways[0].listeners[0];
            assert!(l.programmed());
            (l.http_routes, reason(&l.resolved_refs), reason(&out.routes[0].parents[0].accepted))
        };
        assert_eq!(check(json!([{"kind": "HTTPRoute"}])), (true, "ok", "ok"));
        assert_eq!(check(json!([{"kind": "HTTPRoute"}, {"kind": "Nope"}])), (true, "InvalidRouteKinds", "ok"));
        assert_eq!(check(json!([{"kind": "Nope"}])), (false, "InvalidRouteKinds", "NotAllowedByListeners"));
        assert_eq!(
            check(json!([{"kind": "HTTPRoute", "group": "example.com"}])),
            (false, "InvalidRouteKinds", "NotAllowedByListeners")
        );
    }

    #[test]
    fn namespaces_are_allowed_by_same_all_or_selector() {
        let check = |namespaces: Value| {
            let mut w = world(vec![route_in(
                "team-a",
                "web",
                json!({"parentRefs": [{"name": "edge", "namespace": "default"}]}),
            )]);
            w.gateways = vec![gateway(json!([{
                "name": "http", "port": 80, "protocol": "HTTP", "allowedRoutes": {"namespaces": namespaces},
            }]))];
            w.namespaces =
                vec![namespace("team-a", json!({"team": "a", "tier": "web"})), namespace("default", json!({}))];
            reason(&translate(&w, CONTROLLER).routes[0].parents[0].accepted)
        };
        let selector = |selector: Value| json!({"from": "Selector", "selector": selector});
        let expression = |operator: &str, values: Value| {
            selector(json!({"matchExpressions": [{"key": "team", "operator": operator, "values": values}]}))
        };

        assert_eq!(check(json!({"from": "Same"})), "NotAllowedByListeners");
        assert_eq!(check(json!({"from": "All"})), "ok");
        assert_eq!(check(selector(json!({"matchLabels": {"team": "a"}}))), "ok");
        assert_eq!(check(selector(json!({"matchLabels": {"team": "a", "tier": "db"}}))), "NotAllowedByListeners");
        assert_eq!(check(selector(json!({}))), "ok");
        assert_eq!(check(json!({"from": "Selector"})), "NotAllowedByListeners");
        assert_eq!(check(expression("In", json!(["a", "b"]))), "ok");
        assert_eq!(check(expression("In", json!(["b"]))), "NotAllowedByListeners");
        assert_eq!(check(expression("NotIn", json!(["b"]))), "ok");
        assert_eq!(check(expression("Exists", json!([]))), "ok");
        assert_eq!(check(expression("DoesNotExist", json!([]))), "NotAllowedByListeners");
    }

    #[test]
    fn backend_in_another_namespace_needs_a_grant() {
        let spec = json!({"parentRefs": [{"name": "edge"}], "rules": [{
            "backendRefs": [{"name": "api", "namespace": "apps", "port": 80}],
        }]});
        let check = |grants: Vec<Arc<ReferenceGrant>>| {
            let mut w = world(vec![route("web", spec.clone())]);
            w.services.push(service("apps", "api"));
            w.grants = grants;
            let out = translate(&w, CONTROLLER);
            assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
            let resolved = out.gateways[0].snapshot.listeners[0].routes[0].backends[0].resolved;
            (reason(&out.routes[0].parents[0].resolved_refs), resolved)
        };
        let from = json!({"group": GATEWAY_GROUP, "kind": "HTTPRoute", "namespace": "default"});

        assert_eq!(check(vec![]), ("RefNotPermitted", false));
        assert_eq!(
            check(vec![grant("apps", from.clone(), json!({"group": "", "kind": "Service", "name": "api"}))]),
            ("ok", true)
        );
        assert_eq!(
            check(vec![grant("apps", from.clone(), json!({"group": "", "kind": "Service", "name": "other"}))]),
            ("RefNotPermitted", false)
        );
        let other_namespace = json!({"group": GATEWAY_GROUP, "kind": "HTTPRoute", "namespace": "elsewhere"});
        assert_eq!(
            check(vec![grant("apps", other_namespace, json!({"group": "", "kind": "Service"}))]),
            ("RefNotPermitted", false)
        );
    }

    #[test]
    fn header_and_redirect_filters_are_translated() {
        let out = translate(
            &world(vec![route(
                "web",
                json!({"parentRefs": [{"name": "edge"}], "rules": [
                    {
                        "filters": [
                            {"type": "RequestHeaderModifier", "requestHeaderModifier": {
                                "set": [{"name": "X-Set", "value": "a"}],
                                "add": [{"name": "X-Add", "value": "b"}],
                                "remove": ["X-Remove"],
                            }},
                            {"type": "ResponseHeaderModifier", "responseHeaderModifier": {
                                "set": [{"name": "X-Answer", "value": "c"}],
                                "add": [{"name": "X-More", "value": "d"}],
                                "remove": ["Server"],
                            }},
                        ],
                        "backendRefs": [{"name": "web", "port": 80}],
                    },
                    {"filters": [{"type": "RequestRedirect", "requestRedirect": {
                        "scheme": "https", "hostname": "example.org", "port": 8443, "statusCode": 301,
                    }}]},
                    {"filters": [{"type": "RequestRedirect", "requestRedirect": {"hostname": "example.org"}}]},
                ]}),
            )]),
            CONTROLLER,
        );
        assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
        let routes = &out.gateways[0].snapshot.listeners[0].routes;

        let headers = &routes[0].request_headers;
        assert_eq!(headers.set, vec![("x-set".parse().unwrap(), "a".parse().unwrap())]);
        assert_eq!(headers.add, vec![("x-add".parse().unwrap(), "b".parse().unwrap())]);
        assert_eq!(headers.remove, vec!["x-remove".parse::<HeaderName>().unwrap()]);
        let answer = &routes[0].response_headers;
        assert_eq!(answer.set, vec![("x-answer".parse().unwrap(), "c".parse().unwrap())]);
        assert_eq!(answer.add, vec![("x-more".parse().unwrap(), "d".parse().unwrap())]);
        assert_eq!(answer.remove, vec!["server".parse::<HeaderName>().unwrap()]);
        assert_eq!(routes[1].response_headers, core::HeaderModifier::default());
        assert!(routes[0].redirect.is_none());

        assert_eq!(
            routes[1].redirect,
            Some(core::Redirect {
                scheme: Some("https".into()),
                hostname: Some("example.org".into()),
                port: Some(8443),
                path: None,
                status: StatusCode::MOVED_PERMANENTLY,
            })
        );
        assert_eq!(routes[2].redirect.as_ref().unwrap().status, StatusCode::FOUND);
        assert_eq!(routes[2].redirect.as_ref().unwrap().scheme, None);
    }

    #[test]
    fn query_matches_new_paths_and_rewrites_are_translated() {
        let out = translate(
            &world(vec![route(
                "web",
                json!({"parentRefs": [{"name": "edge"}], "rules": [
                    {
                        "matches": [{"queryParams": [
                            {"name": "animal", "value": "whale"},
                            {"name": "animal", "value": "dolphin"},
                            {"type": "Exact", "name": "barnyard", "value": "pig"},
                        ]}],
                        "backendRefs": [{"name": "web", "port": 80}],
                    },
                    {
                        "matches": [{"path": {"type": "PathPrefix", "value": "/old"}}],
                        "filters": [{"type": "RequestRedirect", "requestRedirect": {
                            "path": {"type": "ReplacePrefixMatch", "replacePrefixMatch": "/new"},
                        }}],
                    },
                    {
                        "matches": [{"path": {"type": "Exact", "value": "/login"}}],
                        "filters": [{"type": "RequestRedirect", "requestRedirect": {
                            "path": {"type": "ReplaceFullPath", "replaceFullPath": "/sign-in"}, "statusCode": 308,
                        }}],
                    },
                    {
                        "matches": [{"path": {"type": "PathPrefix", "value": "/api"}}],
                        "filters": [{"type": "URLRewrite", "urlRewrite": {
                            "hostname": "inside.example", "path": {"type": "ReplacePrefixMatch", "replacePrefixMatch": ""},
                        }}],
                        "backendRefs": [{"name": "web", "port": 80}],
                    },
                    {
                        "matches": [{"path": {"type": "Exact", "value": "/health"}}],
                        "filters": [{"type": "URLRewrite", "urlRewrite": {
                            "path": {"type": "ReplaceFullPath", "replaceFullPath": "/healthz"},
                        }}],
                        "backendRefs": [{"name": "web", "port": 80}],
                    },
                ]}),
            )]),
            CONTROLLER,
        );
        assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
        let routes = &out.gateways[0].snapshot.listeners[0].routes;

        // Of two entries for one name, the first counts.
        let query = |name: &str, value: &str| core::QueryMatch { name: name.into(), value: value.into() };
        assert_eq!(routes[0].matches[0].query, vec![query("animal", "whale"), query("barnyard", "pig")]);

        let redirect = |index: usize| routes[index].redirect.clone().unwrap();
        assert_eq!(redirect(1).path, Some(core::PathModifier::Prefix("/new".into())));
        assert_eq!(redirect(1).status, StatusCode::FOUND);
        assert_eq!(redirect(2).path, Some(core::PathModifier::Full("/sign-in".into())));
        assert_eq!(redirect(2).status, StatusCode::PERMANENT_REDIRECT);

        let both = core::Rewrite {
            hostname: Some("inside.example".into()),
            path: Some(core::PathModifier::Prefix(String::new())),
        };
        assert_eq!(routes[3].rewrite, Some(both));
        assert_eq!(routes[3].backends.len(), 1);
        let path_only = core::Rewrite { hostname: None, path: Some(core::PathModifier::Full("/healthz".into())) };
        assert_eq!(routes[4].rewrite, Some(path_only));
        assert!(routes[0].rewrite.is_none() && routes[3].redirect.is_none());
    }

    #[test]
    fn the_filters_of_a_backend_ref_are_for_its_requests_only() {
        let out = translate(
            &world(vec![route(
                "web",
                json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [
                    {"name": "web", "port": 80, "filters": [
                        {"type": "RequestHeaderModifier", "requestHeaderModifier": {
                            "set": [{"name": "X-Backend", "value": "one"}], "remove": ["X-Debug"],
                        }},
                        {"type": "ResponseHeaderModifier", "responseHeaderModifier": {
                            "add": [{"name": "X-Served-By", "value": "one"}],
                        }},
                    ]},
                    {"name": "web", "port": 80, "filters": [{"type": "URLRewrite", "urlRewrite": {
                        "hostname": "two.example", "path": {"type": "ReplacePrefixMatch", "replacePrefixMatch": "/two"},
                    }}]},
                    {"name": "missing", "port": 80, "filters": [
                        {"type": "RequestHeaderModifier", "requestHeaderModifier": {"add": [{"name": "X-A", "value": "b"}]}},
                    ]},
                ]}]}),
            )]),
            CONTROLLER,
        );
        assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
        let backends = &out.gateways[0].snapshot.listeners[0].routes[0].backends;
        assert_eq!(backends[0].request_headers.set, vec![("x-backend".parse().unwrap(), "one".parse().unwrap())]);
        assert_eq!(backends[0].request_headers.remove, vec!["x-debug".parse::<HeaderName>().unwrap()]);
        assert_eq!(backends[0].response_headers.add, vec![("x-served-by".parse().unwrap(), "one".parse().unwrap())]);
        assert_eq!(backends[0].rewrite, None);
        assert_eq!(backends[1].request_headers, core::HeaderModifier::default());
        assert_eq!(backends[1].response_headers, core::HeaderModifier::default());
        let rewrite = core::Rewrite {
            hostname: Some("two.example".into()),
            path: Some(core::PathModifier::Prefix("/two".into())),
        };
        assert_eq!(backends[1].rewrite, Some(rewrite));
        // A backend that does not resolve keeps what its filters say.
        assert!(!backends[2].resolved);
        assert_eq!(backends[2].request_headers.add.len(), 1);
        // The route's own header changes are another thing.
        assert_eq!(out.gateways[0].snapshot.listeners[0].routes[0].request_headers, core::HeaderModifier::default());
    }

    #[test]
    fn cors_mirrors_and_the_protocol_of_a_port_are_translated() {
        let mirror = |name: &str, share: Value| {
            let mut filter =
                json!({"type": "RequestMirror", "requestMirror": {"backendRef": {"name": name, "port": 80}}});
            filter["requestMirror"].as_object_mut().unwrap().extend(share.as_object().unwrap().clone());
            filter
        };
        let mut w = world(vec![route(
            "web",
            json!({"parentRefs": [{"name": "edge"}], "rules": [{
                "filters": [
                    {"type": "CORS", "cors": {
                        "allowOrigins": ["https://*.example.com"], "allowMethods": ["GET", "PUT"],
                        "allowHeaders": ["X-Ask"], "exposeHeaders": ["*"], "allowCredentials": true,
                    }},
                    mirror("shadow", json!({})),
                    mirror("shadow", json!({"percent": 30})),
                    mirror("shadow", json!({"fraction": {"numerator": 1, "denominator": 4}})),
                    mirror("missing", json!({})),
                ],
                "backendRefs": [{"name": "web", "port": 80}],
            }]}),
        )]);
        w.services.push(from_json(json!({
            "apiVersion": "v1", "kind": "Service",
            "metadata": {"name": "shadow", "namespace": "default"},
            "spec": {"ports": [{"name": "http", "port": 80, "targetPort": 8080, "appProtocol": "kubernetes.io/h2c"}]},
        })));
        w.slices.push(slice("shadow", json!([{"addresses": ["10.0.1.1"]}])));
        let out = translate(&w, CONTROLLER);

        // A mirror that is not found gets nothing, and the route says so.
        let parent = &out.routes[0].parents[0];
        assert_eq!(parent.accepted, Ok(()));
        assert_eq!(reason(&parent.resolved_refs), "BackendNotFound");
        let served = &out.gateways[0].snapshot.listeners[0].routes[0];
        let cors = core::Cors {
            allow_origins: vec!["https://*.example.com".into()],
            allow_credentials: true,
            allow_methods: vec!["GET".into(), "PUT".into()],
            allow_headers: vec!["X-Ask".into()],
            expose_headers: vec!["*".into()],
            max_age: 5,
        };
        assert_eq!(served.cors, Some(cors));
        let shares: Vec<(u32, u32)> = served.mirrors.iter().map(|m| (m.numerator, m.denominator)).collect();
        assert_eq!(shares, vec![(1, 1), (30, 100), (1, 4)]);
        for mirror in &served.mirrors {
            assert_eq!(mirror.name, "default/shadow:80");
            assert_eq!(mirror.endpoints, vec!["10.0.1.1:8080".parse::<SocketAddr>().unwrap()]);
            assert_eq!(mirror.protocol, core::BackendProtocol::H2c);
        }
        assert_eq!(served.backends[0].protocol, core::BackendProtocol::Http1);
    }

    #[test]
    fn a_filter_that_cannot_be_served_rejects_the_route() {
        let rule = |rule: Value| json!({"parentRefs": [{"name": "edge"}], "rules": [rule]});
        let new_prefix = json!({"type": "URLRewrite", "urlRewrite": {
            "path": {"type": "ReplacePrefixMatch", "replacePrefixMatch": "/new"},
        }});
        let full_path = |path: &str| {
            json!({"type": "RequestRedirect", "requestRedirect": {
                "path": {"type": "ReplaceFullPath", "replaceFullPath": path},
            }})
        };
        let rules = [
            // A new prefix where a match is no prefix.
            rule(json!({"matches": [{"path": {"type": "Exact", "value": "/a"}}], "filters": [new_prefix.clone()]})),
            rule(json!({
                "matches": [{"path": {"value": "/a"}}, {"path": {"type": "RegularExpression", "value": "/b.*"}}],
                "filters": [new_prefix.clone()],
            })),
            rule(json!({"filters": [full_path("no-slash")]})),
            rule(json!({"filters": [full_path("/a?b=c")]})),
            rule(json!({"filters": [full_path("/a b")]})),
            rule(json!({"filters": [full_path("/a"), new_prefix.clone()]})),
            rule(json!({"matches": [{"queryParams": [{"type": "RegularExpression", "name": "a", "value": "b.*"}]}]})),
            rule(json!({
                "matches": [{"path": {"type": "Exact", "value": "/a"}}],
                "backendRefs": [{"name": "web", "port": 80, "filters": [new_prefix.clone()]}],
            })),
            rule(json!({"backendRefs": [{"name": "web", "port": 80, "filters": [full_path("/a")]}]})),
            rule(json!({"filters": [{"type": "CORS", "cors": {"allowHeaders": ["not a name"]}}]})),
            rule(json!({"filters": [{"type": "RequestMirror", "requestMirror": {
                "backendRef": {"name": "web", "port": 80}, "fraction": {"numerator": 5, "denominator": 4},
            }}]})),
        ];
        let count = rules.len();
        let routes = rules.into_iter().enumerate().map(|(index, spec)| route(&format!("r{index}"), spec));
        let out = translate(&world(routes.collect()), CONTROLLER);
        assert_eq!(out.routes.len(), count);
        for (index, route) in out.routes.iter().enumerate() {
            assert_eq!(reason(&route.parents[0].accepted), "UnsupportedValue", "rule {index}");
        }
        assert_eq!(out.gateways[0].listeners[0].attached_routes, 0);

        // The default match is a prefix, so a new prefix goes with it.
        let fine = translate(&world(vec![route("fine", rule(json!({"filters": [new_prefix]})))]), CONTROLLER);
        assert_eq!(fine.routes[0].parents[0].accepted, Ok(()));
    }

    #[test]
    fn hostnames_intersect() {
        let route = |hosts: &[&str]| hosts.iter().map(|h| h.to_string()).collect::<Vec<_>>();
        assert_eq!(intersect_hostnames(None, &route(&[])), Some(vec![]));
        assert_eq!(intersect_hostnames(None, &route(&["a.com"])), Some(route(&["a.com"])));
        assert_eq!(intersect_hostnames(Some("a.com"), &route(&[])), Some(route(&["a.com"])));
        assert_eq!(intersect_hostnames(Some("*.a.com"), &route(&["x.a.com", "b.com"])), Some(route(&["x.a.com"])));
        assert_eq!(intersect_hostnames(Some("x.a.com"), &route(&["*.a.com"])), Some(route(&["x.a.com"])));
        assert_eq!(intersect_hostnames(Some("*.a.com"), &route(&["*.x.a.com"])), Some(route(&["*.x.a.com"])));
        assert_eq!(intersect_hostnames(Some("a.com"), &route(&["b.com"])), None);
        assert_eq!(intersect_hostnames(Some("*.a.com"), &route(&["a.com"])), None);
    }

    #[test]
    fn image_and_overlays_are_taken_only_where_the_install_allows() {
        let class = WindgapParametersSpec { image: Some("mine:1".into()), ..WindgapParametersSpec::default() };
        let plain = WindgapParametersSpec { replicas: Some(3), ..WindgapParametersSpec::default() };
        let overlay: WindgapParametersSpec =
            serde_json::from_value(json!({"overlays": {"service": {"spec": {"sessionAffinity": "ClientIP"}}}}))
                .unwrap();

        for spec in [&class, &plain, &overlay] {
            assert!(permitted(spec, true, Customization::Everywhere).is_ok());
            assert!(permitted(spec, false, Customization::Everywhere).is_ok());
            assert!(permitted(spec, true, Customization::ClassOnly).is_ok());
        }
        // The fields that run containers, from a Gateway's own parameters.
        assert!(permitted(&class, false, Customization::ClassOnly).is_err());
        assert!(permitted(&overlay, false, Customization::ClassOnly).is_err());
        assert!(permitted(&plain, false, Customization::ClassOnly).is_ok());
        assert!(permitted(&class, true, Customization::Never).is_err());
        assert!(permitted(&overlay, false, Customization::Never).is_err());
        assert!(permitted(&plain, false, Customization::Never).is_ok());
    }

    #[test]
    fn parameters_come_from_the_class_and_the_gateway() {
        use crate::parameters::Scaling;

        let parameters = |namespace: &str, name: &str, spec: Value| -> Arc<WindgapParameters> {
            from_json(json!({
                "apiVersion": "gateway.windgap.dev/v1alpha1", "kind": "WindgapParameters",
                "metadata": {"name": name, "namespace": namespace},
                "spec": spec,
            }))
        };
        let reference = |name: &str| json!({"group": "gateway.windgap.dev", "kind": "WindgapParameters", "name": name});
        let class_with = |parameters_ref: Value| -> Arc<GatewayClass> {
            from_json(json!({
                "apiVersion": "gateway.networking.k8s.io/v1", "kind": "GatewayClass",
                "metadata": {"name": "windgap"},
                "spec": {"controllerName": CONTROLLER, "parametersRef": parameters_ref},
            }))
        };
        let gateway_with = |name: &str| -> Arc<Gateway> {
            from_json(json!({
                "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
                "metadata": {"name": "edge", "namespace": "default"},
                "spec": {
                    "gatewayClassName": "windgap",
                    "infrastructure": {"parametersRef": reference(name)},
                    "listeners": [{"name": "http", "port": 80, "protocol": "HTTP"}],
                },
            }))
        };

        let mut w = world(vec![]);
        w.defaults = serde_json::from_value(json!({"replicas": 2, "image": "proxy:1"})).unwrap();
        w.parameters = vec![
            parameters("windgap-system", "class", json!({"replicas": 3, "shutdown": {"delaySeconds": 20}})),
            parameters("default", "own", json!({"replicas": 5})),
        ];
        let scaling = |w: &World| translate(w, CONTROLLER).gateways[0].settings.clone().map(|s| s.scaling);

        // The install's defaults alone.
        assert_eq!(scaling(&w), Ok(Scaling::Fixed(2)));

        // The class's parameters apply to its Gateways.
        let mut class_reference = reference("class");
        class_reference["namespace"] = json!("windgap-system");
        w.classes = vec![class_with(class_reference)];
        let out = translate(&w, CONTROLLER);
        assert_eq!(out.classes[0].parameters, Ok(()));
        let settings = out.gateways[0].settings.as_ref().unwrap();
        assert_eq!((&settings.scaling, settings.shutdown_delay_seconds), (&Scaling::Fixed(3), 20));

        // The Gateway's own parameters win, and keep what they do not set.
        w.gateways = vec![gateway_with("own")];
        let out = translate(&w, CONTROLLER);
        let settings = out.gateways[0].settings.as_ref().unwrap();
        assert_eq!((&settings.scaling, settings.shutdown_delay_seconds), (&Scaling::Fixed(5), 20));

        // A reference to nothing is reported, on the Gateway or on the class.
        w.gateways = vec![gateway_with("missing")];
        assert_eq!(scaling(&w).unwrap_err().reason, "InvalidParameters");
        w.gateways = vec![gateway_with("own")];
        w.classes = vec![class_with(reference("class"))];
        let out = translate(&w, CONTROLLER);
        assert_eq!(out.classes[0].parameters.as_ref().unwrap_err().reason, "InvalidParameters");
        assert!(out.gateways[0].settings.as_ref().unwrap_err().message.starts_with("GatewayClass: "));
    }

    #[test]
    fn privileged_ports_move_up() {
        assert_eq!(bind_port(80), 10_080);
        assert_eq!(bind_port(8080), 8080);
    }

    #[test]
    fn a_path_expression_is_translated_when_it_compiles() {
        let out = translate(
            &world(vec![route(
                "web",
                json!({"parentRefs": [{"name": "edge"}], "rules": [{
                    "matches": [{"path": {"type": "RegularExpression", "value": "/item/[0-9]+"}}],
                    "backendRefs": [{"name": "web", "port": 80}],
                }]}),
            )]),
            CONTROLLER,
        );
        assert_eq!(out.routes[0].parents[0].accepted, Ok(()));
        let routes = &out.gateways[0].snapshot.listeners[0].routes;
        assert_eq!(routes[0].matches[0].path, core::PathMatch::Regex("/item/[0-9]+".into()));
    }

    /// What the steps after translation use of an outcome.
    fn summary(out: &Outcome) -> (Vec<core::Snapshot>, Vec<Vec<i32>>, String) {
        let snapshots = out.gateways.iter().map(|plan| plan.snapshot.clone()).collect();
        let attached =
            out.gateways.iter().map(|plan| plan.listeners.iter().map(|l| l.attached_routes).collect()).collect();
        let parents: Vec<_> = out.routes.iter().map(|plan| (plan.route.name_any(), &plan.parents)).collect();
        (snapshots, attached, format!("{parents:?}"))
    }

    #[test]
    fn a_pass_with_a_memo_gives_what_a_fresh_one_does() {
        let mut memo = Memo::default();
        let mut step = |w: &World| {
            let kept = summary(&translate_with(w, CONTROLLER, &mut memo));
            assert_eq!(kept, summary(&translate(w, CONTROLLER)));
            kept
        };
        let to_api =
            json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "api", "port": 80}]}]});
        let mut w = world(vec![route("a", to_web()), route("b", to_api.clone())]);
        let first = step(&w);
        assert_eq!(step(&w), first);

        // The endpoints of a Service change.
        w.slices = vec![slice("web", json!([{"addresses": ["10.0.0.9"]}]))];
        let moved = step(&w);
        assert_ne!(moved, first);

        // A Service that was missing appears, then goes again.
        w.services.push(service("default", "api"));
        w.slices.push(slice("api", json!([{"addresses": ["10.0.1.1"]}])));
        let with_api = step(&w);
        assert_ne!(with_api, moved);
        w.services.pop();
        assert_ne!(step(&w), with_api);

        // A route changes, one comes and one goes.
        w.routes[0] = route("a", json!({"parentRefs": [{"name": "edge"}], "hostnames": ["a.example"]}));
        step(&w);
        w.routes.push(route("c", to_web()));
        step(&w);
        w.routes.remove(1);
        step(&w);

        // The listener changes, so every route is looked at again.
        w.gateways =
            vec![gateway(json!([{"name": "http", "port": 8080, "protocol": "HTTP", "hostname": "*.example"}]))];
        let on_8080 = step(&w);
        assert_eq!(on_8080.0[0].listeners[0].port, 8080);

        // A route in another namespace gets in once the listener and a grant allow it.
        let from_apps = json!({"parentRefs": [{"name": "edge", "namespace": "default"}], "rules": [{
            "backendRefs": [{"name": "web", "namespace": "default", "port": 80}],
        }]});
        w.routes.push(route_in("apps", "d", from_apps));
        step(&w);
        w.gateways = vec![gateway(json!([{
            "name": "http", "port": 8080, "protocol": "HTTP",
            "allowedRoutes": {"namespaces": {"from": "Selector", "selector": {"matchLabels": {"team": "a"}}}},
        }]))];
        w.namespaces = vec![namespace("apps", json!({"team": "b"}))];
        step(&w);
        w.namespaces = vec![namespace("apps", json!({"team": "a"}))];
        let unresolved = step(&w);
        w.grants = vec![grant(
            "default",
            json!({"group": GATEWAY_GROUP, "kind": "HTTPRoute", "namespace": "apps"}),
            json!({"group": "", "kind": "Service"}),
        )];
        assert_ne!(step(&w), unresolved);

        // The class goes: nothing is ours any more.
        w.classes.clear();
        assert!(step(&w).0.is_empty());
    }

    #[test]
    fn what_did_not_change_keeps_its_allocations() {
        let to_api =
            json!({"parentRefs": [{"name": "edge"}], "rules": [{"backendRefs": [{"name": "api", "port": 80}]}]});
        let mut w = world(vec![route("a", to_web()), route("b", to_api)]);
        w.services.push(service("default", "api"));
        let mut memo = Memo::default();
        let rules = |out: &Outcome| out.gateways[0].snapshot.listeners[0].routes.clone();
        let same = |a: &Outcome, b: &Outcome| -> Vec<bool> {
            rules(a).iter().zip(rules(b)).map(|(a, b)| Arc::ptr_eq(a, &b)).collect()
        };

        let first = translate_with(&w, CONTROLLER, &mut memo);
        let again = translate_with(&w, CONTROLLER, &mut memo);
        assert_eq!(same(&first, &again), [true, true]);
        assert!(Arc::ptr_eq(&first.routes[0].parents, &again.routes[0].parents));

        // A new version of a route that says the same, as after a status write.
        w.routes[0] = Arc::new((*w.routes[0]).clone());
        let rewritten = translate_with(&w, CONTROLLER, &mut memo);
        assert_eq!(same(&again, &rewritten), [true, true]);
        assert!(Arc::ptr_eq(&again.routes[0].parents, &rewritten.routes[0].parents));

        // New endpoints change only the route that uses them.
        w.slices = vec![slice("web", json!([{"addresses": ["10.0.0.9"]}]))];
        let moved = translate_with(&w, CONTROLLER, &mut memo);
        assert_eq!(same(&rewritten, &moved), [false, true]);

        // Working everything out again gives the same, in the same place.
        memo.invalidate();
        let fresh = translate_with(&w, CONTROLLER, &mut memo);
        assert_eq!(same(&moved, &fresh), [true, true]);
    }

    impl Cluster for World {
        fn gateway(&self, key: &(String, String)) -> Option<Arc<Gateway>> {
            self.gateways.iter().find(|gateway| super::key(gateway.as_ref()) == *key).cloned()
        }

        fn route(&self, key: &(String, String)) -> Option<Arc<HttpRoute>> {
            self.routes.iter().find(|route| super::key(route.as_ref()) == *key).cloned()
        }

        fn service(&self, key: &(String, String)) -> Option<Arc<Service>> {
            self.services.iter().find(|service| super::key(service.as_ref()) == *key).cloned()
        }

        fn slice(&self, key: &(String, String)) -> Option<Arc<EndpointSlice>> {
            self.slices.iter().find(|slice| super::key(slice.as_ref()) == *key).cloned()
        }
    }

    /// A small generator, so the test needs no crate for random numbers.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    /// A route with parents, hostnames and backends from small sets, made
    /// at one of a few times, so that routes tie in age and share Services.
    fn any_route(dice: &mut Dice, name: &str) -> Arc<HttpRoute> {
        let parents = [
            json!([{"name": "edge"}]),
            json!([{"name": "edge", "sectionName": "wild"}]),
            json!([{"name": "edge", "sectionName": "http"}, {"name": "edge", "sectionName": "https"}]),
            json!([{"name": "edge", "sectionName": "none"}]),
            json!([{"name": "of-another-controller"}]),
        ];
        let hostnames = [json!([]), json!(["a.example"]), json!(["b.example", "c.example"]), json!(["other.test"])];
        let rules: Vec<Value> = (0..dice.below(3))
            .map(|rule| {
                let backend = ["web", "api", "gone"][dice.below(3)];
                json!({
                    "matches": [{"path": {"value": format!("/{rule}/{}", dice.below(3))}}],
                    "backendRefs": [{"name": backend, "port": 80}],
                })
            })
            .collect();
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
            "metadata": {
                "name": name, "namespace": "default",
                "creationTimestamp": format!("2026-01-01T00:00:{:02}Z", dice.below(8)),
            },
            "spec": {
                "parentRefs": parents[dice.below(parents.len())],
                "hostnames": hostnames[dice.below(hostnames.len())],
                "rules": rules,
            },
        }))
    }

    #[test]
    fn a_pass_over_changes_gives_what_a_pass_over_everything_does() {
        let mut dice = Dice(5);
        let mut w = world(vec![]);
        w.gateways = vec![gateway(json!([
            {"name": "http", "port": 80, "protocol": "HTTP"},
            {"name": "wild", "port": 8080, "protocol": "HTTP", "hostname": "*.example"},
            // Without a certificate: it counts routes and serves none.
            {"name": "https", "port": 443, "protocol": "HTTPS"},
        ]))];
        let edge = ("default".to_string(), "edge".to_string());
        let named = |name: &str| ("default".to_string(), name.to_string());
        let endpoints = |dice: &mut Dice| json!([{"addresses": [format!("10.0.0.{}", dice.below(4))]}]);

        let mut memo = Memo::default();
        // No pass over everything yet.
        assert!(memo.changed(&Changes::default(), &w).is_none());
        let first = translate_with(&w, CONTROLLER, &mut memo);
        // What the proxies have: they get only the patches.
        let mut proxies: Vec<core::Snapshot> = first.gateways.iter().map(|plan| plan.snapshot.clone()).collect();
        let mut names = 0;
        let (mut patched, mut most) = (0, 0);

        for step in 0..600 {
            let mut changes = Changes::default();
            let attached_before: Vec<i32> = memo.gateways()[0].listeners.iter().map(|l| l.attached_routes).collect();
            for _ in 0..dice.below(3) + 1 {
                let routes = w.routes.len();
                match dice.below(16) {
                    0..=3 => {
                        names += 1;
                        w.routes.push(any_route(&mut dice, &format!("r{names}")));
                        changes.routes.insert(key(w.routes[routes].as_ref()));
                    }
                    4 | 5 if routes > 0 => {
                        let gone = w.routes.swap_remove(dice.below(routes));
                        changes.routes.insert(key(gone.as_ref()));
                    }
                    // Another spec, or the same route made again at another time.
                    6..=8 if routes > 0 => {
                        let at = dice.below(routes);
                        w.routes[at] = any_route(&mut dice, &w.routes[at].name_any());
                        changes.routes.insert(key(w.routes[at].as_ref()));
                    }
                    // The same content in a new object, as after a status write.
                    9 if routes > 0 => {
                        let at = dice.below(routes);
                        w.routes[at] = Arc::new((*w.routes[at]).clone());
                        changes.routes.insert(key(w.routes[at].as_ref()));
                    }
                    10 | 11 => {
                        let service = ["web", "api"][dice.below(2)];
                        w.slices.retain(|slice| slice.name_any() != format!("{service}-abc"));
                        if dice.below(4) > 0 {
                            w.slices.push(slice(service, endpoints(&mut dice)));
                        }
                        changes.slices.insert(named(&format!("{service}-abc")));
                    }
                    // A second slice of a Service comes, goes, or moves to another Service.
                    12 => {
                        w.slices.retain(|slice| slice.name_any() != "more");
                        if dice.below(3) > 0 {
                            let mut more = (*slice(["web", "api"][dice.below(2)], endpoints(&mut dice))).clone();
                            more.metadata.name = Some("more".into());
                            w.slices.push(Arc::new(more));
                        }
                        changes.slices.insert(named("more"));
                    }
                    13 => {
                        if w.services.iter().any(|service| service.name_any() == "api") {
                            w.services.retain(|service| service.name_any() != "api");
                        } else {
                            w.services.push(service("default", "api"));
                        }
                        changes.services.insert(named("api"));
                    }
                    // The Gateway's status was written.
                    14 => {
                        let mut written = (*w.gateways[0]).clone();
                        written.metadata.resource_version = Some(step.to_string());
                        w.gateways[0] = Arc::new(written);
                        changes.gateways.insert(edge.clone());
                    }
                    // A Gateway of another controller is none of ours.
                    _ => {
                        changes.gateways.insert(named("of-another-controller"));
                    }
                }
            }

            let delta = memo.changed(&changes, &w).expect("these changes need no pass over everything");
            for (place, patch) in &delta.patches {
                patch.apply_to(&mut proxies[*place]).unwrap();
                patched += 1;
                most = most.max(patch.routes_carried());
            }
            let fresh = translate(&w, CONTROLLER);
            let plan = &memo.gateways()[0];
            assert_eq!(plan.snapshot, fresh.gateways[0].snapshot, "step {step}");
            assert_eq!(proxies[0], fresh.gateways[0].snapshot, "step {step}, as patched");
            let attached: Vec<i32> = plan.listeners.iter().map(|l| l.attached_routes).collect();
            assert_eq!(attached, fresh.gateways[0].listeners.iter().map(|l| l.attached_routes).collect::<Vec<_>>());
            assert!(Arc::ptr_eq(&plan.gateway, &w.gateways[0]));
            let refreshed = changes.gateways.contains(&edge);
            assert_eq!(delta.gateways == [0], attached != attached_before || refreshed, "step {step}");

            assert_eq!(memo.routes.len(), fresh.routes.len());
            for wanted in &fresh.routes {
                let id = key(wanted.route.as_ref());
                assert_eq!(memo.routes[&id].parents, wanted.parents, "step {step}");
                let told = delta.routes.iter().find(|plan| key(plan.route.as_ref()) == id);
                assert_eq!(told.is_some(), changes.routes.contains(&id) || told.is_some());
                if let Some(told) = told {
                    assert!(Arc::ptr_eq(&told.route, &wanted.route));
                    assert_eq!(told.parents, wanted.parents);
                }
            }
            for id in &changes.routes {
                let there = w.routes.iter().any(|route| key(route.as_ref()) == *id);
                assert_eq!(delta.gone.contains(id), !there);
                assert_eq!(delta.routes.iter().any(|plan| key(plan.route.as_ref()) == *id), there);
            }

            // What the next passes go on from is what a new memo would hold.
            let mut new = Memo::default();
            translate_with(&w, CONTROLLER, &mut new);
            let users = |memo: &Memo| {
                let mut users: Vec<_> =
                    memo.users.iter().map(|(service, routes)| (service.clone(), routes.clone())).collect();
                users.iter_mut().for_each(|(_, routes)| routes.sort());
                users.sort();
                users
            };
            assert_eq!(users(&memo), users(&new), "step {step}");
            let slices = |memo: &Memo| {
                let mut slices: Vec<_> = memo.refs.slices.iter().map(|(k, v)| (k.clone(), v.len())).collect();
                slices.sort();
                slices
            };
            assert_eq!(slices(&memo), slices(&new), "step {step}");
            assert_eq!(memo.refs.slice_owner, new.refs.slice_owner, "step {step}");

            // A pass over everything agrees, and goes on from the same memo.
            if step % 20 == 19 {
                assert_eq!(summary(&translate_with(&w, CONTROLLER, &mut memo)), summary(&fresh), "step {step}");
            }
        }
        assert!(patched > 300 && most > 2, "patched {patched}, most {most}");

        // More of a Gateway than its status changed, or one of ours came.
        w.gateways = vec![gateway(json!([{"name": "http", "port": 81, "protocol": "HTTP"}]))];
        let of_gateway = Changes { gateways: HashSet::from([edge.clone()]), ..Changes::default() };
        assert!(memo.changed(&of_gateway, &w).is_none());
        translate_with(&w, CONTROLLER, &mut memo);
        assert!(memo.changed(&of_gateway, &w).is_some());
        let mut other = (*w.gateways[0]).clone();
        other.metadata.name = Some("second".into());
        w.gateways.push(Arc::new(other));
        let came = Changes { gateways: HashSet::from([named("second")]), ..Changes::default() };
        assert!(memo.changed(&came, &w).is_none());
        // Anything else changed, or the memo was told to start again.
        translate_with(&w, CONTROLLER, &mut memo);
        assert!(memo.changed(&Changes { everything: true, ..Changes::default() }, &w).is_none());
        assert!(memo.changed(&Changes::default(), &w).is_some());
        memo.invalidate();
        assert!(memo.changed(&Changes::default(), &w).is_none());
    }

    #[test]
    fn the_version_of_a_snapshot_names_its_content() {
        let two = |first: &str, second: &str| {
            let rule = |path: &str| json!({"matches": [{"path": {"value": path}}], "backendRefs": [{"name": "web", "port": 80}]});
            json!({"parentRefs": [{"name": "edge"}], "rules": [rule(first), rule(second)]})
        };
        let version = |w: &World| translate(w, CONTROLLER).gateways[0].snapshot.version.clone();
        let of = |first: &str, second: &str| world(vec![route("a", two(first, second)), route("b", to_web())]);
        let first = version(&of("/x", "/y"));
        assert_eq!(first.len(), 16);
        // Another replica, or this controller after a restart, gives the same name.
        assert_eq!(version(&of("/x", "/y")), first);

        // The order of the rules decides ties, so it is content too.
        assert_ne!(version(&of("/y", "/x")), first);
        // So is the order of the routes: the older one first.
        let mut older = of("/x", "/y");
        let mut b = (*older.routes[1]).clone();
        b.metadata.creation_timestamp = serde_json::from_value(json!("2000-01-01T00:00:00Z")).unwrap();
        older.routes[1] = Arc::new(b);
        assert_ne!(version(&older), first);
        // And the listeners and the endpoints.
        let mut other = of("/x", "/y");
        other.gateways = vec![gateway(json!([{"name": "http", "port": 81, "protocol": "HTTP"}]))];
        assert_ne!(version(&other), first);
        let mut other = of("/x", "/y");
        other.slices = vec![slice("web", json!([{"addresses": ["10.0.0.9"]}]))];
        assert_ne!(version(&other), first);
        // What the proxies do not get is not.
        let mut other = of("/x", "/y");
        other.routes.push(route("unattached", json!({"parentRefs": [{"name": "nobody"}]})));
        assert_eq!(version(&other), first);
    }

    #[test]
    fn a_route_follows_the_endpoints_of_its_mirror() {
        let mirror = json!({"type": "RequestMirror", "requestMirror": {"backendRef": {"name": "shadow", "port": 80}}});
        let rules = json!([{"filters": [mirror], "backendRefs": [{"name": "web", "port": 80}]}]);
        let mut w = world(vec![route("web", json!({"parentRefs": [{"name": "edge"}], "rules": rules}))]);
        let mut memo = Memo::default();
        translate_with(&w, CONTROLLER, &mut memo);
        assert!(memo.gateways()[0].snapshot.listeners[0].routes[0].mirrors.is_empty());

        // The mirror's Service comes after the route, then its pods change.
        w.services.push(service("default", "shadow"));
        let came =
            Changes { services: HashSet::from([("default".to_string(), "shadow".to_string())]), ..Changes::default() };
        memo.changed(&came, &w).expect("one Service needs no pass over everything");
        for address in ["10.0.1.1", "10.0.1.2"] {
            w.slices.retain(|slice| slice.name_any() != "shadow-abc");
            w.slices.push(slice("shadow", json!([{"addresses": [address]}])));
            let moved =
                Changes { slices: HashSet::from([key(w.slices.last().unwrap().as_ref())]), ..Changes::default() };
            memo.changed(&moved, &w).expect("one slice needs no pass over everything");
            let served = &memo.gateways()[0].snapshot.listeners[0].routes[0];
            assert_eq!(served.mirrors[0].endpoints, vec![format!("{address}:8080").parse::<SocketAddr>().unwrap()]);
            assert_eq!(memo.gateways()[0].snapshot, translate(&w, CONTROLLER).gateways[0].snapshot);
        }
    }

    #[test]
    fn many_changes_at_once_take_a_pass_over_everything() {
        let routes: Vec<Arc<HttpRoute>> = (0..200).map(|n| route(&format!("r{n}"), to_web())).collect();
        let w = world(routes);
        let mut memo = Memo::default();
        translate_with(&w, CONTROLLER, &mut memo);
        let of = |count: usize| Changes {
            routes: w.routes[..count].iter().map(|route| key(route.as_ref())).collect(),
            ..Changes::default()
        };
        assert!(memo.changed(&of(FEW), &w).is_some());
        assert!(memo.changed(&of(FEW + 1), &w).is_none());
        // And the pass after it has to be one over everything.
        assert!(memo.changed(&of(1), &w).is_none());
        // The endpoints of a Service every route uses.
        translate_with(&w, CONTROLLER, &mut memo);
        let of_slice = Changes { slices: HashSet::from([key(w.slices[0].as_ref())]), ..Changes::default() };
        assert!(memo.changed(&of_slice, &w).is_none());
    }

    pub fn listener_set(namespace: &str, name: &str, created: &str, listeners: Value) -> Arc<ListenerSet> {
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "ListenerSet",
            "metadata": {"name": name, "namespace": namespace, "creationTimestamp": created},
            "spec": {"parentRef": {"name": "edge", "namespace": "default"}, "listeners": listeners},
        }))
    }

    /// A Gateway with one listener, which takes ListenerSets as `allowed` says.
    pub fn gateway_taking_sets(allowed: Option<Value>, listener: Value) -> Arc<Gateway> {
        let mut spec = json!({"gatewayClassName": "windgap", "listeners": [listener]});
        if let Some(allowed) = allowed {
            spec["allowedListeners"] = allowed;
        }
        from_json(json!({
            "apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway",
            "metadata": {"name": "edge", "namespace": "default"},
            "spec": spec,
        }))
    }

    pub fn from_all() -> Option<Value> {
        Some(json!({"namespaces": {"from": "All"}}))
    }

    const DAY_ONE: &str = "2026-01-01T00:00:00Z";

    #[test]
    fn a_gateway_takes_listener_sets_only_from_the_namespaces_it_allows() {
        let check = |allowed: Option<Value>| {
            let mut w = world(vec![]);
            w.gateways = vec![gateway_taking_sets(allowed, json!({"name": "http", "port": 80, "protocol": "HTTP"}))];
            let listeners = json!([{"name": "app", "port": 8080, "protocol": "HTTP"}]);
            w.listener_sets = vec![listener_set("team-a", "extra", DAY_ONE, listeners)];
            w.namespaces = vec![namespace("team-a", json!({"team": "a"})), namespace("default", json!({}))];
            let out = translate(&w, CONTROLLER);
            let plan = &out.gateways[0];
            (plan.sets[0].allowed, plan.listeners_of(0).count(), plan.ports().len())
        };
        let from = |from: &str| Some(json!({"namespaces": {"from": from}}));
        let selector =
            |team: &str| Some(json!({"namespaces": {"from": "Selector", "selector": {"matchLabels": {"team": team}}}}));
        assert_eq!(check(None), (false, 0, 1));
        assert_eq!(check(from("None")), (false, 0, 1));
        assert_eq!(check(from("Same")), (false, 0, 1));
        assert_eq!(check(from("All")), (true, 1, 2));
        assert_eq!(check(selector("a")), (true, 1, 2));
        assert_eq!(check(selector("b")), (false, 0, 1));
    }

    #[test]
    fn a_listener_set_adds_listeners_that_only_its_own_routes_reach() {
        let rule = json!([{"matches": [{"path": {"value": "/x"}}]}]);
        let to_set = |namespace: Option<&str>| {
            let mut parent = json!({"group": GATEWAY_GROUP, "kind": "ListenerSet", "name": "extra"});
            if let Some(namespace) = namespace {
                parent["namespace"] = json!(namespace);
            }
            json!({"parentRefs": [parent], "rules": rule})
        };
        let mut w = world(vec![
            route("from-elsewhere", to_set(Some("team-a"))),
            route("to-gateway", json!({"parentRefs": [{"name": "edge"}], "rules": rule})),
            route("wrong-section", json!({"parentRefs": [{"name": "edge", "sectionName": "app"}], "rules": rule})),
            route_in("team-a", "to-set", to_set(None)),
        ]);
        w.gateways = vec![gateway_taking_sets(from_all(), json!({"name": "http", "port": 80, "protocol": "HTTP"}))];
        let listeners = json!([{"name": "app", "port": 8080, "protocol": "HTTP"}]);
        w.listener_sets = vec![listener_set("team-a", "extra", DAY_ONE, listeners)];

        let out = translate(&w, CONTROLLER);
        let accepted: Vec<_> =
            out.routes.iter().map(|plan| (plan.route.name_any(), reason(&plan.parents[0].accepted))).collect();
        assert_eq!(
            accepted,
            [
                // `Same` is the namespace of the ListenerSet.
                ("from-elsewhere".to_string(), "NotAllowedByListeners"),
                ("to-gateway".to_string(), "ok"),
                // A Gateway parent reaches only the Gateway's own listeners.
                ("wrong-section".to_string(), "NoMatchingParent"),
                ("to-set".to_string(), "ok"),
            ]
        );
        assert_eq!(out.routes[3].parents[0].parent_ref.kind.as_deref(), Some("ListenerSet"));

        let plan = &out.gateways[0];
        assert_eq!(
            plan.listeners.iter().map(|l| (l.set, l.attached_routes)).collect::<Vec<_>>(),
            [(None, 1), (Some(0), 1)]
        );
        let served: Vec<_> = plan
            .snapshot
            .listeners
            .iter()
            .map(|l| (l.name.as_str(), l.port, l.routes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>()))
            .collect();
        assert_eq!(
            served,
            [("http", 80, vec!["default/to-gateway/0"]), ("team-a/extra/app", 8080, vec!["team-a/to-set/0"])]
        );
    }

    #[test]
    fn listeners_in_conflict_lose_to_the_gateway_and_to_older_sets() {
        let http =
            |name: &str, hostname: &str| json!({"name": name, "port": 80, "protocol": "HTTP", "hostname": hostname});
        let mut w = world(vec![]);
        w.gateways = vec![gateway_taking_sets(from_all(), http("http", "taken.example"))];
        w.listener_sets = vec![
            listener_set(
                "team-a",
                "tls",
                "2026-01-03T00:00:00Z",
                json!([
                    {"name": "secure", "port": 80, "protocol": "HTTPS", "hostname": "tls.example"},
                    // Not served on any port, and in conflict on this one.
                    {"name": "raw", "port": 80, "protocol": "TCP"},
                    {"name": "raw-elsewhere", "port": 9000, "protocol": "TCP"},
                ]),
            ),
            // Newer than `old`, though its name sorts first.
            listener_set("team-a", "a-new", "2026-01-02T00:00:00Z", json!([http("shared", "shared.example")])),
            listener_set(
                "team-a",
                "old",
                DAY_ONE,
                json!([http("own", "old.example"), http("taken", "taken.example"), http("shared", "shared.example")]),
            ),
        ];

        let out = translate(&w, CONTROLLER);
        let plan = &out.gateways[0];
        assert_eq!(plan.sets.iter().map(|s| s.set.name_any()).collect::<Vec<_>>(), ["old", "a-new", "tls"]);
        let of = |set: usize| -> Vec<(String, Option<&'static str>, bool)> {
            plan.listeners_of(set)
                .map(|l| (l.name.clone(), l.conflict.as_ref().map(|c| c.reason), l.programmed()))
                .collect()
        };
        assert_eq!(
            of(0),
            [
                ("own".to_string(), None, true),
                ("taken".to_string(), Some("HostnameConflict"), false),
                ("shared".to_string(), None, true),
            ]
        );
        assert_eq!(of(1), [("shared".to_string(), Some("HostnameConflict"), false)]);
        assert_eq!(
            of(2),
            [
                ("secure".to_string(), Some("ProtocolConflict"), false),
                ("raw".to_string(), Some("ProtocolConflict"), false),
                ("raw-elsewhere".to_string(), None, false),
            ]
        );
        let unsupported: Vec<_> = plan.listeners_of(2).map(|l| reason(&l.accepted)).collect();
        assert_eq!(unsupported, ["ok", "UnsupportedProtocol", "UnsupportedProtocol"]);
        assert_eq!(plan.listeners[0].conflict, None);
    }

    #[test]
    fn a_listener_set_needs_a_grant_for_a_certificate_in_another_namespace() {
        let (certificate, key) = self_signed("example.org");
        let check = |grants: Vec<Arc<ReferenceGrant>>| {
            let mut w = world(vec![]);
            w.gateways = vec![gateway_taking_sets(from_all(), json!({"name": "http", "port": 80, "protocol": "HTTP"}))];
            let listeners = json!([{
                "name": "secure", "port": 443, "protocol": "HTTPS",
                "tls": {"certificateRefs": [{"name": "cert", "namespace": "certs"}]},
            }]);
            w.listener_sets = vec![listener_set("team-a", "extra", DAY_ONE, listeners)];
            w.secrets = vec![Arc::new(secret("certs", "cert", &certificate, &key))];
            w.grants = grants;
            let out = translate(&w, CONTROLLER);
            let listener = out.gateways[0].listeners_of(0).next().unwrap();
            (reason(&listener.resolved_refs), listener.programmed())
        };
        let to_secrets = json!({"group": "", "kind": "Secret"});
        let from = |kind: &str| json!({"group": GATEWAY_GROUP, "kind": kind, "namespace": "team-a"});
        assert_eq!(check(vec![]), ("RefNotPermitted", false));
        assert_eq!(check(vec![grant("certs", from("Gateway"), to_secrets.clone())]), ("RefNotPermitted", false));
        assert_eq!(check(vec![grant("certs", from("ListenerSet"), to_secrets)]), ("ok", true));
    }

    #[test]
    fn a_certificate_is_parsed_once_for_as_long_as_its_secret_stays() {
        let (certificate, key) = self_signed("example.org");
        let mut w = world(vec![route("web", to_web())]);
        w.gateways = vec![gateway(json!([https(json!({"tls": {"certificateRefs": [{"name": "cert"}]}}))]))];
        w.secrets = vec![Arc::new(secret("default", "cert", &certificate, &key))];
        let mut memo = Memo::default();
        translate_with(&w, CONTROLLER, &mut memo);
        let parsed = |memo: &Memo| memo.refs.certificates.borrow().keys().copied().collect::<Vec<_>>();
        assert_eq!(parsed(&memo).len(), 1);
        let address = parsed(&memo)[0];
        translate_with(&w, CONTROLLER, &mut memo);
        assert_eq!(parsed(&memo), [address]);

        // A Secret no listener uses is let go.
        w.gateways = vec![gateway(json!([{"name": "http", "port": 80, "protocol": "HTTP"}]))];
        translate_with(&w, CONTROLLER, &mut memo);
        assert!(parsed(&memo).is_empty());
    }

    /// Prints what a pass costs at 5,000 routes. Run it by name with
    /// `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn time_a_pass_over_many_routes() {
        const ROUTES: usize = 5_000;
        let mut w = world(vec![]);
        w.gateways = vec![gateway(json!([
            {"name": "http", "port": 80, "protocol": "HTTP", "allowedRoutes": {"namespaces": {"from": "All"}}},
        ]))];
        w.services.clear();
        w.slices.clear();
        for n in 0..ROUTES {
            let (namespace, name) = (format!("ns-{}", n % 50), format!("app-{n}"));
            w.services.push(service(&namespace, &name));
            w.slices.push(from_json(json!({
                "apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice",
                "metadata": {"name": format!("{name}-abc"), "namespace": namespace, "labels": {SERVICE_NAME_LABEL: name}},
                "addressType": "IPv4",
                "ports": [{"name": "http", "port": 8080}],
                "endpoints": [{"addresses": [format!("10.{}.{}.1", n / 250, n % 250)]}],
            })));
            w.routes.push(from_json(json!({
                "apiVersion": "gateway.networking.k8s.io/v1", "kind": "HTTPRoute",
                "metadata": {"name": name, "namespace": namespace, "uid": format!("uid-{n}")},
                "spec": {
                    "parentRefs": [{"name": "edge", "namespace": "default"}],
                    "hostnames": [format!("{name}.example")],
                    "rules": [{"matches": [{"path": {"value": "/"}}], "backendRefs": [{"name": name, "port": 80}]}],
                },
            })));
        }
        let cache = crate::discovery::SnapshotCache::default();
        let edge = || ("default".to_string(), "edge".to_string());
        let mut memo = Memo::default();
        let pass = |what: &str, w: &World, memo: &mut Memo| {
            let started = std::time::Instant::now();
            let out = translate_with(w, CONTROLLER, memo);
            let translated = started.elapsed();
            let published = cache.publish(edge(), &out.gateways[0].snapshot).is_some();
            println!(
                "{what}: translate {translated:?}, publish {:?} (news: {published})",
                started.elapsed() - translated
            );
        };
        pass("first", &w, &mut memo);
        pass("nothing changed", &w, &mut memo);
        w.routes[ROUTES / 2] = Arc::new((*w.routes[ROUTES / 2]).clone());
        pass("one route rewritten, same content", &w, &mut memo);
        let mut changed = (*w.routes[7]).clone();
        changed.spec.hostnames = Some(vec!["other.example".into()]);
        w.routes[7] = Arc::new(changed);
        pass("one route changed", &w, &mut memo);
        w.routes.truncate(ROUTES - 1);
        pass("one route gone", &w, &mut memo);
        memo.invalidate();
        pass("everything worked out again", &w, &mut memo);
    }
}
