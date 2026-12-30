//! The real binary from its start to SIGTERM: it gets its config from a
//! controller, serves while it reports not ready, lets a request in flight
//! finish, and exits.

use std::net::SocketAddr;
use std::pin::Pin;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::wrappers::TcpListenerStream;
use tokio_stream::{Stream, StreamExt};
use tonic::{Request, Response, Status};
use windgap_core::{Backend, HeaderModifier, Listener, PathMatch, Route, RouteMatch, Snapshot, Timeouts};
use windgap_proto::v1alpha1 as pb;
use windgap_proto::v1alpha1::config_discovery_server::{ConfigDiscovery, ConfigDiscoveryServer};

/// Longest wait for anything in a test.
const PATIENCE: Duration = Duration::from_secs(30);
/// `--shutdown-delay-seconds` of the proxies here.
const DELAY: Duration = Duration::from_secs(1);

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// A controller that sends one snapshot and keeps the stream open.
struct Controller(pb::Snapshot);

#[tonic::async_trait]
impl ConfigDiscovery for Controller {
    type SubscribeStream = Pin<Box<dyn Stream<Item = Result<pb::Snapshot, Status>> + Send>>;

    async fn subscribe(&self, _: Request<pb::SubscribeRequest>) -> Result<Response<Self::SubscribeStream>, Status> {
        Ok(Response::new(Box::pin(tokio_stream::once(Ok(self.0.clone())).chain(tokio_stream::pending()))))
    }
}

/// Starts a controller whose snapshot routes everything to `backend`.
async fn controller(backend: SocketAddr) -> SocketAddr {
    let route = Route {
        name: "default/all/0".into(),
        hostnames: vec![],
        matches: vec![RouteMatch { path: PathMatch::Prefix("/".into()), method: None, headers: vec![] }],
        request_headers: HeaderModifier::default(),
        response_headers: HeaderModifier::default(),
        redirect: None,
        backends: vec![Backend { name: "backend".into(), weight: 1, resolved: true, endpoints: vec![backend] }],
        timeouts: Timeouts::default(),
        retry: None,
    };
    let listener = Listener { name: "http".into(), port: 80, hostname: None, tls: None, routes: vec![route.into()] };
    let snapshot = Snapshot { version: "v1".into(), listeners: vec![listener] };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(ConfigDiscoveryServer::new(Controller(pb::Snapshot::from(&snapshot))))
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    addr
}

/// Starts a backend that answers `/slow` after `slow` and anything else at once.
async fn backend(slow: Duration) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let head = read_head(&mut stream).await?;
                if head.starts_with("GET /slow") {
                    tokio::time::sleep(slow).await;
                }
                let answer = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndone";
                stream.write_all(answer.as_bytes()).await.ok()
            });
        }
    });
    addr
}

/// The head of a message, or `None` when the other side closed first.
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&raw).into_owned())
}

/// The status and the head of the answer to a GET, or `None` when there
/// was no answer.
async fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
    stream.write_all(format!("GET {path} HTTP/1.1\r\nhost: test.local\r\n\r\n").as_bytes()).await.ok()?;
    let head = tokio::time::timeout(PATIENCE, read_head(&mut stream)).await.ok()??;
    Some((head.split_whitespace().nth(1)?.parse().ok()?, head.to_ascii_lowercase()))
}

async fn status(port: u16, path: &str) -> Option<u16> {
    get(port, path).await.map(|(status, _)| status)
}

/// Where the tests take their ports: below the range the system picks from
/// for port 0, so no listener that asks for any port gets one of them.
const PORTS: std::ops::Range<u16> = 20_000..32_000;

/// A free port that no other caller in this process gets.
fn free_port() -> u16 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let span = usize::from(PORTS.end - PORTS.start);
    // Another test process starts at another place in the range.
    let first = std::process::id() as usize;
    for _ in 0..span {
        let offset = (first + NEXT.fetch_add(1, Ordering::Relaxed)) % span;
        let port = PORTS.start + u16::try_from(offset).expect("an offset within the range");
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port between {} and {}", PORTS.start, PORTS.end);
}

