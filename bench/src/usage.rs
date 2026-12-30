//! CPU, memory and network of the pods of a namespace, read from the
//! kubelet's stats for as long as a test runs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use k8s_openapi::api::core::v1::Node;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams};
use serde::Serialize;
use serde_json::Value;

use crate::cluster::{Cluster, Gateway};

/// What a pod had used by a moment in time.
#[derive(Clone, Copy)]
struct Point {
    /// Milliseconds since the Unix epoch, by the kubelet's clock.
    at: i64,
    cpu_nanos: u64,
    working_set: u64,
    resident: u64,
    network: u64,
}

type Series = HashMap<(String, String), Vec<Point>>;

/// Use by the pods of one namespace between two moments.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Used {
    /// CPU cores in use, on average.
    pub cores: f64,
    /// Most memory in use, as the kubelet counts it for limits and eviction.
    pub memory_mib: f64,
    /// Most resident memory.
    pub resident_mib: f64,
    /// Bytes received and sent each second, on average.
    pub network_kbps: f64,
}

/// Use by the two halves of a gateway.
#[derive(Clone, Copy, Default, Serialize)]
pub struct GatewayUse {
    /// None for a gateway whose controller and proxy are one.
    pub control: Option<Used>,
    pub data: Used,
}

/// Memory of the two halves of a gateway at one moment, in MiB.
#[derive(Clone, Copy, Default, Serialize)]
pub struct GatewayMemory {
    /// None for a gateway whose controller and proxy are one.
    pub control: Option<f64>,
    pub data: f64,
}

pub struct Usage {
    series: Arc<Mutex<Series>>,
    sampler: tokio::task::JoinHandle<()>,
}

impl Usage {
    pub async fn start(cluster: &Cluster) -> Result<Self> {
        let nodes =
            Api::<Node>::all(cluster.client.clone()).list(&ListParams::default()).await.context("listing nodes")?;
        let nodes: Vec<String> = nodes.items.into_iter().filter_map(|node| node.metadata.name).collect();
        let series = Arc::new(Mutex::new(Series::new()));
        let (client, shared) = (cluster.client.clone(), series.clone());
        let sampler = tokio::spawn(async move {
            loop {
                for node in &nodes {
                    let path = format!("/api/v1/nodes/{node}/proxy/stats/summary");
                    let request = http::Request::get(path).body(Vec::new()).expect("a request");
                    if let Ok(summary) = client.request::<Value>(request).await {
                        record(&mut shared.lock().expect("series"), &summary);
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        });
        Ok(Self { series, sampler })
    }

    /// Use by the pods of a namespace from `from` to `to`.
    pub fn used(&self, namespace: &str, from: SystemTime, to: SystemTime) -> Used {
        let millis = |time: SystemTime| time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64);
        let series = self.series.lock().expect("series");
        let pods = series
            .iter()
            .filter(|((pod_namespace, _), _)| pod_namespace == namespace)
            .map(|(_, points)| points.as_slice());
        used(pods, millis(from), millis(to))
    }

    /// Memory the gateway's pods held at `at`.
    pub fn held(&self, gateway: &Gateway, at: SystemTime) -> GatewayMemory {
        let at = at.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64);
        let series = self.series.lock().expect("series");
        let of = |namespace: &str| {
            let pods = series.iter().filter(|((pod_namespace, _), _)| pod_namespace == namespace);
            held(pods.map(|(_, points)| points.as_slice()), at)
        };
        GatewayMemory { control: gateway.target.control.map(of), data: of(gateway.target.data) }
    }

    pub fn gateway(&self, gateway: &Gateway, from: SystemTime, to: SystemTime) -> GatewayUse {
        GatewayUse {
            control: gateway.target.control.map(|namespace| self.used(namespace, from, to)),
            data: self.used(gateway.target.data, from, to),
        }
    }
}

impl Drop for Usage {
    fn drop(&mut self) {
        self.sampler.abort();
    }
}

/// Adds the pods of one kubelet summary to the series.
fn record(series: &mut Series, summary: &Value) {
    let number = |value: &Value, pointer: &str| value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
    for pod in summary["pods"].as_array().into_iter().flatten() {
        let text = |pointer: &str| pod.pointer(pointer).and_then(Value::as_str).unwrap_or_default().to_string();
        let Ok(at) = text("/cpu/time").parse::<Timestamp>() else { continue };
        let point = Point {
            at: at.as_millisecond(),
            cpu_nanos: number(pod, "/cpu/usageCoreNanoSeconds"),
            working_set: number(pod, "/memory/workingSetBytes"),
            resident: number(pod, "/memory/rssBytes"),
            network: number(pod, "/network/rxBytes") + number(pod, "/network/txBytes"),
        };
        let points = series.entry((text("/podRef/namespace"), text("/podRef/uid"))).or_default();
        if points.last().is_none_or(|last| last.at < point.at) {
            points.push(point);
        }
    }
}

/// The kubelet takes a new sample of a pod every 12 to 20 seconds.
const SAMPLE_GAP_MILLIS: i64 = 25_000;

/// Totals over pods. CPU and network are rates between a pod's first and
/// last sample in the window, so a window needs two samples to have a rate.
/// Memory is the sum of what each pod used at its most, counting the sample
/// just before the window too.
fn used<'a>(pods: impl Iterator<Item = &'a [Point]>, from: i64, to: i64) -> Used {
    const MIB: f64 = 1024.0 * 1024.0;
    let (mut cpu_nanos, mut network, mut working_set, mut resident) = (0u64, 0u64, 0u64, 0u64);
    let (mut first_at, mut last_at) = (i64::MAX, i64::MIN);
    for points in pods {
        let near = points.iter().filter(|point| point.at >= from - SAMPLE_GAP_MILLIS && point.at <= to);
        working_set += near.clone().map(|point| point.working_set).max().unwrap_or(0);
        resident += near.map(|point| point.resident).max().unwrap_or(0);
        let inside: Vec<&Point> = points.iter().filter(|point| point.at >= from && point.at <= to).collect();
        let (Some(first), Some(last)) = (inside.first(), inside.last()) else { continue };
        cpu_nanos += last.cpu_nanos.saturating_sub(first.cpu_nanos);
        network += last.network.saturating_sub(first.network);
        first_at = first_at.min(first.at);
        last_at = last_at.max(last.at);
    }
    let seconds = (last_at.saturating_sub(first_at)).max(0) as f64 / 1000.0;
    let rate = |total: f64| if seconds > 0.0 { total / seconds } else { 0.0 };
    Used {
        cores: rate(cpu_nanos as f64 / 1e9),
        memory_mib: working_set as f64 / MIB,
        resident_mib: resident as f64 / MIB,
        network_kbps: rate(network as f64 / 1000.0),
    }
}

