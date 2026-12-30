//! CPU, memory and network of each gateway under many ListenerSets: every
//! tenant has a Service, a certificate, a ListenerSet on each Gateway with a
//! wildcard host name and that certificate, and routes attached to its
//! ListenerSets. Then a route and a Service's endpoints change every second
//! or two, then everything is deleted.
//!
//! A gateway that does not serve the tenants over TLS is reported as such;
//! what it used is still listed, since it works through the same objects.

use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use futures::future::join_all;
use futures::{StreamExt, TryStreamExt};
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, GATEWAY_API, Gateway, TEST_LABEL};
use crate::http::Prober;
use crate::report::{self, note};
use crate::scale::{self, BACKEND, Dice, MEASURABLE, Row, WRITERS};
use crate::usage::Usage;

const TEST: &str = "listenerset";
const GATEWAY_GROUP: &str = "gateway.networking.k8s.io";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Namespaces to create.
    #[arg(long, default_value_t = 5)]
    namespaces: usize,
    /// Tenants in each namespace, each with a ListenerSet on every Gateway.
    #[arg(long, default_value_t = 10)]
    tenants: usize,
    /// Routes of each tenant.
    #[arg(long, default_value_t = 16)]
    routes: usize,
    /// Seconds of steady changes once everything is created.
    #[arg(long, default_value_t = 300)]
    steady: u64,
    /// Seconds to watch after everything is deleted.
    #[arg(long, default_value_t = 60)]
    settle: u64,
    /// Seconds a gateway has to serve all tenants.
    #[arg(long, default_value_t = 600)]
    converge: u64,
}

/// A tenant, by namespace and number.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Tenant(usize, usize);

impl Tenant {
    fn namespace(self) -> String {
        format!("{TEST}-{}", self.0)
    }

    fn name(self) -> String {
        format!("tenant-{}", self.1)
    }

    /// The domain the tenant's ListenerSets serve every name under.
    fn domain(self) -> String {
        format!("{}.{}.bench.test", self.name(), self.namespace())
    }

    fn host(self, route: usize) -> String {
        format!("app-{route}.{}", self.domain())
    }

    fn set(self, gateway: &Gateway) -> String {
        format!("{}-{}", self.name(), gateway.name())
    }

    /// A certificate for the tenant's domain, signed by nobody.
    fn certificate(self) -> Result<Value> {
        let made =
            rcgen::generate_simple_self_signed(vec![format!("*.{}", self.domain())]).context("making a certificate")?;
        Ok(json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": self.name(), "namespace": self.namespace()},
            "type": "kubernetes.io/tls",
            "stringData": {"tls.crt": made.cert.pem(), "tls.key": made.signing_key.serialize_pem()},
        }))
    }

    /// The tenant's listener on one Gateway: HTTPS for its domain, with its
    /// certificate, for routes of its namespace.
    fn listener_set(self, gateway: &Gateway) -> Value {
        json!({
            "apiVersion": GATEWAY_API,
            "kind": "ListenerSet",
            "metadata": {"name": self.set(gateway), "namespace": self.namespace(), "labels": {TEST_LABEL: TEST}},
            "spec": {
                "parentRef": {
                    "group": GATEWAY_GROUP,
                    "kind": "Gateway",
                    "name": gateway.target.name,
                    "namespace": gateway.target.namespace,
                },
                "listeners": [{
                    "name": "https",
                    "port": 443,
                    "protocol": "HTTPS",
                    "hostname": format!("*.{}", self.domain()),
                    "tls": {"mode": "Terminate", "certificateRefs": [{"name": self.name()}]},
                    "allowedRoutes": {"namespaces": {"from": "Same"}},
                }],
            },
        })
    }

    /// A route on the tenant's ListenerSets. `changed` gives it a second
    /// host name.
    fn route(self, route: usize, gateways: &[Gateway], changed: bool) -> Value {
        let parents: Vec<Value> = gateways
            .iter()
            .map(|gateway| json!({"group": GATEWAY_GROUP, "kind": "ListenerSet", "name": self.set(gateway)}))
            .collect();
        let mut hosts = vec![self.host(route)];
        if changed {
            hosts.push(format!("alt-{route}.{}", self.domain()));
        }
        json!({
            "apiVersion": GATEWAY_API,
            "kind": "HTTPRoute",
            "metadata": {
                "name": format!("{}-app-{route}", self.name()),
                "namespace": self.namespace(),
                "labels": {TEST_LABEL: TEST},
            },
            "spec": {
                "parentRefs": parents,
                "hostnames": hosts,
                "rules": [{"backendRefs": [{"name": self.name(), "port": 80}]}],
            },
        })
    }
}

