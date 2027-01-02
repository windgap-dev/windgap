//! Requests per second and latency through each gateway, one gateway at a
//! time: at full speed for several numbers of connections, then at a fixed
//! rate. With `--payload` every request is a POST that uploads that many
//! bytes. The load comes from fortio, which the image carries.

use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, NAMESPACE, route, to};
use crate::http::Prober;
use crate::report::{self, note};
use crate::usage::Usage;

const HOST: &str = "traffic.bench.test";
const BACKEND: &str = "backend";

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Numbers of connections to run at full speed.
    #[arg(long, value_delimiter = ',', default_value = "16,64,256,1024")]
    connections: Vec<u32>,
    /// Seconds of each run. The kubelet needs about 40 to show a proxy's CPU.
    #[arg(long, default_value_t = 40)]
    seconds: u64,
    /// Requests per second of the latency run, over 64 connections. 0 skips it.
    #[arg(long, default_value_t = 5000)]
    rate: u32,
    /// Bytes each request uploads. 0 sends GET requests without a body.
    #[arg(long, default_value_t = 0)]
    payload: u64,
    /// Leave out the runs against the backend without a gateway.
    #[arg(long)]
    no_direct: bool,
}

/// What fortio asks a gateway for.
pub struct Asked<'a> {
    pub host: &'a str,
    /// Path and query.
    pub path: &'a str,
    /// Headers besides Host, each as `name: value`.
    pub headers: &'a [&'a str],
}

#[derive(Serialize)]
pub struct Run {
    pub gateway: String,
    connections: u32,
    /// Requests per second asked for. 0 is full speed.
    rate: u32,
    pub requests_per_second: f64,
    /// MiB uploaded per second. 0 without a payload.
    upload_mib_per_second: f64,
    pub p50_ms: f64,
    p90_ms: f64,
    pub p99_ms: f64,
    p999_ms: f64,
    max_ms: f64,
    pub requests: u64,
    /// Requests fortio sent before it started to count: not in `requests`.
    pub warmup: u64,
    /// Requests without a 200.
    pub failed: u64,
    /// CPU cores the proxy used. None for the backend alone.
    pub proxy_cores: Option<f64>,
    pub proxy_memory_mib: Option<f64>,
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    cluster.apply(&route(NAMESPACE, "traffic", "traffic", &[HOST.to_string()], &gateways, to(BACKEND, 80))).await?;
    let usage = Usage::start(&cluster).await?;
    let prober = Prober::new();

    let mut subjects: Vec<(String, String, Option<&str>)> = Vec::new();
    if !args.no_direct {
        subjects.push(("backend alone".to_string(), format!("{BACKEND}.{NAMESPACE}.svc.cluster.local"), None));
    }
    for gateway in &gateways {
        if prober.until_ok(&gateway.address, HOST, Duration::from_secs(120)).await.is_none() {
            note!("{} does not serve the route, left out", gateway.name());
            continue;
        }
        subjects.push((gateway.name().to_string(), gateway.address.clone(), Some(gateway.target.data)));
    }

    let mut runs = Vec::new();
    for (name, address, proxy) in &subjects {
        let mut plan: Vec<(u32, u32)> = args.connections.iter().map(|connections| (*connections, 0)).collect();
        if args.rate > 0 {
            plan.push((64, args.rate));
        }
        for (connections, rate) in plan {
            // Lets the connections of the run before close.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let started = SystemTime::now();
            let asked = Asked { host: HOST, path: "/", headers: &[] };
            let mut run = fortio(name, address, &asked, connections, rate, args.seconds, args.payload).await?;
            if let Some(namespace) = proxy {
                let used = usage.used(namespace, started, SystemTime::now());
                run.proxy_cores = Some(used.cores);
                run.proxy_memory_mib = Some(used.memory_mib);
            }
            note!(
                "{name}: {connections} connections, {} -> {:.0} requests/s, p99 {:.2} ms, {} failed",
                if rate == 0 { "full speed".to_string() } else { format!("{rate}/s") },
                run.requests_per_second,
                run.p99_ms,
                run.failed
            );
            runs.push(run);
        }
    }
    cluster.delete_routes("traffic").await?;

    let uploaded =
        if args.payload > 0 { format!(", {} bytes uploaded a request", args.payload) } else { String::new() };
    println!("\n## Throughput at full speed, {} s a run{uploaded}", args.seconds);
    let headers = [
        "gateway",
        "connections",
        "requests/s",
        "upload MiB/s",
        "p50 ms",
        "p99 ms",
        "failed",
        "proxy cores",
        "requests/s per core",
        "proxy MiB",
    ];
    report::table(&headers, &rows(runs.iter().filter(|run| run.rate == 0)));
    if args.rate > 0 {
        println!("## Latency at {} requests/s over 64 connections", args.rate);
        let headers =
            ["gateway", "requests/s", "p50 ms", "p90 ms", "p99 ms", "p99.9 ms", "max ms", "failed", "proxy cores"];
        let rows: Vec<Vec<String>> = runs
            .iter()
            .filter(|run| run.rate > 0)
            .map(|run| {
                vec![
                    run.gateway.clone(),
                    format!("{:.0}", run.requests_per_second),
                    format!("{:.2}", run.p50_ms),
                    format!("{:.2}", run.p90_ms),
                    format!("{:.2}", run.p99_ms),
                    format!("{:.2}", run.p999_ms),
                    format!("{:.1}", run.max_ms),
                    run.failed.to_string(),
                    report::or_dash(run.proxy_cores, 2),
                ]
            })
            .collect();
        report::table(&headers, &rows);
    }
    // Upload runs keep a result of their own, next to the one without a payload.
    let test =
        if args.payload > 0 { format!("traffic-upload-{}k", args.payload / 1024) } else { "traffic".to_string() };
    let settings = json!({"seconds": args.seconds, "rate": args.rate, "payload": args.payload});
    report::result(&test, settings, json!(runs));
    Ok(())
}

