//! CPU, memory and network of each gateway under many routes: namespaces
//! full of routes, each with a Service and endpoints of its own, are created,
//! then a route and a Service's endpoints change every second or two, then
//! everything is deleted.

use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use futures::future::join_all;
use futures::{StreamExt, TryStreamExt};
use k8s_openapi::api::core::v1::Namespace;
use kube::api::{Api, ListParams};
use serde::Serialize;
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, Gateway, NAMESPACE, TEST_LABEL, route, to};
use crate::http::Prober;
use crate::report::{self, note};
use crate::usage::{GatewayMemory, GatewayUse, Usage, Used};

pub const BACKEND: &str = "backend";
const KEEPALIVE_HOST: &str = "keepalive.bench.test";
/// API requests in flight while everything is created.
pub const WRITERS: usize = 16;
/// The shortest time over which the kubelet's stats give a rate.
pub const MEASURABLE: Duration = Duration::from_secs(45);

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Namespaces to create.
    #[arg(long, default_value_t = 10)]
    namespaces: usize,
    /// Routes in each namespace.
    #[arg(long, default_value_t = 10)]
    routes: usize,
    /// Seconds of steady changes once everything is created.
    #[arg(long, default_value_t = 300)]
    steady: u64,
    /// Seconds to watch after everything is deleted.
    #[arg(long, default_value_t = 60)]
    settle: u64,
    /// Seconds a gateway has to serve all routes.
    #[arg(long, default_value_t = 600)]
    converge: u64,
    /// Keep long requests open through every gateway while routes change.
    #[arg(long)]
    keepalive: bool,
    /// Seconds a long request takes. Envoy ends a request after 15 by default.
    #[arg(long, default_value_t = 10)]
    hold: u64,
}

#[derive(Serialize)]
pub struct Row {
    pub gateway: String,
    /// Seconds from the last object created to every checked route served.
    pub served_all_after_s: Option<f64>,
    /// Requests to routes that exist, sent while routes and endpoints change.
    pub checks: u64,
    pub failed_checks: u64,
    pub long_requests: u64,
    pub failed_long_requests: u64,
    pub idle: GatewayUse,
    pub create: GatewayUse,
    pub steady: GatewayUse,
    /// From the first object created to the end of the steady changes.
    pub whole: GatewayUse,
    /// The time to settle after everything was deleted.
    pub after_cleanup: GatewayUse,
    /// Memory at the end of that time.
    pub kept: GatewayMemory,
    /// Dollars a year for 3 controllers and 30 proxies of this size.
    pub yearly_cost: f64,
}

/// Small numbers that differ from run to run.
pub struct Dice(u64);

impl Dice {
    pub fn new() -> Self {
        Self(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(1, |since| since.as_nanos() as u64) | 1)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }
}

fn namespace(index: usize) -> String {
    format!("scale-{index}")
}

fn host(namespace_index: usize, route_index: usize, host_index: &str) -> String {
    format!("app-{route_index}-{host_index}.{}.bench.test", namespace(namespace_index))
}

/// A route with three host names. `changed` gives the third another name.
fn app_route(namespace_index: usize, route_index: usize, gateways: &[Gateway], changed: bool) -> Value {
    let hosts =
        ["0", "1", if changed { "2x" } else { "2" }].map(|host_index| host(namespace_index, route_index, host_index));
    let name = format!("app-{route_index}");
    route(&namespace(namespace_index), &name, "scale", &hosts, gateways, to(&name, 80))
}

/// A Service with the two ports of the shared backend.
pub fn service(namespace: &str, name: &str) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {"ports": [{"name": "http", "port": 80, "targetPort": 8080}, {"name": "http-alt", "port": 8080, "targetPort": 8081}]},
    })
}

