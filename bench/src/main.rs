//! Benchmarks Gateway API implementations side by side. It runs as a pod of
//! the benchmark cluster, so every gateway is reached the way workloads in
//! the cluster reach it.

mod attached;
mod badconfig;
mod change;
mod cluster;
mod features;
mod http;
mod listenerset;
mod load;
mod probe;
mod report;
mod rollout;
mod scale;
mod serve;
mod traffic;
mod usage;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "windgap-bench", about = "Benchmarks Gateway API implementations side by side.")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The backend that the routes of every test point at.
    Serve(serve::Args),
    /// Requests per second and latency through each gateway.
    Traffic(traffic::Args),
    /// Requests per second through a route that uses one feature of HTTPRoute.
    Features(features::Args),
    /// CPU, memory and network of each gateway under many routes that change.
    Scale(scale::Args),
    /// The same under many ListenerSets, each with a certificate and routes of its own.
    #[command(name = "listenerset")]
    ListenerSet(listenerset::Args),
    /// Time from creating a route to the gateway serving it.
    Probe(probe::Args),
    /// Requests that fail while a route that serves traffic is changed.
    Change(change::Args),
    /// Requests that fail while the backend or the gateway is restarted.
    Rollout(rollout::Args),
    /// Whether a route that a gateway cannot serve blocks the routes after it.
    BadConfig(badconfig::Args),
    /// How each gateway keeps the count of routes in its status.
    Attached(attached::Args),
}

/// Arguments of every test.
#[derive(clap::Args, Clone)]
pub struct Common {
    /// Gateways to test, by name. Default: all that are installed.
    #[arg(long, env = "GATEWAYS", value_delimiter = ',')]
    pub gateways: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Serve(args) => serve::run(args).await,
        Command::Traffic(args) => traffic::run(args).await,
        Command::Features(args) => features::run(args).await,
        Command::Scale(args) => scale::run(args).await,
        Command::ListenerSet(args) => listenerset::run(args).await,
        Command::Probe(args) => probe::run(args).await,
        Command::Change(args) => change::run(args).await,
        Command::Rollout(args) => rollout::run(args).await,
        Command::BadConfig(args) => badconfig::run(args).await,
        Command::Attached(args) => attached::run(args).await,
    }
}