async fn serves(prober: &Prober, gateway: &Gateway, host: &str) -> bool {
    let reply = prober.get_secure(&gateway.address, host, "/", Duration::from_secs(2)).await;
    reply.is_ok_and(|reply| reply.status == 200)
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    let addresses = cluster.backend_addresses(BACKEND).await?;
    let usage = Usage::start(&cluster).await?;
    let prober = Prober::new();
    let mut dice = Dice::new();
    let tenants = args.namespaces * args.tenants;
    let total = tenants * args.routes;
    scale::delete_namespaces(&cluster, TEST).await?;

    let idle_from = SystemTime::now();
    tokio::time::sleep(Duration::from_secs(20)).await;
    let create_from = SystemTime::now();

    note!(
        "creating {} namespaces with {} tenants each: a ListenerSet on each of {} gateways and {} routes for every tenant",
        args.namespaces,
        args.tenants,
        gateways.len(),
        args.routes
    );
    let started = Instant::now();
    for index in 0..args.namespaces {
        cluster.namespace(&format!("{TEST}-{index}"), TEST).await?;
    }
    let all = (0..args.namespaces).flat_map(|namespace| (0..args.tenants).map(move |tenant| Tenant(namespace, tenant)));
    futures::stream::iter(all)
        .map(|tenant| {
            let (cluster, gateways, addresses, routes) = (&cluster, &gateways, &addresses, args.routes);
            async move {
                let (namespace, name) = (tenant.namespace(), tenant.name());
                cluster.apply(&scale::service(&namespace, &name)).await?;
                cluster.apply(&scale::endpoints(&namespace, &name, &addresses[..1])).await?;
                cluster.apply(&tenant.certificate()?).await?;
                for gateway in gateways {
                    cluster.apply(&tenant.listener_set(gateway)).await?;
                }
                for route in 0..routes {
                    cluster.apply(&tenant.route(route, gateways, false)).await?;
                }
                anyhow::Ok(())
            }
        })
        .buffer_unordered(WRITERS)
        .try_collect::<()>()
        .await?;
    let created = Instant::now();
    note!(
        "{tenants} tenants, {} ListenerSets and {total} routes created in {:.1} s",
        tenants * gateways.len(),
        started.elapsed().as_secs_f64()
    );

    // The last tenant and some others stand for all of them.
    let mut sample = vec![(Tenant(args.namespaces - 1, args.tenants - 1), args.routes - 1)];
    sample.extend(
        (0..tenants.min(30))
            .map(|_| (Tenant(dice.below(args.namespaces), dice.below(args.tenants)), dice.below(args.routes))),
    );
    let limit = Duration::from_secs(args.converge);
    let served = join_all(gateways.iter().map(|gateway| serves_all(&prober, gateway, &sample, created, limit))).await;
    for (gateway, served) in gateways.iter().zip(&served) {
        match served {
            Some(seconds) => {
                note!("{} serves all tenants {seconds:.1} s after the last object was created", gateway.name())
            }
            None => note!("{} does not serve all tenants after {} s", gateway.name(), args.converge),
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
            let route = (Tenant(dice.below(args.namespaces), dice.below(args.tenants)), dice.below(args.routes));
            let now_changed = changed.insert(route) || !changed.remove(&route);
            if let Err(error) = cluster.apply(&route.0.route(route.1, &gateways, now_changed)).await {
                note!("{error:#}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let change_endpoints = async {
        let mut dice = Dice::new();
        let mut grown = std::collections::HashSet::new();
        while Instant::now() < until {
            let tenant = Tenant(dice.below(args.namespaces), dice.below(args.tenants));
            let now_grown = grown.insert(tenant) || !grown.remove(&tenant);
            let addresses = if now_grown { &addresses[..] } else { &addresses[..1] };
            if let Err(error) = cluster.apply(&scale::endpoints(&tenant.namespace(), &tenant.name(), addresses)).await {
                note!("{error:#}");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    };
    let check = |gateway: &Gateway, serves_tenants: bool| {
        let (prober, gateway) = (prober.clone(), gateway.clone());
        async move {
            let mut dice = Dice::new();
            let (mut checks, mut failed) = (0u64, 0u64);
            // A gateway that never served the tenants has nothing to check.
            while serves_tenants && Instant::now() < until {
                let tenant = Tenant(dice.below(args.namespaces), dice.below(args.tenants));
                checks += 1;
                failed += u64::from(!serves(&prober, &gateway, &tenant.host(dice.below(args.routes))).await);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            (checks, failed)
        }
    };
    let checks = gateways.iter().zip(&served).map(|(gateway, served)| check(gateway, served.is_some()));
    let (_, _, checks) = tokio::join!(change_routes, change_endpoints, join_all(checks));
    let steady_to = SystemTime::now();

    note!("deleting everything");
    scale::delete_namespaces(&cluster, TEST).await?;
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
                long_requests: 0,
                failed_long_requests: 0,
                idle: usage.gateway(gateway, idle_from, create_from),
                create: usage.gateway(gateway, create_from, steady_from),
                steady: usage.gateway(gateway, steady_from, steady_to),
                after_cleanup: usage.gateway(gateway, cleanup_to, end),
                kept: usage.held(gateway, end),
                yearly_cost: scale::yearly_cost(&whole),
                whole,
            }
        })
        .collect();

    println!(
        "\n## {} namespaces with {} tenants each ({} ListenerSets on each gateway, {total} routes): what the gateways used",
        args.namespaces, args.tenants, tenants
    );
    scale::print(&rows);
    let settings = json!({
        "namespaces": args.namespaces, "tenants": args.tenants, "routes": args.routes, "steady_s": args.steady,
    });
    report::result(&format!("{TEST}-{}x{}", args.namespaces, args.tenants), settings, json!(rows));
    Ok(())
}

/// Seconds after `created` at which the gateway serves every sampled route
/// over TLS.
async fn serves_all(
    prober: &Prober,
    gateway: &Gateway,
    sample: &[(Tenant, usize)],
    created: Instant,
    limit: Duration,
) -> Option<f64> {
    let mut waiting: Vec<String> = sample.iter().map(|(tenant, route)| tenant.host(*route)).collect();
    while created.elapsed() < limit {
        let mut still = Vec::new();
        for host in waiting {
            if !serves(prober, gateway, &host).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::TARGETS;

    fn gateways() -> Vec<Gateway> {
        TARGETS.iter().take(2).map(|target| Gateway { target, address: "192.0.2.1".into() }).collect()
    }

    #[test]
    fn a_tenant_has_a_listener_set_on_each_gateway_and_routes_on_all_of_them() {
        let (tenant, gateways) = (Tenant(3, 7), gateways());
        let set = tenant.listener_set(&gateways[1]);
        assert_eq!(set["metadata"]["namespace"], "listenerset-3");
        assert_eq!(set["metadata"]["name"], format!("tenant-7-{}", gateways[1].name()));
        assert_eq!(set["spec"]["parentRef"]["name"], gateways[1].target.name);
        assert_eq!(set["spec"]["parentRef"]["namespace"], gateways[1].target.namespace);
        let listener = &set["spec"]["listeners"][0];
        assert_eq!(listener["hostname"], "*.tenant-7.listenerset-3.bench.test");
        assert_eq!(listener["tls"]["certificateRefs"][0]["name"], "tenant-7");

        let route = tenant.route(2, &gateways, false);
        let parents: Vec<_> =
            route["spec"]["parentRefs"].as_array().unwrap().iter().map(|p| (&p["kind"], &p["name"])).collect();
        assert_eq!(parents.len(), 2);
        assert!(parents.iter().all(|(kind, _)| *kind == "ListenerSet"));
        assert_eq!(*parents[0].1, json!(tenant.set(&gateways[0])));
        assert_eq!(route["spec"]["hostnames"], json!(["app-2.tenant-7.listenerset-3.bench.test"]));
        assert_eq!(tenant.route(2, &gateways, true)["spec"]["hostnames"][1], "alt-2.tenant-7.listenerset-3.bench.test");
    }

    #[test]
    fn the_certificate_of_a_tenant_covers_its_domain() {
        let secret = Tenant(0, 1).certificate().unwrap();
        assert_eq!(secret["type"], "kubernetes.io/tls");
        assert_eq!(secret["metadata"]["name"], "tenant-1");
        let certificate = secret["stringData"]["tls.crt"].as_str().unwrap();
        assert!(certificate.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(secret["stringData"]["tls.key"].as_str().unwrap().contains("PRIVATE KEY"));
    }
}
