//! The Windgap data plane: one process per Gateway replica.
//!
//! It subscribes to the controller for its Gateway's snapshot and routes
//! requests with Pingora. Listeners are fixed at startup; routes and
//! certificates change live.

mod access;
mod admin;
mod config;
mod connections;
mod drain;
#[cfg(test)]
mod e2e;
mod gateway;
mod mirror;
mod preface;
mod runtimes;
mod tls;

use std::collections::HashMap;
use std::io::IsTerminal;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use arc_swap::ArcSwap;
use clap::Parser;
use pingora::apps::HttpServerOptions;
use pingora::apps::http_app::HttpServer;
use pingora::listeners::tls::TlsSettings;
use pingora::listeners::{L4BufferSettings, ListenerConfig, TcpSocketOptions};
use pingora::protocols::http::v2::server::default_h2_options;
use pingora::proxy::HttpProxy;
use pingora::server::configuration::ServerConf;
use pingora::server::{RunArgs, Server};
use pingora::services::background::background_service;
use pingora::services::listening::Service;
use windgap_core::RoutingTable;
use windgap_proto::v1alpha1::SubscribeRequest;

#[derive(Parser, Debug)]
#[command(version, about = "Windgap data plane")]
struct Args {
    /// Controller config endpoint, for example https://windgap.windgap-system.svc:18000
    #[arg(long, env = "WINDGAP_CONTROLLER")]
    controller: String,

    /// PEM of the CA behind the controller's certificate. Needed for an
    /// https endpoint.
    #[arg(long, env = "WINDGAP_CONTROLLER_CA")]
    controller_ca: Option<String>,

    /// File with the service account token to show the controller.
    #[arg(long, env = "WINDGAP_TOKEN_FILE")]
    token_file: Option<PathBuf>,

    #[arg(long, env = "WINDGAP_GATEWAY_NAMESPACE")]
    gateway_namespace: String,

    #[arg(long, env = "WINDGAP_GATEWAY_NAME")]
    gateway_name: String,

    /// Name of this proxy in the controller's logs.
    #[arg(long, env = "WINDGAP_NODE", default_value = "")]
    node: String,

    /// GATEWAY_PORT=BIND_PORT. Repeat for every plain HTTP port of the Gateway.
    #[arg(long = "listener", value_parser = parse_listener)]
    listeners: Vec<(u16, u16)>,

    /// GATEWAY_PORT=BIND_PORT. Repeat for every HTTPS port of the Gateway.
    /// Certificates come from the controller.
    #[arg(long = "tls-listener", value_parser = parse_listener)]
    tls_listeners: Vec<(u16, u16)>,

    /// Address the Gateway's ports are bound on.
    #[arg(long, env = "WINDGAP_BIND", default_value = "0.0.0.0")]
    bind: IpAddr,

    /// Address for /healthz and /readyz.
    #[arg(long, default_value = "0.0.0.0:9901")]
    admin: String,

    /// Worker threads. Defaults to the number of CPUs.
    #[arg(long, env = "WINDGAP_THREADS")]
    threads: Option<usize>,

    /// Runtimes the worker threads are split over. Each has its own event
    /// loop, listening sockets and backend connections, and a client
    /// connection stays in the runtime that took it. Defaults to one for
    /// each thread. With 1, all threads share the work of every connection.
    #[arg(long, env = "WINDGAP_RUNTIMES")]
    runtimes: Option<usize>,

    /// Seconds the proxy keeps serving after SIGTERM while it reports not
    /// ready, so load balancers stop sending it connections.
    #[arg(long, env = "WINDGAP_SHUTDOWN_DELAY_SECONDS", default_value_t = 5)]
    shutdown_delay_seconds: u64,

    /// Longest wait for requests in flight after the listeners close. The
    /// proxy exits as soon as there are none. Keep the sum of both below the
    /// pod's termination grace period.
    #[arg(long, env = "WINDGAP_DRAIN_TIMEOUT_SECONDS", default_value_t = 60)]
    drain_timeout_seconds: u64,

    /// Seconds a client connection may stay open with no request on it.
    /// 0 for no limit, here and in the three below.
    #[arg(long, env = "WINDGAP_IDLE_TIMEOUT_SECONDS", default_value_t = 90)]
    idle_timeout_seconds: u64,

    /// Longest wait for a client to send more of a request or take more of
    /// a response.
    #[arg(long, env = "WINDGAP_CLIENT_TIMEOUT_SECONDS", default_value_t = 60)]
    client_timeout_seconds: u64,