/// The proxy binary as a process. Killed when the test ends.
struct Proxy {
    process: Child,
    port: u16,
    admin: u16,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Proxy {
    /// Starts a proxy and waits until it has its snapshot.
    async fn start(controller: SocketAddr, drain_timeout: Duration) -> Self {
        Self::start_with(controller, drain_timeout, 1).await
    }

    /// A proxy with this many threads, each in a runtime of its own.
    async fn start_with(controller: SocketAddr, drain_timeout: Duration, threads: usize) -> Self {
        let (port, admin) = (free_port(), free_port());
        let process = Command::new(env!("CARGO_BIN_EXE_windgap-proxy"))
            .args(["--controller", &format!("http://{controller}")])
            .args(["--gateway-namespace", "default", "--gateway-name", "edge"])
            .args(["--threads", &threads.to_string()])
            .args(["--bind", "127.0.0.1", "--listener", &format!("80={port}")])
            .args(["--admin", &format!("127.0.0.1:{admin}")])
            .args(["--shutdown-delay-seconds", &DELAY.as_secs().to_string()])
            .args(["--drain-timeout-seconds", &drain_timeout.as_secs().to_string()])
            .env("WINDGAP_LOG", "error")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("starting the proxy");
        let proxy = Self { process, port, admin };
        let started = Instant::now();
        while status(admin, "/readyz").await != Some(200) {
            assert!(started.elapsed() < PATIENCE, "the proxy did not become ready");
            tokio::time::sleep(ms(50)).await;
        }
        proxy
    }

    /// Sends SIGTERM, as the kubelet does.
    fn terminate(&self) {
        let sent = Command::new("kill").args(["-TERM", &self.process.id().to_string()]).status();
        assert!(sent.is_ok_and(|status| status.success()), "sending SIGTERM");
    }

    /// How the process ended, or `None` when it still runs after `limit`.
    async fn exit(&mut self, limit: Duration) -> Option<ExitStatus> {
        let started = Instant::now();
        loop {
            if let Some(status) = self.process.try_wait().expect("the state of the proxy") {
                return Some(status);
            }
            if started.elapsed() > limit {
                return None;
            }
            tokio::time::sleep(ms(50)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_lets_a_request_finish_and_then_the_proxy_exits() {
    let backend = backend(ms(3000)).await;
    let mut proxy = Proxy::start(controller(backend).await, Duration::from_secs(60)).await;
    let (port, admin) = (proxy.port, proxy.admin);
    let (quick, head) = get(port, "/quick").await.expect("an answer");
    assert!(quick == 200 && !head.contains("connection: close"), "{head}");

    let slow = tokio::spawn(async move { status(port, "/slow").await });
    tokio::time::sleep(ms(300)).await;
    proxy.terminate();
    let signalled = Instant::now();

    // First it reports not ready, still serves, and asks clients to leave.
    tokio::time::sleep(ms(300)).await;
    assert_eq!((status(admin, "/healthz").await, status(admin, "/readyz").await), (Some(200), Some(503)));
    let (quick, head) = get(port, "/quick").await.expect("an answer during the delay");
    assert!(quick == 200 && head.contains("connection: close"), "{head}");
    assert!(signalled.elapsed() < DELAY, "the checks above ran after the delay");

    // Then it stops taking connections.
    while TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
        assert!(signalled.elapsed() < DELAY + Duration::from_secs(5), "the listener stayed open");
        tokio::time::sleep(ms(50)).await;
    }
    assert!(signalled.elapsed() >= DELAY);

    // The request that was in flight gets its answer, and the proxy exits
    // right after it, not at the drain timeout.
    assert_eq!(slow.await.unwrap(), Some(200));
    let ended = proxy.exit(Duration::from_secs(10)).await.expect("the proxy to exit once it is idle");
    assert!(ended.success(), "{ended}");
    assert!(signalled.elapsed() >= ms(2500), "it exited before the request ended: {:?}", signalled.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_in_every_runtime_finish_before_the_proxy_exits() {
    let backend = backend(ms(2000)).await;
    let mut proxy = Proxy::start_with(controller(backend).await, Duration::from_secs(60), 4).await;
    let port = proxy.port;

    // More connections than runtimes, so that the requests are in several.
    let slow: Vec<_> = (0..16).map(|_| tokio::spawn(async move { status(port, "/slow").await })).collect();
    tokio::time::sleep(ms(300)).await;
    proxy.terminate();
    let signalled = Instant::now();

    for request in slow {
        assert_eq!(request.await.unwrap(), Some(200));
    }
    let ended = proxy.exit(Duration::from_secs(10)).await.expect("the proxy to exit once it is idle");
    assert!(ended.success(), "{ended}");
    assert!(signalled.elapsed() >= ms(1500), "it exited before the requests ended: {:?}", signalled.elapsed());
}

/// With them a touched byte takes 2 MiB of the proxy's memory.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxy_runs_without_transparent_huge_pages() {
    let proxy = Proxy::start(controller(backend(ms(0)).await).await, Duration::from_secs(5)).await;
    let status = std::fs::read_to_string(format!("/proc/{}/status", proxy.process.id())).expect("the process status");
    let line = status.lines().find(|line| line.starts_with("THP_enabled:")).expect("a THP_enabled line");
    assert_eq!(line.split_whitespace().nth(1), Some("0"), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_drain_gives_up_at_its_timeout() {
    let backend = backend(Duration::from_secs(120)).await;
    let drain_timeout = Duration::from_secs(2);
    let mut proxy = Proxy::start(controller(backend).await, drain_timeout).await;
    let port = proxy.port;

    let stuck = tokio::spawn(async move { status(port, "/slow").await });
    tokio::time::sleep(ms(300)).await;
    proxy.terminate();
    let signalled = Instant::now();

    let ended = proxy.exit(Duration::from_secs(20)).await.expect("the proxy to exit at the drain timeout");
    assert!(ended.success(), "{ended}");
    assert!(signalled.elapsed() >= DELAY + drain_timeout, "{:?}", signalled.elapsed());
    // The request that never ended is dropped.
    assert_eq!(stuck.await.unwrap(), None);
}
