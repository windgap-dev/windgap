//! Requests per second and latency through a route that uses one feature of
//! HTTPRoute, for each gateway that serves the feature: a query parameter
//! match, a URL rewrite, a header filter of a backendRef, CORS, a request
//! mirror and a backend that speaks HTTP/2 without TLS. A plain route runs
//! first, so each feature has a number to compare with.

use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use serde::Serialize;
use serde_json::{Value, json};

use crate::Common;
use crate::cluster::{Cluster, NAMESPACE, route, to};
use crate::http::Prober;
use crate::report::{self, note};
use crate::serve::{COUNT_HEADER, DESCRIBE_HEADER, ECHO_HEADER, HOST_HEADER, PATH_HEADER, VERSION_HEADER};
use crate::traffic::{Asked, Run, fortio};
use crate::usage::Usage;

const TEST: &str = "features";
const BACKEND: &str = "backend";
/// The backend that mirrors go to.
const MIRROR: &str = "mirror";
/// Port of the backend's Service that speaks HTTP/2 without TLS.
const H2C_PORT: u16 = 8082;
const ORIGIN: &str = "https://app.bench.test";
const REWRITTEN_HOST: &str = "rewritten.bench.test";
/// Requests that show a mirror works before the load starts.
const MIRROR_CHECK: u64 = 20;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Feature {
    Plain,
    Query,
    Rewrite,
    BackendHeaders,
    Cors,
    Mirror,
    H2c,
}

const ALL: [Feature; 7] = [
    Feature::Plain,
    Feature::Query,
    Feature::Rewrite,
    Feature::BackendHeaders,
    Feature::Cors,
    Feature::Mirror,
    Feature::H2c,
];

impl Feature {
    fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Query => "query",
            Self::Rewrite => "rewrite",
            Self::BackendHeaders => "backend-headers",
            Self::Cors => "cors",
            Self::Mirror => "mirror",
            Self::H2c => "h2c",
        }
    }

    fn host(self) -> String {
        format!("{}.features.bench.test", self.name())
    }

    /// The rules of the feature's route.
    fn rules(self) -> Value {
        let backend = json!({"name": BACKEND, "port": 80});
        match self {
            Self::Plain => to(BACKEND, 80),
            Self::Query => json!([{
                "matches": [{"queryParams": [{"name": "version", "value": "two"}]}],
                "backendRefs": [backend],
            }]),
            Self::Rewrite => json!([{
                "matches": [{"path": {"type": "PathPrefix", "value": "/old"}}],
                "filters": [{"type": "URLRewrite", "urlRewrite": {
                    "hostname": REWRITTEN_HOST,
                    "path": {"type": "ReplacePrefixMatch", "replacePrefixMatch": "/new"},
                }}],
                "backendRefs": [backend],
            }]),
            Self::BackendHeaders => json!([{"backendRefs": [{
                "name": BACKEND,
                "port": 80,
                "filters": [{"type": "RequestHeaderModifier", "requestHeaderModifier": {
                    "set": [{"name": "x-bench", "value": "backend-ref"}],
                }}],
            }]}]),
            Self::Cors => json!([{
                "filters": [{"type": "CORS", "cors": {"allowOrigins": [ORIGIN], "allowMethods": ["GET"]}}],
                "backendRefs": [backend],
            }]),
            Self::Mirror => json!([{
                "filters": [{"type": "RequestMirror", "requestMirror": {"backendRef": {"name": MIRROR, "port": 80}}}],
                "backendRefs": [backend],
            }]),
            Self::H2c => to(BACKEND, H2C_PORT),
        }
    }

    /// Path and query of the requests under load.
    fn path(self) -> &'static str {
        match self {
            Self::Query => "/?version=two",
            Self::Rewrite => "/old/item",
            _ => "/",
        }
    }

    /// Headers of the requests under load.
    fn headers(self) -> &'static [&'static str] {
        match self {
            Self::Cors => &["Origin: https://app.bench.test"],
            _ => &[],
        }
    }
}

#[derive(clap::Args)]
pub struct Args {
    #[command(flatten)]
    common: Common,
    /// Features to test. Default: all.
    #[arg(long, value_enum, value_delimiter = ',')]
    features: Vec<Feature>,
    /// Connections of each run, at full speed.
    #[arg(long, default_value_t = 64)]
    connections: u32,
    /// Seconds of each run. The kubelet needs about 40 to show a proxy's CPU.
    #[arg(long, default_value_t = 40)]
    seconds: u64,
}

#[derive(Serialize)]
struct FeatureRun {
    feature: &'static str,
    #[serde(flatten)]
    run: Run,
    /// Requests per second as a share of the gateway's plain route.
    of_plain_percent: Option<f64>,
    /// Share of the requests that reached the mirror. None for other features.
    mirrored_percent: Option<f64>,
}

