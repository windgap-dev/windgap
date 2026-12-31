use std::cmp::Reverse;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use http::{HeaderMap, Method};

use crate::cors::CorsPolicy;
use crate::host::{HostPattern, normalize_host};
use crate::patch::Patch;
use crate::snapshot::{
    Backend, BackendProtocol, HeaderModifier, PathMatch, PathModifier, Redirect, Retry, Route, RouteMatch, Snapshot,
    Timeouts, path_regex,
};

/// The parts of a request that routing looks at.
pub struct RequestView<'a> {
    /// Host header or `:authority`, with or without a port.
    pub host: &'a str,
    pub method: &'a Method,
    /// Path without the query string.
    pub path: &'a str,
    /// The query string without the `?`.
    pub query: Option<&'a str>,
    pub headers: &'a HeaderMap,
}

/// The route for a request, with the place in the route of the match that
/// the request met, see [`CompiledRoute::matched`].
#[derive(Debug, Clone, Copy)]
pub struct Found<'a> {
    pub route: &'a Arc<CompiledRoute>,
    pub matcher: usize,
}

/// A [`Snapshot`] compiled for lookups. Immutable: a change makes a new
/// table, see [`RoutingTable::patched`], which shares with the old one
/// everything the change left alone.
#[derive(Debug, Default)]
pub struct RoutingTable {
    version: String,
    ports: HashMap<u16, Port>,
    /// For each listener of the snapshot, a number for each of its routes
    /// that grows with the route's position. A route keeps its number for as
    /// long as it stays, so its entries keep their place among equal ones.
    labels: Vec<Arc<Vec<u64>>>,
}

/// The entries of one Gateway port.
#[derive(Debug, Clone, Default)]
struct Port {
    /// By exact hostname, so a request does not walk the routes of other hosts.
    exact: Hosts,
    /// Wildcard hostnames, then the entries for every host.
    rest: Bucket,
    /// Set where listeners share the port: a request is for one of them.
    listeners: Option<Arc<Listeners>>,
}

/// The listeners that share a port, by their hostname.
#[derive(Debug, Default)]
struct Listeners {
    exact: HashMap<String, u32>,
    /// The longest suffix first.
    wildcard: Vec<(String, u32)>,
    any: Option<u32>,
}

impl Listeners {
    /// The listeners of each port that has more than one. A hostname that
    /// two listeners of a port have goes to the first.
    fn shared(snapshot: &Snapshot) -> HashMap<u16, Self> {
        let mut ports: HashMap<u16, (usize, Self)> = HashMap::new();
        for (index, listener) in snapshot.listeners.iter().enumerate() {
            let (count, listeners) = ports.entry(listener.port).or_default();
            *count += 1;
            let index = index as u32;
            match listener.hostname.as_deref().map_or(HostPattern::Any, HostPattern::parse) {
                HostPattern::Exact(host) => {
                    listeners.exact.entry(host).or_insert(index);
                }
                HostPattern::Wildcard(suffix) => {
                    if listeners.wildcard.iter().all(|(taken, _)| *taken != suffix) {
                        listeners.wildcard.push((suffix, index));
                    }
                }
                HostPattern::Any => {
                    listeners.any.get_or_insert(index);
                }
            }
        }
        let shared = ports.into_iter().filter(|(_, (count, _))| *count > 1);
        shared
            .map(|(port, (_, mut listeners))| {
                listeners.wildcard.sort_by_key(|(suffix, _)| Reverse(suffix.len()));
                (port, listeners)
            })
            .collect()
    }

    /// The listener a host is for: the one whose hostname fits it best.
    /// `host` must be lowercase and without a port, see [`normalize_host`].
    fn of(&self, host: &str) -> Option<u32> {
        if let Some(listener) = self.exact.get(host) {
            return Some(*listener);
        }
        let fits = |suffix: &str| host.len() > suffix.len() && host.ends_with(suffix);
        self.wildcard.iter().find(|(suffix, _)| fits(suffix)).map(|(_, listener)| *listener).or(self.any)
    }
}

/// Entries, the one to try first at the front.
type Bucket = Arc<[Arc<Entry>]>;

/// Buckets by exact hostname, in parts that a new table shares with the old
/// one. A change copies only the part its hostname is in.
#[derive(Debug, Clone)]
struct Hosts {
    parts: Vec<Arc<HashMap<Arc<str>, Bucket>>>,
}

const PARTS: usize = 256;

impl Default for Hosts {
    fn default() -> Self {
        Self { parts: vec![Arc::default(); PARTS] }
    }
}

impl Hosts {
    fn part(host: &str) -> usize {
        // FNV-1a: the part of a hostname has to be the same in every table.
        let hash = host
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
        (hash % PARTS as u64) as usize
    }

    fn get(&self, host: &str) -> &[Arc<Entry>] {
        self.parts[Self::part(host)].get(host).map_or(&[], |bucket| &bucket[..])
    }

    /// Puts the bucket of a hostname, or takes the hostname out when the
    /// bucket is empty.
    fn set(&mut self, host: Arc<str>, entries: Vec<Arc<Entry>>) {
        let part = Arc::make_mut(&mut self.parts[Self::part(&host)]);
        if entries.is_empty() {
            part.remove(&host);
        } else {
            part.insert(host, entries.into());
        }
    }
}

#[derive(Debug)]
struct Entry {
    host: HostPattern,
    matcher: RouteMatch,
    /// The compiled expression of a [`PathMatch::Regex`].
    regex: Option<regex::Regex>,
    route: Arc<CompiledRoute>,
    rank: Rank,
}

/// Where an entry stands in its bucket: lower is tried first. Follows the
/// Gateway API HTTPRoute precedence rules; an expression ranks between an
/// exact path and a prefix. Entries that tie keep the order the controller
/// sent, which is what the last four fields say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    host: (u8, Reverse<usize>),
    path: (u8, Reverse<usize>),
    any_method: bool,
    headers: Reverse<usize>,
    query: Reverse<usize>,
    listener: u32,
    label: u64,
    hostname: u32,
    matcher: u32,
}

/// The distance between the labels of two routes next to each other in a
/// compiled snapshot. A route that comes in between takes a label from the gap.
const LABEL_GAP: u64 = 1 << 32;

/// A bucket of a port: an exact hostname, or `None` for the rest.
type Place = (u16, Option<Arc<str>>);