/// MiB of memory the pods held at `at`: the last sample of each pod that
/// still had one by then.
fn held<'a>(pods: impl Iterator<Item = &'a [Point]>, at: i64) -> f64 {
    let last = |points: &[Point]| {
        let point = points.iter().rev().find(|point| point.at <= at)?;
        (point.at >= at - SAMPLE_GAP_MILLIS).then_some(point.working_set)
    };
    pods.filter_map(last).sum::<u64>() as f64 / (1024.0 * 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(at: i64, cpu_seconds: f64, mib: u64) -> Point {
        Point {
            at,
            cpu_nanos: (cpu_seconds * 1e9) as u64,
            working_set: mib << 20,
            resident: mib << 20,
            network: at as u64,
        }
    }

    #[test]
    fn use_is_the_growth_between_the_first_and_last_point_in_the_window() {
        let one = [point(0, 0.0, 10), point(10_000, 5.0, 30), point(20_000, 10.0, 20), point(30_000, 40.0, 90)];
        let two = [point(10_000, 1.0, 5), point(20_000, 2.0, 5)];
        let found = used([one.as_slice(), two.as_slice()].into_iter(), 10_000, 20_000);
        assert!((found.cores - 0.6).abs() < 1e-9, "{}", found.cores);
        assert_eq!(found.memory_mib, 35.0);
        assert_eq!(found.network_kbps, 2.0);
    }

    #[test]
    fn memory_held_is_the_last_sample_of_each_pod_that_is_still_there() {
        let one = [point(0, 0.0, 90), point(10_000, 0.0, 80), point(20_000, 0.0, 30), point(30_000, 0.0, 70)];
        let two = [point(10_000, 0.0, 5), point(20_000, 0.0, 6)];
        // Its last sample is too old: this pod is gone.
        let gone = [point(-40_000, 0.0, 400)];
        let pods = || [one.as_slice(), two.as_slice(), gone.as_slice()].into_iter();
        assert_eq!(held(pods(), 25_000), 36.0);
        assert_eq!(held(pods(), 30_000), 76.0);
        assert_eq!(held(std::iter::empty(), 30_000), 0.0);
    }

    #[test]
    fn a_window_without_two_points_has_no_rate() {
        let one = [point(0, 0.0, 10), point(10_000, 5.0, 30)];
        let found = used([one.as_slice()].into_iter(), 9_000, 11_000);
        assert_eq!((found.cores, found.memory_mib), (0.0, 30.0));
        // No sample in the window: memory is the one from just before it.
        let found = used([one.as_slice()].into_iter(), 12_000, 14_000);
        assert_eq!((found.cores, found.memory_mib), (0.0, 30.0));
        let found = used([one.as_slice()].into_iter(), 60_000, 70_000);
        assert_eq!(found.memory_mib, 0.0);
    }
}
