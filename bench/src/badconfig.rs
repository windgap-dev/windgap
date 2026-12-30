//! Whether a route that a gateway cannot serve blocks the routes around it:
//! a good route, then a bad one, then another good one, which has to work.
//! The bad route is valid for the API but has a path expression with a
//! lookahead and a header value with a percent sign, one in each of two rules.

use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, GATEWAY_API, Gateway, NAMESPACE, route, to};
use crate::http::Prober;
use crate::report::{self, note};

const BACKEND: &str = "backend";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Seconds the route after the bad one has to start working.
    #[arg(long, default_value_t = 10)]
    timeout: u64,
}

#[derive(Serialize)]
struct Row {
    gateway: String,
    passed: bool,
    /// The route from before the bad one still works.
    earlier_route_works: bool,
    /// The route from after the bad one works.
    later_route_works: bool,
    /// For a gateway that was blocked: the later route works once the bad one is gone.
    recovers: Option<bool>,
    /// What the gateway's status says about the bad route.
    bad_route_status: String,
    /// What a request to the bad route gets.
    bad_route_answer: u16,
}

fn host(name: &str) -> String {
    format!("badconfig-{name}.bench.test")
}

fn good(name: &str, gateways: &[Gateway]) -> Value {
    route(NAMESPACE, &format!("badconfig-{name}"), "badconfig", &[host(name)], gateways, to(BACKEND, 80))
}

fn bad(gateways: &[Gateway]) -> Value {
    let backend = json!([{"name": BACKEND, "port": 80}]);
    let header = json!({"type": "ResponseHeaderModifier", "responseHeaderModifier": {"set": [{"name": "x-discount", "value": "100% off"}]}});
    let rules = json!([
        {"matches": [{"path": {"type": "RegularExpression", "value": "/(?=foo).*"}}], "backendRefs": backend},
        {"matches": [{"path": {"type": "PathPrefix", "value": "/"}}], "filters": [header], "backendRefs": backend},
    ]);
    route(NAMESPACE, "badconfig-bad", "badconfig", &[host("bad")], gateways, rules)
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    cluster.delete_routes("badconfig").await?;
    let prober = Prober::new();
    let limit = Duration::from_secs(args.timeout);

    note!("a good route");
    cluster.apply(&good("before", &gateways)).await?;
    for gateway in &gateways {
        if prober.until_ok(&gateway.address, &host("before"), Duration::from_secs(120)).await.is_none() {
            note!("{} does not serve the first route: its result means nothing", gateway.name());
        }
    }
    note!("the bad route");
    cluster.apply(&bad(&gateways)).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    note!("another good route");
    cluster.apply(&good("after", &gateways)).await?;

    let mut rows = Vec::new();
    for gateway in &gateways {
        let later = prober.until_ok(&gateway.address, &host("after"), limit).await.is_some();
        let earlier = prober.status(&gateway.address, &host("before")).await == 200;
        rows.push(Row {
            gateway: gateway.name().to_string(),
            passed: earlier && later,
            earlier_route_works: earlier,
            later_route_works: later,
            recovers: None,
            bad_route_status: String::new(),
            bad_route_answer: prober.status(&gateway.address, &host("bad")).await,
        });
    }
    let stored = cluster.api(GATEWAY_API, "HTTPRoute", Some(NAMESPACE)).get("badconfig-bad").await?;
    for (row, gateway) in rows.iter_mut().zip(&gateways) {
        row.bad_route_status = status_of(&stored.data, gateway);
    }

    note!("the bad route is removed");
    cluster.delete(GATEWAY_API, "HTTPRoute", Some(NAMESPACE), "badconfig-bad").await?;
    for (row, gateway) in rows.iter_mut().zip(&gateways) {
        if !row.later_route_works {
            row.recovers = Some(prober.until_ok(&gateway.address, &host("after"), limit).await.is_some());
        }
    }
    cluster.delete_routes("badconfig").await?;

    println!("\n## A route the gateway cannot serve, between two good ones");
    let headers = [
        "gateway",
        "result",
        "route before",
        "route after",
        "works once the bad one is gone",
        "request to the bad route",
        "status of the bad route",
    ];
    let works = |works: bool| if works { "works" } else { "BROKEN" }.to_string();
    let cells = |row: &Row| {
        vec![
            row.gateway.clone(),
            report::verdict(row.passed).to_string(),
            works(row.earlier_route_works),
            if row.later_route_works { "works".to_string() } else { "BLOCKED".to_string() },
            row.recovers.map_or("-", |recovers| if recovers { "yes" } else { "NO" }).to_string(),
            row.bad_route_answer.to_string(),
            row.bad_route_status.clone(),
        ]
    };
    report::table(&headers, &rows.iter().map(cells).collect::<Vec<_>>());
    report::result("bad-config", json!({"timeout_s": args.timeout}), json!(rows));
    Ok(())
}

/// The conditions a gateway set on a route, such as `Accepted=False (UnsupportedValue)`.
fn status_of(route: &Value, gateway: &Gateway) -> String {
    let parents = route.pointer("/status/parents").and_then(Value::as_array);
    let parent = parents
        .into_iter()
        .flatten()
        .find(|parent| parent.pointer("/parentRef/name").and_then(Value::as_str) == Some(gateway.target.name));
    let Some(parent) = parent else { return "no status".to_string() };
    let conditions = parent["conditions"].as_array().into_iter().flatten();
    let text = |condition: &Value| {
        let field = |name: &str| condition[name].as_str().unwrap_or("?").to_string();
        format!("{}={} ({})", field("type"), field("status"), field("reason"))
    };
    conditions.map(text).collect::<Vec<_>>().join(", ")
}