/// The endpoints of a Service: pods of the shared backend.
pub fn endpoints(namespace: &str, name: &str, addresses: &[String]) -> Value {
    let endpoints: Vec<Value> =
        addresses.iter().map(|address| json!({"addresses": [address], "conditions": {"ready": true}})).collect();
    json!({
        "apiVersion": "discovery.k8s.io/v1",
        "kind": "EndpointSlice",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {"kubernetes.io/service-name": name, "endpointslice.kubernetes.io/managed-by": "windgap-bench"},
        },
        "addressType": "IPv4",
        "endpoints": endpoints,
        "ports": [{"name": "http", "port": 8080, "protocol": "TCP"}, {"name": "http-alt", "port": 8081, "protocol": "TCP"}],
    })
}

/// The yearly price of memory and CPU of a fleet: on-demand prices,
/// 3 controllers, 30 proxies and 1.5 for unused room.
pub fn yearly_cost(whole: &GatewayUse) -> f64 {
    let price = |used: &Used| used.memory_mib / 1024.0 * 38.94 + used.cores * 354.6;
    (whole.control.as_ref().map_or(0.0, price) * 3.0 + price(&whole.data) * 30.0) * 1.5
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    let addresses = cluster.backend_addresses(BACKEND).await?;
    let usage = Usage::start(&cluster).await?;
    let prober = Prober::new();
    let mut dice = Dice::new();
    let total = args.namespaces * args.routes;
    delete_namespaces(&cluster, "scale").await?;

    let idle_from = SystemTime::now();
    tokio::time::sleep(Duration::from_secs(20)).await;
    let create_from = SystemTime::now();

    note!("creating {} namespaces with {} routes each", args.namespaces, args.routes);
    let started = Instant::now();
    for index in 0..args.namespaces {
        cluster.namespace(&namespace(index), "scale").await?;
    }
    let apps = (0..args.namespaces)
        .flat_map(|namespace_index| (0..args.routes).map(move |route_index| (namespace_index, route_index)));
    futures::stream::iter(apps)
        .map(|(namespace_index, route_index)| {
            let (cluster, gateways, addresses) = (&cluster, &gateways, &addresses);
            async move {
                let (namespace, name) = (namespace(namespace_index), format!("app-{route_index}"));
                cluster.apply(&service(&namespace, &name)).await?;
                cluster.apply(&endpoints(&namespace, &name, &addresses[..1])).await?;
                cluster.apply(&app_route(namespace_index, route_index, gateways, false)).await
            }
        })
        .buffer_unordered(WRITERS)
        .try_collect::<()>()
        .await?;
    let created = Instant::now();
    note!("{total} routes created in {:.1} s", started.elapsed().as_secs_f64());

    // The last route and some others stand for all of them.
    let mut sample = vec![(args.namespaces - 1, args.routes - 1)];
    sample.extend((0..total.min(30)).map(|_| (dice.below(args.namespaces), dice.below(args.routes))));
    let limit = Duration::from_secs(args.converge);
    let served = join_all(gateways.iter().map(|gateway| serves_all(&prober, gateway, &sample, created, limit))).await;
    for (gateway, served) in gateways.iter().zip(&served) {
        match served {
            Some(seconds) => {
                note!("{} serves all routes {seconds:.1} s after the last one was created", gateway.name())
            }
            None => note!("{} does not serve all routes after {} s", gateway.name(), args.converge),
        }
    }

    if args.keepalive {
        cluster
            .apply(&route(NAMESPACE, "keepalive", "scale", &[KEEPALIVE_HOST.to_string()], &gateways, to(BACKEND, 80)))
            .await?;
        for gateway in &gateways {
            prober.until_ok(&gateway.address, KEEPALIVE_HOST, Duration::from_secs(60)).await;
        }
    }
    // Long enough for the kubelet to show what creating cost.
    tokio::time::sleep(MEASURABLE.saturating_sub(started.elapsed())).await;
    let steady_from = SystemTime::now();
    note!("{} s of changes: a route every second, endpoints every two", args.steady);
    let until = Instant::now() + Duration::from_secs(args.steady);
    let change_routes = async {
        let mut dice = Dice::new();
        let mut changed = std::collections::HashSet::new();
        while Instant::now() < until {
            let app = (dice.below(args.namespaces), dice.below(args.routes));
            let now_changed = changed.insert(app) || !changed.remove(&app);
            if let Err(error) = cluster.apply(&app_route(app.0, app.1, &gateways, now_changed)).await {
                note!("{error:#}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let change_endpoints = async {
        let mut dice = Dice::new();
        let mut grown = std::collections::HashSet::new();
        while Instant::now() < until {
            let app = (dice.below(args.namespaces), dice.below(args.routes));
            let now_grown = grown.insert(app) || !grown.remove(&app);
            let addresses = if now_grown { &addresses[..] } else { &addresses[..1] };
            let (namespace, name) = (namespace(app.0), format!("app-{}", app.1));
            if let Err(error) = cluster.apply(&endpoints(&namespace, &name, addresses)).await {
                note!("{error:#}");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let check = |gateway: &Gateway| {
        let (prober, address) = (prober.clone(), gateway.address.clone());
        async move {
            let mut dice = Dice::new();
            let (mut checks, mut failed) = (0u64, 0u64);
            while Instant::now() < until {
                let host = host(dice.below(args.namespaces), dice.below(args.routes), "0");
                checks += 1;
                failed += u64::from(prober.status(&address, &host).await != 200);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            (checks, failed)
        }
    };
    let hold = |gateway: &Gateway| {
        let (prober, address, keepalive, hold) = (prober.clone(), gateway.address.clone(), args.keepalive, args.hold);
        async move {
            let mut requests = Vec::new();
            while keepalive && Instant::now() + Duration::from_secs(hold + 1) < until {
                let (prober, address) = (prober.clone(), address.clone());
                requests.push(tokio::spawn(async move {
                    let path = format!("/?delay={hold}s");
                    let reply = prober.get(&address, KEEPALIVE_HOST, &path, Duration::from_secs(hold + 15)).await;
                    reply.is_ok_and(|reply| reply.status == 200)
                }));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let done = join_all(requests).await;
            (done.len() as u64, done.iter().filter(|ok| !matches!(ok, Ok(true))).count() as u64)
        }
    };
    let (_, _, checks, held) = tokio::join!(
        change_routes,
        change_endpoints,
        join_all(gateways.iter().map(check)),
        join_all(gateways.iter().map(hold))
    );
    let steady_to = SystemTime::now();

    note!("deleting everything");
    cluster.delete_routes("scale").await?;
    delete_namespaces(&cluster, "scale").await?;
    let cleanup_to = SystemTime::now();
    tokio::time::sleep(Duration::from_secs(args.settle)).await;
    let end = SystemTime::now();

    let rows: Vec<Row> = gateways
        .iter()
        .enumerate()
        .map(|(index, gateway)| {
            let whole = usage.gateway(gateway, create_from, steady_to);
            Row {
                gateway: gateway.name().to_string(),
                served_all_after_s: served[index],
                checks: checks[index].0,
                failed_checks: checks[index].1,
                long_requests: held[index].0,
                failed_long_requests: held[index].1,
                idle: usage.gateway(gateway, idle_from, create_from),
                create: usage.gateway(gateway, create_from, steady_from),
                steady: usage.gateway(gateway, steady_from, steady_to),
                after_cleanup: usage.gateway(gateway, cleanup_to, end),
                kept: usage.held(gateway, end),
                yearly_cost: yearly_cost(&whole),
                whole,
            }
        })
        .collect();

    println!(
        "\n## {} namespaces with {} routes each ({total} routes): what the gateways used",
        args.namespaces, args.routes
    );
    print(&rows);
    let settings = json!({"namespaces": args.namespaces, "routes": args.routes, "steady_s": args.steady, "keepalive": args.keepalive, "hold_s": args.hold});
    let held = if args.keepalive { "-keepalive" } else { "" };
    report::result(&format!("scale-{}x{}{held}", args.namespaces, args.routes), settings, json!(rows));
    Ok(())
}

/// The tables of a test that records what the gateways used.
pub fn print(rows: &[Row]) {
    for (title, part) in [("Controller", true), ("Proxy", false)] {
        println!("{title}:");
        let headers = [
            "gateway",
            "idle MiB",
            "CPU creating",
            "CPU steady",
            "most MiB",
            "MiB after cleanup",
            "network steady kB/s",
        ];
        let pick = |used: &GatewayUse| if part { used.control } else { Some(used.data) };
        let cells = |row: &Row| {
            vec![
                row.gateway.clone(),
                report::or_dash(pick(&row.idle).map(|used| used.memory_mib), 0),
                report::or_dash(pick(&row.create).map(|used| used.cores), 3),
                report::or_dash(pick(&row.steady).map(|used| used.cores), 3),
                report::or_dash(pick(&row.whole).map(|used| used.memory_mib), 0),
                report::or_dash(if part { row.kept.control } else { Some(row.kept.data) }, 0),
                report::or_dash(pick(&row.steady).map(|used| used.network_kbps), 1),
            ]
        };
        report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    }
    println!("How they served:");
    let headers = [
        "gateway",
        "all routes served after (s)",
        "checks",
        "failed checks",
        "long requests",
        "failed long requests",
        "cost a year ($)",
    ];
    let cells = |row: &Row| {
        vec![
            row.gateway.clone(),
            row.served_all_after_s.map_or_else(|| "never".to_string(), |seconds| format!("{seconds:.1}")),
            row.checks.to_string(),
            row.failed_checks.to_string(),
            row.long_requests.to_string(),
            row.failed_long_requests.to_string(),
            format!("{:.0}", row.yearly_cost),
        ]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
}

/// Seconds after `created` at which the gateway serves every sampled route.
async fn serves_all(
    prober: &Prober,
    gateway: &Gateway,
    sample: &[(usize, usize)],
    created: Instant,
    limit: Duration,
) -> Option<f64> {
    let mut waiting: Vec<String> =
        sample.iter().map(|(namespace_index, route_index)| host(*namespace_index, *route_index, "0")).collect();
    while created.elapsed() < limit {
        let mut still = Vec::new();
        for host in waiting {
            if prober.status(&gateway.address, &host).await != 200 {
                still.push(host);
            }
        }
        if still.is_empty() {
            return Some(created.elapsed().as_secs_f64());
        }
        waiting = still;
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    None
}

/// Deletes the namespaces of a test and waits until they are gone.
pub async fn delete_namespaces(cluster: &Cluster, test: &str) -> Result<()> {
    let namespaces = Api::<Namespace>::all(cluster.client.clone());
    let selected = ListParams::default().labels(&format!("{TEST_LABEL}={test}"));
    for namespace in namespaces.list(&selected).await? {
        let name = namespace.metadata.name.unwrap_or_default();
        cluster.delete("v1", "Namespace", None, &name).await?;
    }
    while !namespaces.list(&selected).await?.items.is_empty() {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cost_is_three_controllers_and_thirty_proxies() {
        let used = |cores, memory_mib| Used { cores, memory_mib, ..Used::default() };
        let whole = GatewayUse { control: Some(used(1.0, 1024.0)), data: used(0.5, 2048.0) };
        let (controller, proxy) = (38.94 + 354.6, 2.0 * 38.94 + 0.5 * 354.6);
        assert!((yearly_cost(&whole) - (controller * 3.0 + proxy * 30.0) * 1.5).abs() < 1e-6);
        let joined = GatewayUse { control: None, data: used(0.5, 2048.0) };
        assert!((yearly_cost(&joined) - proxy * 30.0 * 1.5).abs() < 1e-6);
    }

    #[test]
    fn a_changed_route_keeps_its_first_two_host_names() {
        let hosts = |changed| app_route(3, 7, &[], changed)["spec"]["hostnames"].clone();
        assert_eq!(
            hosts(false),
            json!(["app-7-0.scale-3.bench.test", "app-7-1.scale-3.bench.test", "app-7-2.scale-3.bench.test"])
        );
        assert_eq!(hosts(true)[2], json!("app-7-2x.scale-3.bench.test"));
        assert_eq!(hosts(true)[0], hosts(false)[0]);
    }
}