    /// Longest wait for a connection to a backend.
    #[arg(long, env = "WINDGAP_BACKEND_CONNECT_TIMEOUT_SECONDS", default_value_t = 5)]
    backend_connect_timeout_seconds: u64,

    /// Longest wait for a backend to send more of a response or take more of
    /// a request.
    #[arg(long, env = "WINDGAP_BACKEND_TIMEOUT_SECONDS", default_value_t = 60)]
    backend_timeout_seconds: u64,

    /// Writes a line for every request to standard output. The lines are
    /// written off the request path; when the output cannot keep up, lines
    /// are dropped and counted.
    #[arg(long, env = "WINDGAP_ACCESS_LOG", default_value_t = true, action = clap::ArgAction::Set)]
    access_log: bool,

    /// Bytes read from a client connection in one go, from 4096 to 1048576.
    /// Each client connection holds a buffer of this size.
    #[arg(long, env = "WINDGAP_READ_BUFFER_BYTES", default_value_t = READ_BUFFER, value_parser = parse_read_buffer)]
    read_buffer_bytes: usize,

    /// Largest body of a request, in bytes. A larger one gets 413. 0 for no
    /// limit, here and in the two below.
    #[arg(long, env = "WINDGAP_MAX_REQUEST_BODY_BYTES", default_value_t = 0)]
    max_request_body_bytes: u64,

    /// Largest head of a request, in bytes: the request line and the
    /// headers. A larger one gets 431. With 0, and for HTTP/1 with any
    /// value, Pingora's own limits hold.
    #[arg(long, env = "WINDGAP_MAX_REQUEST_HEADER_BYTES", default_value_t = 0)]
    max_request_header_bytes: u32,

    /// Most client connections the proxy holds at a time. Another one is
    /// closed at once.
    #[arg(long, env = "WINDGAP_MAX_CONNECTIONS", default_value_t = 0)]
    max_connections: usize,
}

fn parse_listener(s: &str) -> anyhow::Result<(u16, u16)> {
    let Some((gateway, bind)) = s.split_once('=') else {
        bail!("expected GATEWAY_PORT=BIND_PORT");
    };
    Ok((gateway.parse().context("gateway port")?, bind.parse().context("bind port")?))
}

fn parse_read_buffer(s: &str) -> anyhow::Result<usize> {
    let bytes = s.parse().context("a number of bytes")?;
    if !READ_BUFFERS.contains(&bytes) {
        bail!("expected {} to {} bytes", READ_BUFFERS.start(), READ_BUFFERS.end());
    }
    Ok(bytes)
}