impl RoutingTable {
    pub fn compile(snapshot: &Snapshot) -> Self {
        let mut ports: HashMap<u16, Port> = HashMap::new();
        let mut labels = Vec::with_capacity(snapshot.listeners.len());
        let mut buckets: HashMap<Place, Vec<Arc<Entry>>> = HashMap::new();
        for (index, listener) in snapshot.listeners.iter().enumerate() {
            ports.entry(listener.port).or_default();
            let of_listener: Vec<u64> = (1..=listener.routes.len() as u64).map(|n| n * LABEL_GAP).collect();
            for (route, label) in listener.routes.iter().zip(&of_listener) {
                for entry in entries(route, index as u32, *label) {
                    buckets.entry((listener.port, entry.exact_host())).or_default().push(Arc::new(entry));
                }
            }
            labels.push(Arc::new(of_listener));
        }
        put_buckets(&mut ports, buckets);
        for (port, listeners) in Listeners::shared(snapshot) {
            ports.entry(port).or_default().listeners = Some(Arc::new(listeners));
        }
        Self { version: snapshot.version.clone(), ports, labels }
    }

    /// The table of the snapshot `patch` makes of `base`, where this table is
    /// the one of `base`. Only the buckets of the routes that go or come are
    /// built again. `None` when the patch does not fit that: compile the new
    /// snapshot then.
    pub fn patched(&self, base: &Snapshot, patch: &Patch) -> Option<Self> {
        let listeners_stay = patch.remove.is_empty() && patch.put.is_empty();
        if !listeners_stay
            || self.version != patch.base
            || base.version != patch.base
            || self.labels.len() != base.listeners.len()
        {
            return None;
        }
        let mut labels = self.labels.clone();
        let mut buckets: HashMap<Place, Vec<Arc<Entry>>> = HashMap::new();
        for change in &patch.routes {
            let index = change.listener as usize;
            let listener = base.listeners.get(index)?;
            let before = labels.get(index).filter(|labels| labels.len() == listener.routes.len())?;
            let relabeled = relabel(before, &change.remove, change.put.iter().map(|(at, _)| *at))?;

            for (position, label) in change.remove.iter().zip(&relabeled.gone) {
                let route = listener.routes.get(*position as usize)?;
                for host in hosts(route) {
                    let place = (listener.port, exact_host(&host));
                    let bucket = buckets.entry(place).or_insert_with_key(|place| self.bucket(place).to_vec());
                    bucket.retain(|entry| entry.rank.listener != change.listener || entry.rank.label != *label);
                }
            }
            for ((_, route), label) in change.put.iter().zip(&relabeled.come) {
                for entry in entries(route, change.listener, *label) {
                    let place = (listener.port, entry.exact_host());
                    let bucket = buckets.entry(place).or_insert_with_key(|place| self.bucket(place).to_vec());
                    bucket.push(Arc::new(entry));
                }
            }
            labels[index] = Arc::new(relabeled.labels);
        }
        let mut ports = self.ports.clone();
        put_buckets(&mut ports, buckets);
        Some(Self { version: patch.version.clone(), ports, labels })
    }