fn rows<'a>(runs: impl Iterator<Item = &'a Run>) -> Vec<Vec<String>> {
    runs.map(|run| {
        let per_core = run.proxy_cores.filter(|cores| *cores > 0.05).map(|cores| run.requests_per_second / cores);
        vec![
            run.gateway.clone(),
            run.connections.to_string(),
            format!("{:.0}", run.requests_per_second),
            format!("{:.0}", run.upload_mib_per_second),
            format!("{:.2}", run.p50_ms),
            format!("{:.2}", run.p99_ms),
            run.failed.to_string(),
            report::or_dash(run.proxy_cores, 2),
            report::or_dash(per_core, 0),
            report::or_dash(run.proxy_memory_mib, 0),
        ]
    })
    .collect()
}

/// One fortio run against an address.
pub async fn fortio(
    gateway: &str,
    address: &str,
    asked: &Asked<'_>,
    connections: u32,
    rate: u32,
    seconds: u64,
    payload: u64,
) -> Result<Run> {
    let mut command = tokio::process::Command::new("fortio");
    command.args([
        "load",
        "-quiet",
        "-json",
        "-",
        "-p",
        "50,90,99,99.9",
        "-r",
        "0.00001",
        "-timeout",
        "10s",
        "-allow-initial-errors",
    ]);
    command.args(["-qps", &rate.to_string(), "-c", &connections.to_string(), "-t", &format!("{seconds}s")]);
    if rate > 0 {
        // Requests go out on the clock, also when answers are late.
        command.args(["-uniform", "-nocatchup"]);
    }
    if payload > 0 {
        // With a payload fortio sends POST requests. It takes 256 KiB unless told more.
        command.args(["-payload-size", &payload.to_string(), "-maxpayloadsizekb", &(payload / 1024 + 1).to_string()]);
    }
    for header in asked.headers {
        command.args(["-H", header]);
    }
    command.args(["-H", &format!("Host: {}", asked.host), &format!("http://{address}{}", asked.path)]);
    let output = command.output().await.context("running fortio")?;
    let text = String::from_utf8_lossy(&output.stdout);
    let Some(start) = text.find('{') else {
        bail!("fortio gave no result: {}", String::from_utf8_lossy(&output.stderr));
    };
    let result: Value = serde_json::from_str(&text[start..]).context("reading fortio's result")?;
    parse(gateway, connections, rate, payload, &result)
}

pub fn parse(gateway: &str, connections: u32, rate: u32, payload: u64, result: &Value) -> Result<Run> {
    let histogram = &result["DurationHistogram"];
    let millis = |value: &Value| value.as_f64().unwrap_or(0.0) * 1000.0;
    let percentile = |wanted: f64| {
        let found = histogram["Percentiles"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["Percentile"].as_f64() == Some(wanted));
        found.map_or(0.0, |entry| millis(&entry["Value"]))
    };
    let requests = histogram["Count"].as_u64().context("fortio's result has no request count")?;
    let ok = result["RetCodes"]["200"].as_u64().unwrap_or(0);
    let requests_per_second = result["ActualQPS"].as_f64().unwrap_or(0.0);
    Ok(Run {
        gateway: gateway.to_string(),
        connections,
        rate,
        requests_per_second,
        upload_mib_per_second: requests_per_second * payload as f64 / (1024.0 * 1024.0),
        p50_ms: percentile(50.0),
        p90_ms: percentile(90.0),
        p99_ms: percentile(99.0),
        p999_ms: percentile(99.9),
        max_ms: millis(&histogram["Max"]),
        requests,
        warmup: result["WarmupCalls"].as_u64().unwrap_or(0),
        failed: requests.saturating_sub(ok),
        proxy_cores: None,
        proxy_memory_mib: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fortio_result_becomes_a_run() {
        let result = json!({
            "ActualQPS": 1234.5,
            "DurationHistogram": {
                "Count": 1000,
                "Max": 0.25,
                "Percentiles": [{"Percentile": 50, "Value": 0.001}, {"Percentile": 99, "Value": 0.0125}],
            },
            "RetCodes": {"200": 990, "503": 10},
            "WarmupCalls": 16,
        });
        let run = parse("windgap", 16, 0, 0, &result).unwrap();
        assert_eq!((run.requests, run.failed, run.requests_per_second), (1000, 10, 1234.5));
        assert_eq!(run.warmup, 16);
        assert_eq!(run.upload_mib_per_second, 0.0);
        let upload = parse("windgap", 16, 0, 2 * 1024 * 1024, &result).unwrap();
        assert_eq!(upload.upload_mib_per_second, 2469.0);
        assert_eq!((run.p50_ms, run.p99_ms, run.max_ms), (1.0, 12.5, 250.0));
    }
}
