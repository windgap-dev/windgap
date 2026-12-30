//! Requests that fail while the backend or the gateway's proxy is restarted
//! pod by pod. Backend pods serve for a while after they are told to stop, so
//! a failed request is the gateway's.

use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use serde_json::json;

use crate::Common;
use crate::cluster::{Cluster, NAMESPACE, route, to};
use crate::http::Prober;
use crate::load::{Load, Summary};
use crate::report::{self, note};

const HOST: &str = "rollout.bench.test";
const BACKEND: &str = "rollout-backend";

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Part {
    Backend,
    Gateway,
}

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// What to restart.
    #[arg(long, value_enum, default_value = "backend")]
    target: Part,
    /// Restarts for each gateway.
    #[arg(long, default_value_t = 2)]
    iterations: usize,
    /// Seconds of traffic after each restart.
    #[arg(long, default_value_t = 5)]
    settle: u64,
    /// Seconds a backend pod serves after it is told to stop.
    #[arg(long, default_value_t = 10)]
    drain: u32,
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
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 3, args.drain).await?;
    let prober = Prober::new();
    let part = if args.target == Part::Backend { "backend" } else { "gateway" };

    let mut rows = Vec::new();
    for gateway in &gateways {
        cluster.delete_routes("rollout").await?;
        let gateways = std::slice::from_ref(gateway);
        cluster.apply(&route(NAMESPACE, "rollout", "rollout", &[HOST.to_string()], gateways, to(BACKEND, 80))).await?;
        if prober.until_ok(&gateway.address, HOST, Duration::from_secs(120)).await.is_none() {
            note!("{} does not serve the route, left out", gateway.name());
            continue;
        }
        let (namespace, deployment) = match args.target {
            Part::Backend => (NAMESPACE.to_string(), BACKEND.to_string()),
            Part::Gateway => (gateway.target.data.to_string(), cluster.proxy_deployment(gateway).await?),
        };
        let load = Load::start(&prober, &gateway.address, HOST, args.workers);
        tokio::time::sleep(Duration::from_secs(2)).await;
        for _ in 0..args.iterations {
            cluster.restart(&namespace, &deployment).await?;
            if let Err(error) = cluster.rolled_out(&namespace, &deployment, Duration::from_secs(300)).await {
                note!("{}: {error}", gateway.name());
            }
            tokio::time::sleep(Duration::from_secs(args.settle)).await;
        }
        let traffic = load.stop().await;
        note!(
            "{}: {} requests, {} failed ({})",
            gateway.name(),
            traffic.requests,
            traffic.failed,
            traffic.failures_text()
        );
        rows.push(Row { gateway: gateway.name().to_string(), passed: traffic.failed == 0, traffic });
    }
    cluster.delete_routes("rollout").await?;

    println!("\n## Restarting the {part} under traffic, {} restarts", args.iterations);
    let headers = ["gateway", "result", "requests", "failed", "failures", "outages", "downtime ms", "longest ms"];
    let cells = |row: &Row| {
        vec![
            row.gateway.clone(),
            report::verdict(row.passed).to_string(),
            row.traffic.requests.to_string(),
            row.traffic.failed.to_string(),
            row.traffic.failures_text(),
            row.traffic.outages.to_string(),
            format!("{:.0}", row.traffic.downtime_ms),
            format!("{:.0}", row.traffic.longest_outage_ms),
        ]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    let settings =
        json!({"iterations": args.iterations, "settle_s": args.settle, "drain_s": args.drain, "workers": args.workers});
    report::result(&format!("rollout-{part}"), settings, json!(rows));
    Ok(())
}