/// What a test needs to ask a gateway and the mirror's pods.
struct Probe<'a> {
    prober: &'a Prober,
    /// Addresses of the mirror's pods.
    mirrors: &'a [String],
}

impl Probe<'_> {
    /// Requests the mirror's pods have answered. None when one gives no count.
    async fn mirrored(&self) -> Option<u64> {
        let mut sum = 0;
        for pod in self.mirrors {
            let address = format!("{pod}:8080");
            let reply = self.prober.ask(&address, MIRROR, "/", &[(DESCRIBE_HEADER, "1")], Duration::from_secs(2));
            sum += reply.await.ok()?.header(COUNT_HEADER)?.parse::<u64>().ok()?;
        }
        Some(sum)
    }

    /// Whether the gateway at the address does what the feature's route asks.
    async fn works(&self, feature: Feature, address: &str) -> bool {
        let host = feature.host();
        let limit = Duration::from_secs(2);
        let describe = [(DESCRIBE_HEADER, "1")];
        let ask = async |path: &str, headers: &[(&str, &str)]| {
            self.prober.ask(address, &host, path, headers, limit).await.ok().filter(|reply| reply.status == 200)
        };
        match feature {
            Feature::Plain => ask("/", &[]).await.is_some(),
            // Without the parameter no rule matches.
            Feature::Query => ask(feature.path(), &[]).await.is_some() && ask("/", &[]).await.is_none(),
            Feature::Rewrite => ask(feature.path(), &describe).await.is_some_and(|reply| {
                let host = reply.header(HOST_HEADER).map(|host| host.split(':').next().unwrap_or(host));
                reply.header(PATH_HEADER) == Some("/new/item") && host == Some(REWRITTEN_HOST)
            }),
            Feature::BackendHeaders => {
                ask("/", &[]).await.is_some_and(|reply| reply.header(ECHO_HEADER) == Some("backend-ref"))
            }
            Feature::Cors => ask("/", &[("origin", ORIGIN)]).await.is_some_and(|reply| {
                matches!(reply.header("access-control-allow-origin"), Some(allowed) if allowed == ORIGIN || allowed == "*")
            }),
            Feature::Mirror => {
                let Some(before) = self.mirrored().await else { return false };
                for _ in 0..MIRROR_CHECK {
                    if ask("/", &[]).await.is_none() {
                        return false;
                    }
                }
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(3) {
                    if self.mirrored().await.is_some_and(|now| now >= before + MIRROR_CHECK) {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                false
            }
            Feature::H2c => {
                ask("/", &describe).await.is_some_and(|reply| reply.header(VERSION_HEADER) == Some("HTTP/2.0"))
            }
        }
    }

    /// Asks until the feature works, up to the limit.
    async fn until_works(&self, feature: Feature, address: &str, limit: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < limit {
            if self.works(feature, address).await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        false
    }
}

pub async fn run(args: Args) -> Result<()> {
    let cluster = Cluster::connect().await?;
    let gateways = cluster.gateways(&args.common).await?;
    cluster.backend(BACKEND, 2, 0).await?;
    cluster.backend(MIRROR, 2, 0).await?;
    let features = if args.features.is_empty() { ALL.to_vec() } else { args.features.clone() };
    for feature in &features {
        let name = format!("feature-{}", feature.name());
        cluster.apply(&route(NAMESPACE, &name, TEST, &[feature.host()], &gateways, feature.rules())).await?;
    }
    let usage = Usage::start(&cluster).await?;
    let prober = Prober::new();
    let mirrors = cluster.backend_addresses(MIRROR).await?;
    let probe = Probe { prober: &prober, mirrors: &mirrors };

    let mut runs: Vec<FeatureRun> = Vec::new();
    let mut left_out: Vec<(&str, &str)> = Vec::new();
    for gateway in &gateways {
        let mut plain = None;
        for feature in &features {
            if !probe.until_works(*feature, &gateway.address, Duration::from_secs(30)).await {
                note!("{} does not serve {}, left out", gateway.name(), feature.name());
                left_out.push((gateway.name(), feature.name()));
                continue;
            }
            // Lets the connections of the run before close.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let before = if *feature == Feature::Mirror { probe.mirrored().await } else { None };
            let host = feature.host();
            let asked = Asked { host: &host, path: feature.path(), headers: feature.headers() };
            let started = SystemTime::now();
            let mut run =
                fortio(gateway.name(), &gateway.address, &asked, args.connections, 0, args.seconds, 0).await?;
            let used = usage.used(gateway.target.data, started, SystemTime::now());
            run.proxy_cores = Some(used.cores);
            run.proxy_memory_mib = Some(used.memory_mib);
            let mut mirrored_percent = None;
            if let Some(before) = before {
                // Mirrors still on their way arrive.
                tokio::time::sleep(Duration::from_secs(3)).await;
                let reached = probe.mirrored().await.map(|now| now.saturating_sub(before));
                mirrored_percent = reached.and_then(|copies| share(copies, &run));
            }
            if *feature == Feature::Plain {
                plain = Some(run.requests_per_second);
            }
            let of_plain_percent =
                plain.filter(|plain| *plain > 0.0).map(|plain| run.requests_per_second * 100.0 / plain);
            note!(
                "{}: {} -> {:.0} requests/s, p99 {:.2} ms, {} failed",
                gateway.name(),
                feature.name(),
                run.requests_per_second,
                run.p99_ms,
                run.failed
            );
            runs.push(FeatureRun { feature: feature.name(), run, of_plain_percent, mirrored_percent });
        }
    }
    cluster.delete_routes(TEST).await?;

    println!("\n## Features served");
    let mut headers = vec!["gateway"];
    headers.extend(features.iter().map(|feature| feature.name()));
    let served: Vec<Vec<String>> = gateways
        .iter()
        .map(|gateway| {
            let mut row = vec![gateway.name().to_string()];
            row.extend(features.iter().map(|feature| {
                let out = left_out.contains(&(gateway.name(), feature.name()));
                if out { "no" } else { "yes" }.to_string()
            }));
            row
        })
        .collect();
    report::table(&headers, &served);

    println!("## Throughput by feature, {} connections at full speed, {} s a run", args.connections, args.seconds);
    let headers = [
        "feature",
        "gateway",
        "requests/s",
        "of plain %",
        "p50 ms",
        "p99 ms",
        "failed",
        "proxy cores",
        "requests/s per core",
        "proxy MiB",
        "mirrored %",
    ];
    let mut rows = Vec::new();
    for feature in &features {
        for FeatureRun { run, of_plain_percent, mirrored_percent, .. } in
            runs.iter().filter(|run| run.feature == feature.name())
        {
            let per_core = run.proxy_cores.filter(|cores| *cores > 0.05).map(|cores| run.requests_per_second / cores);
            rows.push(vec![
                feature.name().to_string(),
                run.gateway.clone(),
                format!("{:.0}", run.requests_per_second),
                report::or_dash(*of_plain_percent, 0),
                format!("{:.2}", run.p50_ms),
                format!("{:.2}", run.p99_ms),
                run.failed.to_string(),
                report::or_dash(run.proxy_cores, 2),
                report::or_dash(per_core, 0),
                report::or_dash(run.proxy_memory_mib, 0),
                report::or_dash(*mirrored_percent, 1),
            ]);
        }
    }
    report::table(&headers, &rows);

    let settings = json!({"connections": args.connections, "seconds": args.seconds, "left_out": left_out});
    report::result(TEST, settings, json!(runs));
    Ok(())
}

/// The share of a run's requests that `copies` are, in percent. The
/// requests fortio sends before it counts are copied as well.
fn share(copies: u64, run: &Run) -> Option<f64> {
    let sent = run.requests + run.warmup;
    (sent > 0).then_some(copies as f64 * 100.0 / sent as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mirrored_share_counts_the_requests_before_the_run() {
        let result = json!({"DurationHistogram": {"Count": 936}, "WarmupCalls": 64});
        let run = crate::traffic::parse("windgap", 64, 0, 0, &result).unwrap();
        assert_eq!(share(1000, &run), Some(100.0));
        assert_eq!(share(250, &run), Some(25.0));
        let none = json!({"DurationHistogram": {"Count": 0}});
        assert_eq!(share(0, &crate::traffic::parse("windgap", 64, 0, 0, &none).unwrap()), None);
    }

    #[test]
    fn every_feature_has_a_route_and_a_host_of_its_own() {
        let hosts: std::collections::HashSet<String> = ALL.iter().map(|feature| feature.host()).collect();
        assert_eq!(hosts.len(), ALL.len());
        for feature in ALL {
            let rules = feature.rules();
            assert!(rules[0]["backendRefs"][0]["name"] == BACKEND, "{}", feature.name());
            assert!(feature.path().starts_with('/'));
        }
        assert_eq!(Feature::Mirror.rules()[0]["filters"][0]["requestMirror"]["backendRef"]["name"], MIRROR);
        assert_eq!(Feature::H2c.rules()[0]["backendRefs"][0]["port"], H2C_PORT);
    }
}