    fn bucket(&self, (port, host): &Place) -> &[Arc<Entry>] {
        match (self.ports.get(port), host) {
            (Some(port), Some(host)) => port.exact.get(host),
            (Some(port), None) => &port.rest,
            (None, _) => &[],
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Gateway ports this table has listeners for.
    pub fn ports(&self) -> impl Iterator<Item = u16> + '_ {
        self.ports.keys().copied()
    }

    /// The most specific route matching the request on a Gateway port.
    /// Where listeners share the port, only the routes of the listener the
    /// request's host is for count.
    pub fn find(&self, port: u16, req: &RequestView<'_>) -> Option<Found<'_>> {
        let host = normalize_host(req.host);
        let port = self.ports.get(&port)?;
        let listener = match &port.listeners {
            Some(listeners) => Some(listeners.of(&host)?),
            None => None,
        };
        let fits = |e: &Arc<Entry>| listener.is_none_or(|listener| e.rank.listener == listener) && e.matches(req);
        // An exact hostname outranks every wildcard, whatever the path.
        let exact = port.exact.get(&host).iter().find(|e| fits(e));
        let entry = exact.or_else(|| port.rest.iter().find(|e| e.host.matches(&host) && fits(e)));
        entry.map(|e| Found { route: &e.route, matcher: e.rank.matcher as usize })
    }

    /// Whether a request for `host` came on a connection that was made for
    /// another listener of the port. `server_name` is the name the client
    /// asked for in the TLS handshake.
    pub fn misdirected(&self, port: u16, server_name: &str, host: &str) -> bool {
        let Some(listeners) = self.ports.get(&port).and_then(|port| port.listeners.as_deref()) else {
            return false;
        };
        let made_for = listeners.of(&normalize_host(server_name));
        let wanted = listeners.of(&normalize_host(host));
        matches!((made_for, wanted), (Some(made_for), Some(wanted)) if made_for != wanted)
    }
}

/// Sorts the buckets and puts them in their ports.
fn put_buckets(ports: &mut HashMap<u16, Port>, buckets: HashMap<Place, Vec<Arc<Entry>>>) {
    for ((port, host), mut entries) in buckets {
        entries.sort_unstable_by_key(|entry| entry.rank);
        let port = ports.entry(port).or_default();
        match host {
            Some(host) => port.exact.set(host, entries),
            None => port.rest = entries.into(),
        }
    }
}

/// The hostnames a route's entries are under.
fn hosts(route: &Route) -> Vec<HostPattern> {
    if route.hostnames.is_empty() {
        vec![HostPattern::Any]
    } else {
        route.hostnames.iter().map(|h| HostPattern::parse(h)).collect()
    }
}

fn exact_host(host: &HostPattern) -> Option<Arc<str>> {
    match host {
        HostPattern::Exact(name) => Some(name.as_str().into()),
        _ => None,
    }
}

/// The entries of a route at one listener: one for each hostname and match.
fn entries(route: &Arc<Route>, listener: u32, label: u64) -> Vec<Entry> {
    let compiled = Arc::new(CompiledRoute::new(route));
    let mut entries = Vec::new();
    for (hostname, host) in hosts(route).into_iter().enumerate() {
        for (number, matcher) in route.matches.iter().enumerate() {
            let regex = match &matcher.path {
                // The controller refuses an expression that does not
                // compile, so this one never matches.
                PathMatch::Regex(pattern) => match path_regex(pattern) {
                    Ok(regex) => Some(regex),
                    Err(_) => continue,
                },
                _ => None,
            };
            let path = match &matcher.path {
                PathMatch::Exact(p) => (0u8, Reverse(p.len())),
                PathMatch::Regex(p) => (1, Reverse(p.len())),
                PathMatch::Prefix(p) => (2, Reverse(trim_prefix(p).len())),
            };
            let rank = Rank {
                host: host.precedence(),
                path,
                any_method: matcher.method.is_none(),
                headers: Reverse(matcher.headers.len()),
                query: Reverse(matcher.query.len()),
                listener,
                label,
                hostname: hostname as u32,
                matcher: number as u32,
            };
            entries.push(Entry { host: host.clone(), matcher: matcher.clone(), regex, route: compiled.clone(), rank });
        }
    }
    entries
}

struct Relabeled {
    /// The labels of the new list.
    labels: Vec<u64>,
    /// The labels of the routes that went, in the order of the removals.
    gone: Vec<u64>,
    /// The labels of the routes that came, in the order of the insertions.
    come: Vec<u64>,
}

/// The labels of a listener's routes after a change: `before` without the
/// positions in `remove`, then with a new label at each position in `put`.
/// `None` when a position does not fit or a gap has no label left.
fn relabel(before: &[u64], remove: &[u32], put: impl Iterator<Item = u32>) -> Option<Relabeled> {
    let mut gone = Vec::with_capacity(remove.len());
    let mut removals = remove.iter().peekable();
    let mut kept = Vec::with_capacity(before.len());
    for (position, label) in before.iter().enumerate() {
        if removals.peek().is_some_and(|at| **at as usize == position) {
            removals.next();
            gone.push(*label);
        } else {
            kept.push(*label);
        }
    }
    if removals.next().is_some() {
        return None;
    }

    let put: Vec<usize> = put.map(|at| at as usize).collect();
    let mut kept = kept.into_iter().peekable();
    let mut labels = Vec::with_capacity(kept.len() + put.len());
    let mut come = Vec::with_capacity(put.len());
    let mut next = 0;
    while next < put.len() {
        while labels.len() < put[next] {
            labels.push(kept.next()?);
        }
        // The insertions that go in next to each other share the gap evenly.
        let run = put[next..].iter().zip(put[next]..).take_while(|(at, expected)| *at == expected).count() as u64;
        let below = labels.last().copied().unwrap_or(0);
        let step = match kept.peek() {
            Some(above) => above.checked_sub(below)? / (run + 1),
            None => LABEL_GAP,
        };
        if step == 0 {
            return None;
        }
        for n in 1..=run {
            let label = below.checked_add(step.checked_mul(n)?)?;
            labels.push(label);
            come.push(label);
        }
        next += run as usize;
    }
    labels.extend(kept);
    Some(Relabeled { labels, gone, come })
}

impl Entry {
    /// The hostname of the bucket the entry goes in, or `None` for the rest.
    fn exact_host(&self) -> Option<Arc<str>> {
        exact_host(&self.host)
    }

    fn matches(&self, req: &RequestView<'_>) -> bool {
        let matcher = &self.matcher;
        let path_ok = match &matcher.path {
            PathMatch::Exact(p) => p == req.path,
            PathMatch::Prefix(p) => prefix_matches(p, req.path),
            PathMatch::Regex(_) => self.regex.as_ref().is_some_and(|regex| regex.is_match(req.path)),
        };
        path_ok
            && matcher.method.as_ref().is_none_or(|m| m == req.method)
            && matcher
                .headers
                .iter()
                .all(|h| req.headers.get_all(&h.name).iter().any(|v| v.as_bytes() == h.value.as_bytes()))
            && matcher.query.iter().all(|q| q.matches(req.query.unwrap_or_default()))
    }
}

fn trim_prefix(prefix: &str) -> &str {
    prefix.strip_suffix('/').unwrap_or(prefix)
}

fn prefix_matches(prefix: &str, path: &str) -> bool {
    let prefix = trim_prefix(prefix);
    match path.strip_prefix(prefix) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

/// What to do with a request that matched a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// An endpoint, and the place of its backend in the route.
    Endpoint(SocketAddr, usize),
    /// The chosen backend has no ready endpoint: answer 503.
    NoEndpoints,
    /// The chosen backend is unresolved, or the route has none: answer 500.
    NoBackend,
}

/// A route of the snapshot with what the proxy keeps for it while it serves.
#[derive(Debug)]
pub struct CompiledRoute {
    route: Arc<Route>,
    total_weight: u64,
    cursor: AtomicU64,
    /// For each backend, whose turn it is among its endpoints.
    turns: Vec<AtomicU64>,
    cors: Option<CorsPolicy>,
    /// For each mirror, the requests it has seen and the copies it got.
    mirrored: Vec<(AtomicU64, AtomicU64)>,
}

impl CompiledRoute {
    fn new(route: &Arc<Route>) -> Self {
        Self {
            total_weight: route.backends.iter().map(|b| u64::from(b.weight)).sum(),
            cursor: AtomicU64::new(0),
            turns: route.backends.iter().map(|_| AtomicU64::new(0)).collect(),
            cors: route.cors.as_ref().map(CorsPolicy::new),
            mirrored: route.mirrors.iter().map(|_| Default::default()).collect(),
            route: route.clone(),
        }
    }

    pub fn name(&self) -> &str {
        &self.route.name
    }

    pub fn request_headers(&self) -> &HeaderModifier {
        &self.route.request_headers
    }

    pub fn response_headers(&self) -> &HeaderModifier {
        &self.route.response_headers
    }

    /// Set when the route answers with a redirect instead of a backend.
    pub fn redirect(&self) -> Option<&Redirect> {
        self.route.redirect.as_ref()
    }

    /// The match at a place that [`Found`] names.
    pub fn matched(&self, place: usize) -> Option<&RouteMatch> {
        self.route.matches.get(place)
    }

    /// The host and the path for a request on its way to the backend at
    /// `place`: what the backend's own rewrite names, or else the route's.
    pub fn rewrite(&self, place: Option<usize>) -> (Option<&str>, Option<&PathModifier>) {
        let own = place.and_then(|place| self.backend(place)).and_then(|backend| backend.rewrite.as_ref());
        let rewrites = || own.into_iter().chain(&self.route.rewrite);
        let hostname = rewrites().find_map(|rewrite| rewrite.hostname.as_deref());
        (hostname, rewrites().find_map(|rewrite| rewrite.path.as_ref()))
    }

    /// The backend at a place that [`Pick::Endpoint`] names.
    pub fn backend(&self, place: usize) -> Option<&Backend> {
        self.route.backends.get(place)
    }

    pub fn timeouts(&self) -> Timeouts {
        self.route.timeouts
    }

    /// Set when the route answers what a browser asks about other origins.
    pub fn cors(&self) -> Option<&CorsPolicy> {
        self.cors.as_ref()
    }

    /// Whether the route has backends that get copies of its requests.
    pub fn has_mirrors(&self) -> bool {
        !self.route.mirrors.is_empty()
    }

    /// Where the copies of one request go: an endpoint of each mirror whose
    /// turn it is. Call it once for a request.
    pub fn mirrors(&self) -> Vec<(SocketAddr, BackendProtocol)> {
        let mirrors = self.route.mirrors.iter().zip(&self.mirrored);
        mirrors
            .filter_map(|(mirror, (seen, copied))| {
                if mirror.denominator == 0 || mirror.endpoints.is_empty() {
                    return None;
                }
                // The share is exact over every `denominator` requests.
                let (share, of) = (u64::from(mirror.numerator), u64::from(mirror.denominator));
                let turn = seen.fetch_add(1, Ordering::Relaxed) % of;
                if (turn + 1) * share / of == turn * share / of {
                    return None;
                }
                let n = copied.fetch_add(1, Ordering::Relaxed) as usize;
                Some((mirror.endpoints[n % mirror.endpoints.len()], mirror.protocol))
            })
            .collect()
    }

    /// Set when a try at a backend that fails is made again.
    pub fn retry(&self) -> Option<&Retry> {
        self.route.retry.as_ref()
    }

    /// Like [`Self::pick`], for a new try: an endpoint not in `tried` when
    /// the route has one.
    pub fn pick_another(&self, tried: &[SocketAddr]) -> Pick {
        let mut pick = self.pick();
        // Enough turns to pass every endpoint of a small backend.
        for _ in 0..8 {
            match pick {
                Pick::Endpoint(addr, _) if tried.contains(&addr) => pick = self.pick(),
                _ => break,
            }
        }
        pick
    }

    /// Chooses a backend by weight, then one of its endpoints in turn.
    pub fn pick(&self) -> Pick {
        if self.total_weight == 0 {
            return Pick::NoBackend;
        }
        let mut slot = scramble(self.cursor.fetch_add(1, Ordering::Relaxed)) % self.total_weight;
        for (place, (backend, turn)) in self.route.backends.iter().zip(&self.turns).enumerate() {
            let weight = u64::from(backend.weight);
            if slot >= weight {
                slot -= weight;
                continue;
            }
            if !backend.resolved {
                return Pick::NoBackend;
            }
            if backend.endpoints.is_empty() {
                return Pick::NoEndpoints;
            }
            let n = turn.fetch_add(1, Ordering::Relaxed) as usize;
            return Pick::Endpoint(backend.endpoints[n % backend.endpoints.len()], place);
        }
        Pick::NoBackend
    }
}

/// SplitMix64 finalizer: spreads a counter evenly so weights interleave.
fn scramble(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use http::HeaderName;

    use super::*;
    use crate::snapshot::{HeaderMatch, Listener, QueryMatch};

    fn backend(name: &str, weight: u32, port: u16) -> Backend {
        Backend {
            name: name.to_string(),
            weight,
            resolved: true,
            endpoints: vec![SocketAddr::from(([10, 0, 0, 1], port))],
            ..Backend::default()
        }
    }

    fn route(name: &str, hostnames: &[&str], matches: Vec<RouteMatch>) -> Route {
        Route {
            name: name.to_string(),
            hostnames: hostnames.iter().map(|h| h.to_string()).collect(),
            matches,
            backends: vec![backend(name, 1, 8080)],
            ..Route::default()
        }
    }

    fn prefix(p: &str) -> RouteMatch {
        RouteMatch { path: PathMatch::Prefix(p.to_string()), ..RouteMatch::default() }
    }

    fn exact(p: &str) -> RouteMatch {
        RouteMatch { path: PathMatch::Exact(p.to_string()), ..RouteMatch::default() }
    }

    fn table(routes: Vec<Route>) -> RoutingTable {
        RoutingTable::compile(&Snapshot {
            version: "1".to_string(),
            listeners: vec![Listener {
                name: "http".to_string(),
                port: 80,
                hostname: None,
                tls: None,
                routes: routes.into_iter().map(Arc::new).collect(),
            }],
        })
    }

    fn find<'a>(t: &'a RoutingTable, host: &str, method: Method, path: &str, headers: &HeaderMap) -> Option<&'a str> {
        let (path, query) = path.split_once('?').map_or((path, None), |(path, query)| (path, Some(query)));
        t.find(80, &RequestView { host, method: &method, path, query, headers }).map(|found| found.route.name())
    }

