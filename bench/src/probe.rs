//! Time from creating a route to the gateway serving it. Routes are made one
//! at a time, each after all gateways serve the one before, or with `--burst`
//! back to back while every gateway is asked for them in order.

use std::time::{Duration, Instant};

use anyhow::Result;
use futures::future::join_all;
use serde::Serialize;
use serde_json::json;

use crate::Common;
use crate::cluster::{Cluster, Gateway, NAMESPACE, route, to};
use crate::http::Prober;
use crate::report::{self, note};

const BACKEND: &str = "backend";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Routes to create.
    #[arg(long, default_value_t = 300)]
    routes: usize,
    /// Create the routes back to back, without waiting for them to be served.
    #[arg(long)]
    burst: bool,
    /// Milliseconds to wait between two routes.
    #[arg(long, default_value_t = 0)]
    grace_ms: u64,
    /// Seconds after which a route counts as not served.
    #[arg(long, default_value_t = 60)]
    timeout: u64,
}

/// What one gateway did with one route.
#[derive(Clone, Copy, Default)]
struct Sample {
    /// Time until the first 200. None when it did not come.
    served_ms: Option<f64>,
    /// Answers before the 200 that were not a 404: how many, and the last.
    odd: u32,
    last_odd: u16,
    /// Whether the route gave something else after its first 200.
    unstable: bool,
}

#[derive(Serialize)]
struct Row {
    gateway: String,
    routes: usize,
    p50_ms: Option<f64>,
    p90_ms: Option<f64>,
    p99_ms: Option<f64>,
    max_ms: Option<f64>,
    not_served: usize,
    odd_answers: u32,
    /// Statuses of those answers. 0 is no answer.
    odd_statuses: Vec<u16>,
    unstable: usize,
    /// Time to serve each route, in the order they were made. -1: not served.
    series_ms: Vec<f64>,
}

fn host(index: usize) -> String {
    format!("probe-{index}.bench.test")
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    cluster.delete_routes("probe").await?;
    let prober = Prober::new();
    let limit = Duration::from_secs(args.timeout);
    let manifest =
        |index: usize| route(NAMESPACE, &format!("probe-{index}"), "probe", &[host(index)], &gateways, to(BACKEND, 80));

    let samples: Vec<Vec<Sample>> = if args.burst {
        let mut queues = Vec::new();
        let mut probers = Vec::new();
        for gateway in &gateways {
            let (queue, mut applied) = tokio::sync::mpsc::unbounded_channel::<(usize, Instant)>();
            let (prober, gateway) = (prober.clone(), gateway.clone());
            queues.push(queue);
            probers.push(tokio::spawn(async move {
                let mut samples = Vec::new();
                while let Some((index, at)) = applied.recv().await {
                    samples.push(served(&prober, &gateway, &host(index), at, limit).await);
                }
                samples
            }));
        }
        let started = Instant::now();
        for index in 0..args.routes {
            let at = Instant::now();
            cluster.apply(&manifest(index)).await?;
            for queue in &queues {
                let _ = queue.send((index, at));
            }
            tokio::time::sleep(Duration::from_millis(args.grace_ms)).await;
        }
        note!("{} routes created in {:.1} s", args.routes, started.elapsed().as_secs_f64());
        drop(queues);
        let mut samples = Vec::new();
        for prober in probers {
            samples.push(prober.await?);
        }
        samples
    } else {
        let mut samples = vec![Vec::new(); gateways.len()];
        for index in 0..args.routes {
            let at = Instant::now();
            cluster.apply(&manifest(index)).await?;
            let host = host(index);
            let found = join_all(gateways.iter().map(|gateway| served(&prober, gateway, &host, at, limit))).await;
            for (samples, sample) in samples.iter_mut().zip(found) {
                samples.push(sample);
            }
            if (index + 1) % 100 == 0 {
                note!("{} routes", index + 1);
            }
            tokio::time::sleep(Duration::from_millis(args.grace_ms)).await;
        }
        samples
    };
    cluster.delete_routes("probe").await?;

    let rows: Vec<Row> = gateways.iter().zip(&samples).map(|(gateway, samples)| row(gateway.name(), samples)).collect();
    println!(
        "\n## Time from creating a route to serving it, {} routes{}",
        args.routes,
        if args.burst { ", created back to back" } else { "" }
    );
    let headers = [
        "gateway",
        "p50 ms",
        "p90 ms",
        "p99 ms",
        "max ms",
        "not served",
        "answers other than 404 before",
        "unstable after",
    ];
    let cells = |row: &Row| {
        vec![
            row.gateway.clone(),
            report::or_dash(row.p50_ms, 1),
            report::or_dash(row.p90_ms, 1),
            report::or_dash(row.p99_ms, 1),
            report::or_dash(row.max_ms, 1),
            row.not_served.to_string(),
            if row.odd_answers == 0 {
                "0".to_string()
            } else {
                format!(
                    "{} ({})",
                    row.odd_answers,
                    row.odd_statuses.iter().map(u16::to_string).collect::<Vec<_>>().join(", ")
                )
            },
            row.unstable.to_string(),
        ]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    let test = if args.burst { "probe-burst" } else { "probe" };
    report::result(
        test,
        json!({"routes": args.routes, "grace_ms": args.grace_ms, "timeout_s": args.timeout}),
        json!(rows),
    );
    Ok(())
}

/// Asks for a route until it answers 200, counting from `applied`.
async fn served(prober: &Prober, gateway: &Gateway, host: &str, applied: Instant, limit: Duration) -> Sample {
    let mut sample = Sample::default();
    let started = Instant::now();
    loop {
        match prober.status(&gateway.address, host).await {
            200 => break,
            404 => {}
            other => {
                sample.odd += 1;
                sample.last_odd = other;
            }
        }
        if started.elapsed() > limit {
            return sample;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    sample.served_ms = Some(report::millis(applied.elapsed()));
    for _ in 0..5 {
        sample.unstable |= prober.status(&gateway.address, host).await != 200;
    }
    sample
}

fn row(gateway: &str, samples: &[Sample]) -> Row {
    let mut served: Vec<f64> = samples.iter().filter_map(|sample| sample.served_ms).collect();
    Row {
        gateway: gateway.to_string(),
        routes: samples.len(),
        p50_ms: report::percentile(&mut served, 50.0),
        p90_ms: report::percentile(&mut served, 90.0),
        p99_ms: report::percentile(&mut served, 99.0),
        max_ms: report::percentile(&mut served, 100.0),
        not_served: samples.len() - served.len(),
        odd_answers: samples.iter().map(|sample| sample.odd).sum(),
        odd_statuses: {
            let mut statuses: Vec<u16> =
                samples.iter().filter(|sample| sample.odd > 0).map(|sample| sample.last_odd).collect();
            statuses.sort_unstable();
            statuses.dedup();
            statuses
        },
        unstable: samples.iter().filter(|sample| sample.unstable).count(),
        series_ms: samples.iter().map(|sample| sample.served_ms.unwrap_or(-1.0)).collect(),
    }
}
