//! How each gateway keeps `attachedRoutes` in its status while routes are
//! created back to back: how often it writes the count and how far behind
//! the count is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use kube::ResourceExt;
use kube::runtime::{WatchStreamExt, watcher};
use serde::Serialize;
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, GATEWAY_API, NAMESPACE, route, to};
use crate::report::{self, note};

const BACKEND: &str = "backend";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Routes to create.
    #[arg(long, default_value_t = 500)]
    routes: usize,
    /// Milliseconds to wait between two routes.
    #[arg(long, default_value_t = 0)]
    grace_ms: u64,
    /// Seconds to wait for the full count after the last route.
    #[arg(long, default_value_t = 120)]
    timeout: u64,
}

/// The counts a gateway wrote, each with the seconds since the test began.
#[derive(Default)]
struct Seen {
    counts: Vec<(f64, u64)>,
}

#[derive(Serialize)]
struct Row {
    gateway: String,
    /// Times the count in the status changed.
    writes: usize,
    final_count: u64,
    /// Seconds from the last route to the full count. None: never reached.
    behind_s: Option<f64>,
    /// Most routes the count was behind by, at the moment of a write.
    series: Vec<(f64, u64)>,
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    cluster.delete_routes("attached").await?;
    tokio::time::sleep(Duration::from_secs(5)).await;

    let seen: Arc<Mutex<HashMap<String, Seen>>> = Arc::default();
    let started = Instant::now();
    let watch = {
        let seen = seen.clone();
        let api = cluster.api(GATEWAY_API, "Gateway", None);
        tokio::spawn(async move {
            let mut gateways =
                std::pin::pin!(watcher(api, watcher::Config::default()).default_backoff().applied_objects());
            while let Some(Ok(gateway)) = gateways.next().await {
                let count =
                    gateway.data.pointer("/status/listeners/0/attachedRoutes").and_then(Value::as_u64).unwrap_or(0);
                let mut seen = seen.lock().expect("seen");
                let counts = &mut seen.entry(gateway.name_any()).or_default().counts;
                if counts.last().is_none_or(|(_, last)| *last != count) {
                    counts.push((started.elapsed().as_secs_f64(), count));
                }
            }
        })
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let count_of = |name: &str| {
        seen.lock().expect("seen").get(name).and_then(|seen| seen.counts.last().map(|(_, count)| *count)).unwrap_or(0)
    };
    let before: Vec<u64> = gateways.iter().map(|gateway| count_of(gateway.name())).collect();

    for index in 0..args.routes {
        let name = format!("attached-{index}");
        let host = format!("{name}.bench.test");
        cluster.apply(&route(NAMESPACE, &name, "attached", &[host], &gateways, to(BACKEND, 80))).await?;
        tokio::time::sleep(Duration::from_millis(args.grace_ms)).await;
    }
    let created = Instant::now();
    note!("{} routes created in {:.1} s", args.routes, started.elapsed().as_secs_f64() - 2.0);

    let full = |index: usize| before[index] + args.routes as u64;
    while created.elapsed() < Duration::from_secs(args.timeout) {
        if gateways.iter().enumerate().all(|(index, gateway)| count_of(gateway.name()) >= full(index)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    watch.abort();
    let created_at = created.duration_since(started).as_secs_f64();
    let seen = std::mem::take(&mut *seen.lock().expect("seen"));
    cluster.delete_routes("attached").await?;

    let rows: Vec<Row> = gateways
        .iter()
        .enumerate()
        .map(|(index, gateway)| {
            let counts = seen.get(gateway.name()).map(|seen| seen.counts.clone()).unwrap_or_default();
            let reached =
                counts.iter().find(|(_, count)| *count >= full(index)).map(|(at, _)| (at - created_at).max(0.0));
            Row {
                gateway: gateway.name().to_string(),
                // The first count is the one from before the test.
                writes: counts.len().saturating_sub(1),
                final_count: counts.last().map_or(0, |(_, count)| *count)
                    - before[index].min(counts.last().map_or(0, |(_, count)| *count)),
                behind_s: reached,
                series: counts,
            }
        })
        .collect();

    println!("\n## The count of attached routes in the Gateway's status, {} routes", args.routes);
    let headers = ["gateway", "status writes", "count at the end", "full count after the last route (s)"];
    let cells = |row: &Row| {
        vec![row.gateway.clone(), row.writes.to_string(), row.final_count.to_string(), report::or_dash(row.behind_s, 2)]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    report::result("attached", json!({"routes": args.routes, "grace_ms": args.grace_ms}), json!(rows));
    Ok(())
}