    fn get<'a>(t: &'a RoutingTable, host: &str, path: &str) -> Option<&'a str> {
        find(t, host, Method::GET, path, &HeaderMap::new())
    }

    #[test]
    fn prefix_matches_whole_segments() {
        let t = table(vec![route("a", &[], vec![prefix("/a")])]);
        assert_eq!(get(&t, "x", "/a"), Some("a"));
        assert_eq!(get(&t, "x", "/a/"), Some("a"));
        assert_eq!(get(&t, "x", "/a/b"), Some("a"));
        assert_eq!(get(&t, "x", "/ab"), None);
        assert_eq!(get(&t, "x", "/"), None);
    }

    #[test]
    fn exact_beats_prefix_and_longer_prefix_beats_shorter() {
        let t = table(vec![
            route("root", &[], vec![prefix("/")]),
            route("api", &[], vec![prefix("/api")]),
            route("api-v1", &[], vec![prefix("/api/v1")]),
            route("health", &[], vec![exact("/api/v1")]),
        ]);
        assert_eq!(get(&t, "x", "/other"), Some("root"));
        assert_eq!(get(&t, "x", "/api/v2"), Some("api"));
        assert_eq!(get(&t, "x", "/api/v1/users"), Some("api-v1"));
        assert_eq!(get(&t, "x", "/api/v1"), Some("health"));
    }

    #[test]
    fn an_expression_has_to_match_the_whole_path() {
        let regex = |p: &str| RouteMatch { path: PathMatch::Regex(p.to_string()), ..RouteMatch::default() };
        let t = table(vec![
            route("root", &[], vec![prefix("/")]),
            route("item", &[], vec![regex("/items/[0-9]+")]),
            route("first", &[], vec![exact("/items/1")]),
            // The proxy leaves out an expression that does not compile.
            route("broken", &[], vec![regex("/(?=x).*")]),
        ]);
        assert_eq!(get(&t, "x", "/items/42"), Some("item"));
        assert_eq!(get(&t, "x", "/items/42/edit"), Some("root"));
        assert_eq!(get(&t, "x", "/v1/items/42"), Some("root"));
        // Exact, then an expression, then a prefix.
        assert_eq!(get(&t, "x", "/items/1"), Some("first"));
        assert!(path_regex("/(?=x).*").is_err());
        assert!(path_regex(&"(a|b)".repeat(100_000)).is_err());
    }

    #[test]
    fn a_route_of_an_exact_host_that_does_not_match_leaves_the_wildcard_ones() {
        let t = table(vec![
            route("wild", &["*.example.com"], vec![prefix("/")]),
            route("exact", &["api.example.com"], vec![prefix("/v1")]),
            route("any", &[], vec![exact("/health")]),
        ]);
        assert_eq!(get(&t, "api.example.com", "/v1/users"), Some("exact"));
        assert_eq!(get(&t, "api.example.com", "/v2"), Some("wild"));
        assert_eq!(get(&t, "other.org", "/health"), Some("any"));
        assert_eq!(get(&t, "other.org", "/v1"), None);
    }

    #[test]
    fn hostnames_exact_then_wildcard_then_any() {
        let t = table(vec![
            route("any", &[], vec![prefix("/")]),
            route("wild", &["*.example.com"], vec![prefix("/")]),
            route("exact", &["api.example.com"], vec![prefix("/")]),
        ]);
        assert_eq!(get(&t, "api.example.com", "/"), Some("exact"));
        assert_eq!(get(&t, "API.Example.com:8080", "/"), Some("exact"));
        assert_eq!(get(&t, "a.b.example.com", "/"), Some("wild"));
        assert_eq!(get(&t, "example.com", "/"), Some("any"));
        assert_eq!(get(&t, "[::1]:80", "/"), Some("any"));
    }

    #[test]
    fn method_and_headers_narrow_a_match() {
        let name = HeaderName::from_static("x-env");
        let t = table(vec![
            route("plain", &[], vec![prefix("/")]),
            route("post", &[], vec![RouteMatch { method: Some(Method::POST), ..RouteMatch::default() }]),
            route(
                "canary",
                &[],
                vec![RouteMatch {
                    headers: vec![HeaderMatch { name: name.clone(), value: "canary".into() }],
                    ..RouteMatch::default()
                }],
            ),
        ]);
        let mut headers = HeaderMap::new();
        assert_eq!(find(&t, "x", Method::GET, "/", &headers), Some("plain"));
        assert_eq!(find(&t, "x", Method::POST, "/", &headers), Some("post"));
        headers.insert(name, "canary".parse().unwrap());
        assert_eq!(find(&t, "x", Method::GET, "/", &headers), Some("canary"));
        // Method outranks header count.
        assert_eq!(find(&t, "x", Method::POST, "/", &headers), Some("post"));
    }

    #[test]
    fn query_parameters_narrow_a_match() {
        let query = |pairs: &[(&str, &str)]| RouteMatch {
            query: pairs
                .iter()
                .map(|(name, value)| QueryMatch { name: name.to_string(), value: value.to_string() })
                .collect(),
            ..RouteMatch::default()
        };
        let name = HeaderName::from_static("x-env");
        let t = table(vec![
            route("plain", &[], vec![prefix("/")]),
            route("one", &[], vec![query(&[("animal", "whale")])]),
            route("two", &[], vec![query(&[("animal", "whale"), ("barnyard", "pig")])]),
            route(
                "header",
                &[],
                vec![RouteMatch {
                    headers: vec![HeaderMatch { name: name.clone(), value: "canary".into() }],
                    ..RouteMatch::default()
                }],
            ),
        ]);
        let mut headers = HeaderMap::new();
        assert_eq!(find(&t, "x", Method::GET, "/", &headers), Some("plain"));
        assert_eq!(find(&t, "x", Method::GET, "/?animal=dolphin", &headers), Some("plain"));
        assert_eq!(find(&t, "x", Method::GET, "/?animal=whale", &headers), Some("one"));
        assert_eq!(find(&t, "x", Method::GET, "/path?other=1&animal=whale", &headers), Some("one"));
        // More parameters outrank fewer.
        assert_eq!(find(&t, "x", Method::GET, "/?barnyard=pig&animal=whale", &headers), Some("two"));
        // A header outranks any number of parameters.
        headers.insert(name, "canary".parse().unwrap());
        assert_eq!(find(&t, "x", Method::GET, "/?barnyard=pig&animal=whale", &headers), Some("header"));
    }

    #[test]
    fn a_found_route_names_the_match_that_was_met() {
        let t = table(vec![route("a", &[], vec![exact("/login"), prefix("/app")])]);
        let headers = HeaderMap::new();
        let matched = |path| {
            let req = RequestView { host: "x", method: &Method::GET, path, query: None, headers: &headers };
            let found = t.find(80, &req)?;
            found.route.matched(found.matcher).map(|matched| matched.path.clone())
        };
        assert_eq!(matched("/login"), Some(PathMatch::Exact("/login".into())));
        assert_eq!(matched("/app/settings"), Some(PathMatch::Prefix("/app".into())));
        assert_eq!(matched("/other"), None);
    }

    #[test]
    fn a_pick_names_the_backend_of_its_endpoint() {
        // Two backends with the same endpoint, as two backendRefs to one Service.
        let route = compiled(vec![backend("a", 1, 1), backend("b", 1, 1)]);
        let mut seen = [false, false];
        for _ in 0..100 {
            let Pick::Endpoint(_, place) = route.pick() else { panic!("no endpoint") };
            seen[place] = true;
            assert_eq!(route.backend(place).map(|backend| backend.name.as_str()), Some(["a", "b"][place]));
        }
        assert_eq!(seen, [true, true]);
        assert!(route.backend(2).is_none());
    }

    #[test]
    fn the_rewrite_of_a_backend_goes_before_the_routes() {
        use crate::snapshot::Rewrite;
        let path = |to: &str| Some(PathModifier::Full(to.to_string()));
        let mut own = backend("own", 1, 1);
        own.rewrite = Some(Rewrite { hostname: None, path: path("/own") });
        let mut route = route("r", &[], vec![prefix("/")]);
        route.backends = vec![own, backend("plain", 1, 2)];
        route.rewrite = Some(Rewrite { hostname: Some("route.test".into()), path: path("/route") });
        let compiled = CompiledRoute::new(&Arc::new(route.clone()));
        // The backend names a path and no host: the host is the route's.
        assert_eq!(compiled.rewrite(Some(0)), (Some("route.test"), path("/own").as_ref()));
        assert_eq!(compiled.rewrite(Some(1)), (Some("route.test"), path("/route").as_ref()));
        assert_eq!(compiled.rewrite(None), (Some("route.test"), path("/route").as_ref()));

        route.rewrite = None;
        let compiled = CompiledRoute::new(&Arc::new(route));
        assert_eq!(compiled.rewrite(Some(0)), (None, path("/own").as_ref()));
        assert_eq!(compiled.rewrite(Some(1)), (None, None));
    }

    #[test]
    fn unknown_port_has_no_route() {
        let t = table(vec![route("a", &[], vec![prefix("/")])]);
        let headers = HeaderMap::new();
        let req = RequestView { host: "x", method: &Method::GET, path: "/", query: None, headers: &headers };
        assert!(t.find(81, &req).is_none());
    }

    /// Listeners of port 80, each with one route of its own name that takes
    /// every path of the listener's hostname.
    fn shared_port(listeners: &[(&str, Option<&str>)]) -> RoutingTable {
        let listener = |(name, hostname): &(&str, Option<&str>)| Listener {
            name: name.to_string(),
            port: 80,
            hostname: hostname.map(str::to_string),
            tls: None,
            routes: vec![Arc::new(route(name, hostname.as_slice(), vec![prefix("/")]))],
        };
        RoutingTable::compile(&Snapshot { version: "1".into(), listeners: listeners.iter().map(listener).collect() })
    }

    #[test]
    fn a_request_reaches_only_the_listener_its_host_is_for() {
        let t = shared_port(&[
            ("any", None),
            ("wide", Some("*.example.com")),
            ("narrow", Some("*.foo.example.com")),
            ("exact", Some("abc.foo.example.com")),
        ]);
        assert_eq!(get(&t, "bar.com", "/"), Some("any"));
        assert_eq!(get(&t, "bar.example.com", "/"), Some("wide"));
        assert_eq!(get(&t, "bar.foo.example.com", "/"), Some("narrow"));
        assert_eq!(get(&t, "ABC.foo.example.com:8080", "/"), Some("exact"));
    }

    #[test]
    fn a_route_of_another_listener_does_not_catch_what_its_listener_leaves() {
        let listener = |name: &str, hostname: Option<&str>, path: &str| Listener {
            name: name.to_string(),
            port: 80,
            hostname: hostname.map(str::to_string),
            tls: None,
            routes: vec![Arc::new(route(name, hostname.as_slice(), vec![exact(path)]))],
        };
        let t = RoutingTable::compile(&Snapshot {
            version: "1".into(),
            listeners: vec![
                listener("any", None, "/any"),
                listener("wide", Some("*.example.com"), "/wide"),
                listener("exact", Some("abc.example.com"), "/exact"),
            ],
        });
        for (host, own) in [("bar.com", "/any"), ("bar.example.com", "/wide"), ("abc.example.com", "/exact")] {
            for path in ["/any", "/wide", "/exact"] {
                assert_eq!(get(&t, host, path).is_some(), path == own, "{host}{path}");
            }
        }
    }

    #[test]
    fn a_host_that_no_listener_of_a_shared_port_takes_has_no_route() {
        let t = shared_port(&[("a", Some("a.test")), ("wide", Some("*.b.test"))]);
        assert_eq!(get(&t, "a.test", "/"), Some("a"));
        assert_eq!(get(&t, "x.b.test", "/"), Some("wide"));
        assert_eq!(get(&t, "b.test", "/"), None);
        assert_eq!(get(&t, "other.test", "/"), None);
        assert_eq!(get(&t, "", "/"), None);
    }

    #[test]
    fn a_request_for_another_listener_than_its_connection_is_misdirected() {
        let t = shared_port(&[
            ("any", None),
            ("second", Some("second-example.org")),
            ("wide", Some("*.wildcard.org")),
            ("fourth", Some("fourth-example.wildcard.org")),
        ]);
        let cases = [
            ("example.org", "example.org", false),
            ("example.org", "second-example.org", true),
            ("example.org", "unknown-example.org", false),
            ("second-example.org", "second-example.org", false),
            ("second-example.org", "Second-Example.org:443", false),
            ("second-example.org", "example.org", true),
            ("second-example.org", "unknown-example.org", true),
            ("third-example.wildcard.org", "fifth-example.wildcard.org", false),
            ("third-example.wildcard.org", "fourth-example.wildcard.org", true),
            ("third-example.wildcard.org", "second-example.org", true),
            ("third-example.wildcard.org", "unknown-example.org", true),
            ("fourth-example.wildcard.org", "fourth-example.wildcard.org", false),
            ("fourth-example.wildcard.org", "fifth-example.wildcard.org", true),
        ];
        for (server_name, host, misdirected) in cases {
            assert_eq!(t.misdirected(80, server_name, host), misdirected, "{server_name} {host}");
        }
        assert!(!t.misdirected(81, "example.org", "second-example.org"));
    }

    #[test]
    fn nothing_is_misdirected_where_no_listener_takes_the_host_or_one_has_the_port() {
        let t = shared_port(&[("a", Some("a.test")), ("b", Some("b.test"))]);
        assert!(t.misdirected(80, "a.test", "b.test"));
        // No listener takes the host: the request has no route.
        assert!(!t.misdirected(80, "a.test", "other.test"));

        let alone = shared_port(&[("a", Some("a.test"))]);
        assert!(!alone.misdirected(80, "a.test", "b.test"));
        assert_eq!(get(&alone, "a.test", "/"), Some("a"));
        assert_eq!(get(&alone, "b.test", "/"), None);
    }

    fn compiled(backends: Vec<Backend>) -> CompiledRoute {
        CompiledRoute::new(&Arc::new(Route { backends, ..route("r", &[], vec![]) }))
    }

    #[test]
    fn a_mirror_gets_its_share_of_the_requests_on_each_endpoint_in_turn() {
        use crate::snapshot::Mirror;
        let endpoints: Vec<SocketAddr> = vec![([10, 0, 0, 1], 1).into(), ([10, 0, 0, 2], 1).into()];
        let mirror = |numerator, denominator| Mirror {
            name: "shadow".into(),
            endpoints: endpoints.clone(),
            numerator,
            denominator,
            ..Mirror::default()
        };
        let mirrors = vec![mirror(1, 1), mirror(30, 100), mirror(0, 100), mirror(3, 2), Mirror::default()];
        let route = CompiledRoute::new(&Arc::new(Route { mirrors, ..route("r", &[], vec![]) }));
        assert!(route.has_mirrors());
        let mut copies: HashMap<SocketAddr, usize> = HashMap::new();
        let mut total = 0;
        for _ in 0..1000 {
            for (endpoint, _) in route.mirrors() {
                *copies.entry(endpoint).or_default() += 1;
                total += 1;
            }
        }
        // Every request, three of ten, none, every request, and none for a
        // mirror without endpoints.
        assert_eq!(total, 1000 + 300 + 1000);
        assert_eq!(copies[&endpoints[0]], 1150);
        assert_eq!(copies[&endpoints[1]], 1150);
        assert!(!compiled(vec![]).has_mirrors());
    }

    #[test]
    fn pick_follows_weights() {
        let route = compiled(vec![backend("a", 9, 1), backend("b", 1, 2)]);
        let mut to_b = 0;
        for _ in 0..10_000 {
            if route.pick() == Pick::Endpoint(SocketAddr::from(([10, 0, 0, 1], 2)), 1) {
                to_b += 1;
            }
        }
        assert!((800..1200).contains(&to_b), "got {to_b}");
    }

    #[test]
    fn a_new_try_goes_to_another_endpoint() {
        let mut b = backend("a", 1, 1);
        let other = SocketAddr::from(([10, 0, 0, 2], 1));
        b.endpoints.push(other);
        let route = compiled(vec![b]);
        for _ in 0..20 {
            assert_eq!(route.pick_another(&[SocketAddr::from(([10, 0, 0, 1], 1))]), Pick::Endpoint(other, 0));
        }
        // With one endpoint there is nowhere else to go.
        let route = compiled(vec![backend("a", 1, 1)]);
        let only = SocketAddr::from(([10, 0, 0, 1], 1));
        assert_eq!(route.pick_another(&[only]), Pick::Endpoint(only, 0));
    }

    #[test]
    fn pick_reports_missing_backends() {
        assert_eq!(compiled(vec![]).pick(), Pick::NoBackend);
        let mut b = backend("a", 1, 1);
        b.endpoints.clear();
        assert_eq!(compiled(vec![b.clone()]).pick(), Pick::NoEndpoints);
        b.resolved = false;
        assert_eq!(compiled(vec![b]).pick(), Pick::NoBackend);
    }

    fn listener(name: &str, port: u16, routes: Vec<Arc<Route>>) -> Listener {
        Listener { name: name.to_string(), port, hostname: None, tls: None, routes }
    }

    /// Every bucket of a table: its port and hostname, and the entries in
    /// the order they are tried.
    fn shape(table: &RoutingTable) -> Vec<(u16, String, Vec<String>)> {
        let describe = |entries: &[Arc<Entry>]| -> Vec<String> {
            entries.iter().map(|e| format!("{} {:?} {:?}", e.route.name(), e.host, e.matcher)).collect()
        };
        let mut buckets = Vec::new();
        for (port, of_port) in &table.ports {
            buckets.push((*port, String::new(), describe(&of_port.rest)));
            for (host, bucket) in of_port.exact.parts.iter().flat_map(|part| part.iter()) {
                assert!(!bucket.is_empty(), "an empty bucket stayed for {host}");
                buckets.push((*port, host.to_string(), describe(bucket)));
            }
        }
        buckets.sort();
        buckets
    }

    /// A small generator, so the test needs no crate for random numbers.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as usize) % n.max(1)
        }
    }

    /// A route with hostnames and matches from small sets, so that many
    /// routes land in the same bucket and tie there.
    fn any_route(dice: &mut Dice, number: usize) -> Arc<Route> {
        const HOSTS: [&str; 6] = ["a.test", "b.test", "c.b.test", "*.test", "*.b.test", "A.test"];
        let hostnames: Vec<&str> = (0..dice.below(3)).map(|_| HOSTS[dice.below(HOSTS.len())]).collect();
        let matches = (0..dice.below(2) + 1)
            .map(|_| {
                let path = match dice.below(6) {
                    0 => PathMatch::Exact("/a".into()),
                    1 => PathMatch::Regex("/[0-9]+".into()),
                    2 => PathMatch::Prefix("/".into()),
                    3 => PathMatch::Prefix("/a".into()),
                    4 => PathMatch::Prefix("/b".into()),
                    _ => PathMatch::Prefix("/a/b".into()),
                };
                RouteMatch { path, method: (dice.below(4) == 0).then_some(Method::POST), ..RouteMatch::default() }
            })
            .collect();
        Arc::new(route(&format!("r{number}"), &hostnames, matches))
    }

    #[test]
    fn a_patched_table_is_the_table_of_the_patched_snapshot() {
        let mut dice = Dice(11);
        let mut number = 0;
        let mut fresh = |dice: &mut Dice| {
            number += 1;
            any_route(dice, number)
        };
        let mut current = Snapshot {
            version: "0".into(),
            listeners: vec![listener("one", 80, vec![]), listener("two", 80, vec![]), listener("three", 81, vec![])],
        };
        let mut table = RoutingTable::compile(&current);
        let (mut patched, mut compiled) = (0, 0);
        for step in 1..900 {
            let mut next = current.clone();
            next.version = step.to_string();
            for _ in 0..dice.below(3) + 1 {
                let listeners = next.listeners.len();
                let routes = &mut next.listeners[dice.below(listeners)].routes;
                match dice.below(40) {
                    0 => {
                        let name = format!("more{step}-{listeners}");
                        next.listeners.push(listener(&name, 82, vec![fresh(&mut dice)]));
                    }
                    1 if listeners > 3 => drop(next.listeners.pop()),
                    // Most often at the front, where the labels run out soonest.
                    2..=20 => routes.insert(dice.below(2) * dice.below(routes.len() + 1), fresh(&mut dice)),
                    21..=30 if !routes.is_empty() => drop(routes.remove(dice.below(routes.len()))),
                    _ if !routes.is_empty() => {
                        let at = dice.below(routes.len());
                        routes[at] = fresh(&mut dice);
                    }
                    _ => {}
                }
            }
            let patch = Patch::between(&current, &next).expect("these changes fit a patch");
            let whole = RoutingTable::compile(&next);
            table = match table.patched(&current, &patch) {
                Some(table) => {
                    assert_eq!(shape(&table), shape(&whole), "step {step}");
                    assert_eq!(table.version(), next.version);
                    patched += 1;
                    table
                }
                None => {
                    compiled += 1;
                    whole
                }
            };
            current = next;
        }
        // Compiled again only when listeners changed or a gap between labels ran out.
        assert!(patched > 800 && compiled > 5, "patched {patched}, compiled {compiled}");
    }

    #[test]
    fn a_patch_copies_only_the_buckets_it_changes() {
        let on = |name: &str, host: &str| Arc::new(route(name, &[host], vec![prefix("/")]));
        let (a, b, any) = (on("a", "a.test"), on("b", "b.test"), Arc::new(route("any", &[], vec![prefix("/")])));
        let old = Snapshot { version: "1".into(), listeners: vec![listener("http", 80, vec![a.clone(), b, any])] };
        let table = RoutingTable::compile(&old);

        let mut new = old.clone();
        new.version = "2".into();
        new.listeners[0].routes[0] = on("a2", "a.test");
        let patch = Patch::between(&old, &new).unwrap();
        let next = table.patched(&old, &patch).unwrap();
        assert_eq!(get(&next, "a.test", "/"), Some("a2"));
        assert_eq!(get(&next, "b.test", "/"), Some("b"));

        let (before, after) = (&table.ports[&80], &next.ports[&80]);
        assert!(Arc::ptr_eq(&before.rest, &after.rest));
        let same_parts = before.exact.parts.iter().zip(&after.exact.parts).filter(|(a, b)| Arc::ptr_eq(a, b)).count();
        assert_eq!(same_parts, PARTS - 1);
        // The route that stayed keeps its place in the turn between endpoints.
        let entry = |table: &RoutingTable| table.ports[&80].exact.get("b.test")[0].clone();
        assert!(Arc::ptr_eq(&entry(&table), &entry(&next)));

        // A patch for another snapshot, or one that changes listeners, is not for this.
        assert!(next.patched(&old, &patch).is_none());
        let mut more = new.clone();
        more.version = "3".into();
        more.listeners.push(listener("other", 81, vec![]));
        assert!(next.patched(&new, &Patch::between(&new, &more).unwrap()).is_none());
    }

    #[test]
    fn labels_stay_in_order_until_a_gap_runs_out() {
        let labels = relabel(&[], &[], 0..3).unwrap();
        assert_eq!(labels.labels, [LABEL_GAP, 2 * LABEL_GAP, 3 * LABEL_GAP]);
        // One goes, two come in next to each other and one at the end.
        let next = relabel(&labels.labels, &[1], [1, 2, 4].into_iter()).unwrap();
        assert_eq!(next.gone, [2 * LABEL_GAP]);
        assert_eq!(next.labels.len(), 5);
        assert!(next.labels.is_sorted_by(|a, b| a < b));
        assert_eq!(next.come, [next.labels[1], next.labels[2], next.labels[4]]);
        assert_eq!(next.labels[4], 4 * LABEL_GAP);

        assert!(relabel(&labels.labels, &[3], 0..0).is_none());
        assert!(relabel(&labels.labels, &[], [5].into_iter()).is_none());
        // Halving the first gap ends after 32 routes.
        let mut front = labels.labels;
        let mut turns = 0;
        while let Some(next) = relabel(&front, &[], [0].into_iter()) {
            assert!(next.labels.is_sorted_by(|a, b| a < b));
            front = next.labels;
            turns += 1;
        }
        assert_eq!(turns, 32);
    }

    /// Prints what a change costs the proxy at 5,000 routes. Run it by name
    /// with `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn time_a_change_among_many_routes() {
        let app = |n: usize, third: &str| {
            let hosts = [format!("app-{n}-0.test"), format!("app-{n}-1.test"), format!("app-{n}-{third}.test")];
            Arc::new(route(&format!("app-{n}"), &hosts.each_ref().map(String::as_str), vec![prefix("/")]))
        };
        let routes: Vec<Arc<Route>> = (0..5_000).map(|n| app(n, "2")).collect();
        let mut current = Snapshot { version: "0".into(), listeners: vec![listener("http", 80, routes)] };
        let started = std::time::Instant::now();
        let mut table = RoutingTable::compile(&current);
        println!("compile: {:?}", started.elapsed());

        const CHANGES: u32 = 1_000;
        let (mut patching, mut applying) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        for change in 0..CHANGES {
            let mut next = current.clone();
            next.version = (change + 1).to_string();
            let at = (change as usize * 37) % 5_000;
            next.listeners[0].routes[at] = app(at, if change % 2 == 0 { "2x" } else { "2" });
            let patch = Patch::between(&current, &next).unwrap();
            let started = std::time::Instant::now();
            table = table.patched(&current, &patch).unwrap();
            patching += started.elapsed();
            let started = std::time::Instant::now();
            patch.apply_to(&mut current).unwrap();
            applying += started.elapsed();
        }
        println!("a change: table {:?}, snapshot {:?}", patching / CHANGES, applying / CHANGES);
    }
}
