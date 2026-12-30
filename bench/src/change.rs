//! Requests that fail while a route that serves traffic is changed. Each
//! change moves the route to the other port of the backend and gives the
//! response header that names the change a new value. It has to be served
//! without a failed request.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Serialize;
use serde_json::json;

use crate::Common;
use crate::cluster::{Cluster, Gateway, NAMESPACE, route};
use crate::http::Prober;
use crate::load::{Load, Summary};
use crate::report::{self, note};

const HOST: &str = "change.bench.test";
const BACKEND: &str = "backend";
/// The response header the route sets, with the number of the change.
const CHANGE_HEADER: &str = "x-bench-change";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Changes to make.
    #[arg(long, default_value_t = 20)]
    iterations: usize,
    /// Milliseconds between two changes.
    #[arg(long, default_value_t = 1000)]
    grace_ms: u64,
    /// Clients that send requests.
    #[arg(long, default_value_t = 32)]
    workers: usize,
}

#[derive(Serialize)]
struct Row {
    gateway: String,
    passed: bool,
    #[serde(flatten)]
    traffic: Summary,
    /// Changes the gateway served within 30 s.
    applied: usize,
    changes: usize,
    apply_p50_ms: Option<f64>,
    apply_max_ms: Option<f64>,
}

/// The route after its `change`th change. The header says which change a
/// response comes from; the backend port alternates.
fn form(gateway: &Gateway, change: usize) -> serde_json::Value {
    let header = json!({"type": "ResponseHeaderModifier", "responseHeaderModifier": {
        "set": [{"name": CHANGE_HEADER, "value": change.to_string()}],
    }});
    let port = if change.is_multiple_of(2) { 80 } else { 8080 };
    let rules = json!([{"filters": [header], "backendRefs": [{"name": BACKEND, "port": port}]}]);
    route(NAMESPACE, "change", "change", &[HOST.to_string()], std::slice::from_ref(gateway), rules)
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    let prober = Prober::new();

    let mut rows = Vec::new();
    for gateway in &gateways {
        cluster.delete_routes("change").await?;
        cluster.apply(&form(gateway, 0)).await?;
        if prober.until_ok(&gateway.address, HOST, Duration::from_secs(120)).await.is_none() {
            note!("{} does not serve the route, left out", gateway.name());
            continue;
        }
        let load = Load::start(&prober, &gateway.address, HOST, args.workers);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut applied = Vec::new();
        for change in 1..=args.iterations {
            let wanted = change.to_string();
            let started = Instant::now();
            cluster.apply(&form(gateway, change)).await?;
            // A probe of its own, so a change that is not served is seen.
            while started.elapsed() < Duration::from_secs(30) {
                let reply = prober.get(&gateway.address, HOST, "/", Duration::from_secs(2)).await;
                if reply.is_ok_and(|reply| reply.header(CHANGE_HEADER) == Some(wanted.as_str())) {
                    applied.push(report::millis(started.elapsed()));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(args.grace_ms)).await;
        }
        let traffic = load.stop().await;
        note!(
            "{}: {} requests, {} failed, {} of {} changes served",
            gateway.name(),
            traffic.requests,
            traffic.failed,
            applied.len(),
            args.iterations
        );
        rows.push(Row {
            gateway: gateway.name().to_string(),
            passed: traffic.failed == 0 && applied.len() == args.iterations,
            traffic,
            applied: applied.len(),
            changes: args.iterations,
            apply_p50_ms: report::percentile(&mut applied, 50.0),
            apply_max_ms: report::percentile(&mut applied, 100.0),
        });
    }
    cluster.delete_routes("change").await?;

    println!("\n## Changing a route under traffic, {} changes", args.iterations);
    let headers =
        ["gateway", "result", "requests", "failed", "failures", "changes served", "change p50 ms", "change max ms"];
    let cells = |row: &Row| {
        vec![
            row.gateway.clone(),
            report::verdict(row.passed).to_string(),
            row.traffic.requests.to_string(),
            row.traffic.failed.to_string(),
            row.traffic.failures_text(),
            format!("{}/{}", row.applied, row.changes),
            report::or_dash(row.apply_p50_ms, 0),
            report::or_dash(row.apply_max_ms, 0),
        ]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    report::result(
        "change",
        json!({"iterations": args.iterations, "grace_ms": args.grace_ms, "workers": args.workers}),
        json!(rows),
    );
    Ok(())
}