/// The proxy does more requests a second with this allocator than with the
/// C library's. It is built to turn transparent huge pages off for the
/// process: with them a touched byte takes 2 MiB of memory.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt().with_env_filter(log_filter()).with_ansi(std::io::stdout().is_terminal()).init();
    if args.controller.starts_with("https://") && args.controller_ca.is_none() {
        bail!("an https controller endpoint needs --controller-ca");
    }
    if args.controller.starts_with("http://") {
        tracing::warn!("the config stream is plain text: for local runs only");
    }

    let threads = args.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from));
    let shares = runtimes::split(threads, args.runtimes.unwrap_or(threads));
    let mut server = Server::new_with_opt_and_conf(None, server_conf(threads, args.drain_timeout_seconds));
    server.bootstrap();
    // Certificates are loaded with this provider before the first listener
    // installs it.
    pingora::tls::install_default_crypto_provider();

    let table = Arc::new(ArcSwap::from_pointee(RoutingTable::default()));
    let certs = Arc::new(ArcSwap::from_pointee(tls::CertStore::default()));
    let lifecycle = Arc::new(drain::Lifecycle::default());

    let subscriber = config::Subscriber::new(
        config::Controller { endpoint: args.controller, ca: args.controller_ca, token_file: args.token_file },
        SubscribeRequest {
            gateway_namespace: args.gateway_namespace,
            gateway_name: args.gateway_name,
            node: args.node,
            patches: true,
        },
        table.clone(),
        certs.clone(),
        lifecycle.clone(),
    );
    server.add_service(background_service("config subscriber", subscriber));

    let plain = args.listeners.iter().map(|l| (l, false));
    let secure = args.tls_listeners.iter().map(|l| (l, true));
    let mut listeners = HashMap::new();
    for (&(gateway_port, bind_port), tls) in plain.chain(secure) {
        if listeners.insert(bind_port, gateway::Listener { gateway_port, tls }).is_some() {
            bail!("bind port {bind_port} is used by more than one listener");
        }
    }
    if listeners.is_empty() {
        bail!("at least one --listener or --tls-listener is required");
    }

    let limit = |seconds: u64| (seconds > 0).then(|| Duration::from_secs(seconds));
    let timeouts = gateway::Timeouts {
        idle_seconds: args.idle_timeout_seconds,
        client: limit(args.client_timeout_seconds),
        backend_connect: limit(args.backend_connect_timeout_seconds),
        backend: limit(args.backend_timeout_seconds),
    };
    let limits = gateway::Limits {
        request_body: Some(args.max_request_body_bytes).filter(|&bytes| bytes > 0),
        request_header: Some(args.max_request_header_bytes).filter(|&bytes| bytes > 0),
        connections: Some(args.max_connections).filter(|&connections| connections > 0),
    };
    let access = Arc::new(access::AccessLog::stdout(args.access_log));
    let app = gateway::Gateway::new(table, listeners.clone(), lifecycle.clone(), timeouts, limits, access.clone());
    let services =
        proxy_services(&server.configuration, &app, args.bind, &listeners, &certs, &shares, args.read_buffer_bytes)?;
    for service in services {
        server.add_service(service);
    }

    let mut admin = Service::new("admin".to_string(), HttpServer::new_app(admin::Admin::new(lifecycle.clone())));
    admin.add_tcp(&args.admin);
    server.add_service(admin);

    server.run(RunArgs {
        shutdown_signal: Box::new(drain::Shutdown {
            lifecycle: lifecycle.clone(),
            delay: Duration::from_secs(args.shutdown_delay_seconds),
            drain_timeout: Duration::from_secs(args.drain_timeout_seconds),
            access: access.clone(),
        }),
    });
    access.flush(drain::LOG_FLUSH);
    std::process::exit(0)
}

/// Pingora's settings for a proxy.
fn server_conf(threads: usize, drain_timeout_seconds: u64) -> ServerConf {
    ServerConf {
        threads,
        // The upper limit of the drain. `drain::Shutdown` ends it early.
        grace_period_seconds: Some(drain_timeout_seconds),
        graceful_shutdown_timeout_seconds: Some(1),
        // Tries per request: the first and what a route's retry asks for.
        max_retries: windgap_core::Retry::MAX_ATTEMPTS as usize + 1,
        ..ServerConf::default()
    }
}

type App = connections::Capped<preface::ByPreface<HttpProxy<gateway::Gateway>>>;
type Proxy = runtimes::OwnSockets<Service<App>>;

/// How a service binds the Gateway's ports.
struct Binding {
    host: IpAddr,
    socket: TcpSocketOptions,
    read_buffer: usize,
}

impl Binding {
    fn listener(&self, port: u16) -> ListenerConfig {
        let addr = SocketAddr::new(self.host, port).to_string();
        let buffer = L4BufferSettings::default().read(self.read_buffer);
        ListenerConfig::tcp(&addr).tcp_socket_options(self.socket.clone()).l4_buffer(buffer)
    }
}

/// The services that answer on the Gateway's ports, bound on `host`: one
/// for each runtime, with the threads that `shares` gives it.
fn proxy_services(
    conf: &Arc<ServerConf>,
    app: &gateway::Gateway,
    host: IpAddr,
    listeners: &HashMap<u16, gateway::Listener>,
    certs: &Arc<ArcSwap<tls::CertStore>>,
    shares: &[usize],
    read_buffer: usize,
) -> anyhow::Result<Vec<Proxy>> {
    // Several sockets on a port: the kernel spreads new connections over them.
    let mut socket = TcpSocketOptions::default();
    socket.so_reuseport = (shares.len() > 1).then_some(true);
    let binding = Binding { host, socket, read_buffer };
    // One count for all the runtimes.
    let connections = connections::Connections::new(app.limits().connections);
    let service = |&threads: &usize| {
        let mut service = proxy_service(conf, app.for_runtime(), listeners, certs, &binding, &connections)?;
        service.threads = Some(threads);
        Ok(runtimes::OwnSockets(service))
    };
    shares.iter().map(service).collect()
}

/// The service of one runtime.
fn proxy_service(
    conf: &Arc<ServerConf>,
    app: gateway::Gateway,
    listeners: &HashMap<u16, gateway::Listener>,
    certs: &Arc<ArcSwap<tls::CertStore>>,
    binding: &Binding,
    connections: &Arc<connections::Connections>,
) -> anyhow::Result<Service<App>> {
    let idle_seconds = app.idle_seconds();
    let header_limit = app.limits().request_header;
    let proxy = |h2c: bool| {
        let mut proxy = HttpProxy::new(app.clone(), conf.clone());
        proxy.handle_init_modules();
        // HTTP/1 connections get the same limit per request, in the gateway.
        let mut options = HttpServerOptions::default();
        options.h2_idle_timeout = (idle_seconds > 0).then(|| Duration::from_secs(idle_seconds));
        options.h2c = h2c;
        proxy.server_options = Some(options);
        if let Some(bytes) = header_limit {
            // An HTTP/1 request is checked in the gateway.
            let mut http2 = default_h2_options();
            http2.max_header_list_size(bytes);
            proxy.h2_options = Some(http2);
        }
        proxy
    };
    // Pingora takes HTTP/2 without TLS for a whole application or not at all.
    let app = preface::ByPreface::new(proxy(false), proxy(true));
    let app = connections::Capped::new(app, connections.clone());
    let mut service = Service::new("Pingora HTTP Proxy Service".to_string(), app);
    service.set_connection_filter(connections.clone());
    for (bind_port, listener) in listeners {
        if listener.tls {
            // No certificate files: the resolver serves what the controller sent.
            let mut settings = TlsSettings::with_callbacks(Box::new(tls::KeepServerName))
                .map_err(|error| anyhow::anyhow!("TLS settings for port {bind_port}: {error}"))?;
            settings.set_cert_resolver(Arc::new(tls::Resolver::new(listener.gateway_port, certs.clone())));
            settings.enable_h2();
            service.add_listener(binding.listener(*bind_port).tls(settings));
        } else {
            service.add_listener(binding.listener(*bind_port));
        }
    }
    Ok(service)
}

/// Bytes read from a client connection in one go when no other number is
/// set: a TLS record. Each connection holds a buffer of this size, and
/// Pingora's default is 64 KiB.
const READ_BUFFER: usize = 16 * 1024;
/// The read buffers the proxy takes.
const READ_BUFFERS: std::ops::RangeInclusive<usize> = 4096..=1_048_576;

/// `WINDGAP_LOG` takes a tracing filter such as `debug` or `windgap_proxy=debug,info`.
fn log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("WINDGAP_LOG").unwrap_or_else(|_| "info".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_runtime_gets_a_service_with_its_threads() {
        let conf = Arc::new(server_conf(4, 1));
        let listeners = HashMap::from([(8080, gateway::Listener { gateway_port: 80, tls: false })]);
        let limit = Some(Duration::from_secs(1));
        let app = gateway::Gateway::new(
            Arc::default(),
            listeners.clone(),
            Arc::default(),
            gateway::Timeouts { idle_seconds: 90, client: limit, backend_connect: limit, backend: limit },
            gateway::Limits::default(),
            Arc::new(access::AccessLog::stdout(false)),
        );
        let host = IpAddr::from([127, 0, 0, 1]);
        let threads = |shares: &[usize]| -> Vec<Option<usize>> {
            let services = proxy_services(&conf, &app, host, &listeners, &Arc::default(), shares, READ_BUFFER).unwrap();
            services.iter().map(pingora::services::Service::threads).collect()
        };
        assert_eq!(threads(&[2, 1, 1]), [Some(2), Some(1), Some(1)]);
        assert_eq!(threads(&[4]), [Some(4)]);
    }

    #[test]
    fn a_read_buffer_is_a_number_of_bytes_in_range() {
        assert_eq!(parse_read_buffer("16384").unwrap(), 16384);
        assert_eq!(parse_read_buffer("4096").unwrap(), 4096);
        assert_eq!(parse_read_buffer("1048576").unwrap(), 1_048_576);
        for bad in ["0", "4095", "1048577", "64k", ""] {
            assert!(parse_read_buffer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_listener_is_a_gateway_port_and_a_bind_port() {
        assert_eq!(parse_listener("80=8080").unwrap(), (80, 8080));
        for bad in ["80", "80:8080", "http=8080", "80=", "80=70000"] {
            assert!(parse_listener(bad).is_err(), "{bad}");
        }
    }
}
