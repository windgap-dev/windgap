//! The proxy on real sockets: a Pingora server in this process, with
//! backends and clients on loopback.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use http::{HeaderName, HeaderValue, StatusCode};
use pingora::apps::http_app::HttpServer;
use pingora::server::Server;
use pingora::services::listening::Service;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use windgap_core::{
    BackendProtocol, Cors, HeaderModifier, Listener, Mirror, PathMatch, PathModifier, QueryMatch, Redirect, Retry,
    Rewrite, Route, RouteMatch, RoutingTable, Snapshot,
};

use crate::access::{AccessLog, Sink};
use crate::admin::Admin;
use crate::drain::Lifecycle;
use crate::gateway::{Gateway, Limits, Listener as Bound, Timeouts};
use crate::tls::CertStore;

/// Longest wait for anything in a test.
const PATIENCE: Duration = Duration::from_secs(20);
/// What a busy machine may add to a wait.
const SLACK: Duration = Duration::from_millis(1500);

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

/// Whether `took` is `wanted`, give or take what a busy machine adds.
fn about(took: Duration, wanted: Duration) -> bool {
    took + ms(50) >= wanted && took <= wanted + SLACK
}

/// A proxy that runs until the test process ends.
struct Proxy {
    /// Gateway port to the local port that stands for it.
    ports: HashMap<u16, u16>,
    admin: u16,
    lifecycle: Arc<Lifecycle>,
    access: Arc<AccessLog>,
    logged: Sink,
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

impl Proxy {
    async fn start(snapshot: Snapshot, timeouts: Timeouts) -> Self {
        Self::start_with(snapshot, timeouts, 1, crate::READ_BUFFER).await
    }

    /// A proxy with this many threads, each in a runtime of its own, and
    /// this read buffer for a client connection.
    async fn start_with(snapshot: Snapshot, timeouts: Timeouts, threads: usize, read_buffer: usize) -> Self {
        Self::launch(snapshot, timeouts, Limits::default(), threads, read_buffer).await
    }

    /// A proxy that refuses what is over `limits`, with this many threads.
    async fn start_limited(snapshot: Snapshot, limits: Limits, threads: usize) -> Self {
        Self::launch(snapshot, self::limits(), limits, threads, crate::READ_BUFFER).await
    }

    async fn launch(
        snapshot: Snapshot,
        timeouts: Timeouts,
        limits: Limits,
        threads: usize,
        read_buffer: usize,
    ) -> Self {
        let mut ports = HashMap::new();
        let mut listeners = HashMap::new();
        for listener in &snapshot.listeners {
            let bind = *ports.entry(listener.port).or_insert_with(free_port);
            listeners.insert(bind, Bound { gateway_port: listener.port, tls: listener.tls.is_some() });
        }
        let admin = free_port();
        let lifecycle = Arc::new(Lifecycle::default());

        let logged = Sink::default();
        let access = Arc::new(AccessLog::to(logged.clone()));
        let (shared, log) = (lifecycle.clone(), access.clone());
        std::thread::spawn(move || {
            let mut server = Server::new_with_opt_and_conf(None, crate::server_conf(threads, 1));
            server.bootstrap();
            pingora::tls::install_default_crypto_provider();
            let certs = Arc::new(ArcSwap::from_pointee(CertStore::build(&snapshot, &CertStore::default())));
            let table = Arc::new(ArcSwap::from_pointee(RoutingTable::compile(&snapshot)));
            let app = Gateway::new(table, listeners.clone(), shared.clone(), timeouts, limits, log);
            let shares = crate::runtimes::split(threads, threads);
            let host = [127, 0, 0, 1].into();
            let proxies =
                crate::proxy_services(&server.configuration, &app, host, &listeners, &certs, &shares, read_buffer);
            for proxy in proxies.expect("the proxy services") {
                server.add_service(proxy);
            }
            let mut probes = Service::new("admin".to_string(), HttpServer::new_app(Admin::new(shared)));
            probes.add_tcp(&format!("127.0.0.1:{admin}"));
            server.add_service(probes);
            server.run_forever();
        });

        let started = Instant::now();
        for port in ports.values().chain([&admin]) {
            while TcpStream::connect(("127.0.0.1", *port)).await.is_err() {
                assert!(started.elapsed() < PATIENCE, "the proxy did not start");
                tokio::time::sleep(ms(20)).await;
            }
        }
        Self { ports, admin, lifecycle, access, logged }
    }

    /// The access log so far, without the time each line starts with.
    fn access_log(&self) -> Vec<String> {
        self.access.flush(PATIENCE);
        self.logged
            .text()
            .lines()
            .map(|line| line.split_once("  ").map_or(line, |(_, rest)| rest).to_string())
            .collect()
    }

    /// The local port of the plain HTTP listener.
    fn http(&self) -> u16 {
        self.ports[&80]
    }
}

/// The limits a Gateway has when nothing sets them.
fn limits() -> Timeouts {
    let seconds = |n| Some(Duration::from_secs(n));
    Timeouts { idle_seconds: 90, client: seconds(60), backend_connect: seconds(5), backend: seconds(60) }
}

/// A snapshot with one plain HTTP listener.
fn http(routes: Vec<Route>) -> Snapshot {
    let routes = routes.into_iter().map(Arc::new).collect();
    let listener = Listener { name: "http".into(), port: 80, hostname: None, tls: None, routes };
    Snapshot { version: "test".into(), listeners: vec![listener] }
}

/// A route for the paths under `path` to one backend with `endpoints`,
/// which are picked in turn.
fn route(path: &str, endpoints: &[SocketAddr]) -> Route {
    Route {
        name: format!("default/test{path}"),
        matches: vec![RouteMatch { path: PathMatch::Prefix(path.into()), ..RouteMatch::default() }],
        backends: vec![windgap_core::Backend {
            name: "backend".into(),
            weight: 1,
            resolved: true,
            endpoints: endpoints.to_vec(),
            ..windgap_core::Backend::default()
        }],
        ..Route::default()
    }
}

fn retry(attempts: u32, codes: &[u16], backoff: Duration) -> Option<Retry> {
    Some(Retry { codes: codes.to_vec(), attempts, backoff })
}

/// A request a backend received.
#[derive(Clone)]
struct Hit {
    at: Instant,
    method: String,
    path: String,
    head: String,
    body: Vec<u8>,
}

/// What a backend answers.
struct Reply {
    status: u16,
    /// The wait before the answer starts.
    after: Duration,
    body: Vec<u8>,
    /// The body goes out in this many parts, `gap` apart.
    parts: usize,
    gap: Duration,
    /// Header lines of its own, each ending in `\r\n`.
    headers: &'static str,
}

fn reply(status: u16) -> Reply {
    Reply { status, after: Duration::ZERO, body: b"ok".to_vec(), parts: 1, gap: Duration::ZERO, headers: "" }
}

type Hits = Arc<Mutex<Vec<Hit>>>;
/// Gets the number of requests the backend had before this one.
type Answer = Arc<dyn Fn(usize, &Hit) -> Reply + Send + Sync>;

/// A backend pod. It reads a whole request, then answers and closes.
struct Upstream {
    addr: SocketAddr,
    hits: Hits,
}

impl Upstream {
    async fn start(answer: impl Fn(usize, &Hit) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Hits::default();
        let (seen, answer): (Hits, Answer) = (hits.clone(), Arc::new(answer));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, seen.clone(), answer.clone()));
            }
        });
        Self { addr, hits }
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits.lock().unwrap().clone()
    }
}

async fn serve(mut stream: TcpStream, hits: Hits, answer: Answer) -> std::io::Result<()> {
    let (head, body) = match read_message(&mut stream).await {
        Some(message) => message,
        None => return Ok(()),
    };
    let mut words = head.split_whitespace();
    let (method, path) = (words.next().unwrap_or_default().to_string(), words.next().unwrap_or_default().to_string());
    let hit = Hit { at: Instant::now(), method, path, head, body };
    let reply = {
        let mut hits = hits.lock().unwrap();
        let reply = answer(hits.len(), &hit);
        hits.push(hit);
        reply
    };
    tokio::time::sleep(reply.after).await;
    let head = format!(
        "HTTP/1.1 {} Test\r\ncontent-length: {}\r\nconnection: close\r\n{BACKEND_HEADERS}{}\r\n",
        reply.status,
        reply.body.len(),
        reply.headers
    );
    stream.write_all(head.as_bytes()).await?;
    let size = reply.body.len().div_ceil(reply.parts.max(1)).max(1);
    for (n, part) in reply.body.chunks(size).enumerate() {
        if n > 0 {
            tokio::time::sleep(reply.gap).await;
        }
        stream.write_all(part).await?;
    }
    stream.shutdown().await
}

/// Headers every answer of a backend has, for routes that change them.
const BACKEND_HEADERS: &str = "x-from: backend\r\nx-seen: backend\r\nx-internal: yes\r\n";

/// The value of a header in the head of a message.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.trim().eq_ignore_ascii_case(name).then_some(value.trim()))
}

/// Reads the head of a message and its body, which is as long as
/// `content-length` says or comes in chunks. `None` when the other side
/// closed first.
async fn read_message(stream: &mut (impl AsyncRead + Unpin)) -> Option<(String, Vec<u8>)> {
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    // The head and where it ends.
    let mut head: Option<(String, usize)> = None;
    loop {
        if head.is_none()
            && let Some(at) = raw.windows(4).position(|window| window == b"\r\n\r\n")
        {
            head = Some((String::from_utf8_lossy(&raw[..at + 4]).into_owned(), at + 4));
        }
        if let Some((head, start)) = &head {
            let chunked = header(head, "transfer-encoding").is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
            let body = if chunked {
                dechunk(&raw[*start..])
            } else {
                let length = header(head, "content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
                raw.get(*start..*start + length).map(<[u8]>::to_vec)
            };
            if let Some(body) = body {
                return Some((head.clone(), body));
            }
        }
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => raw.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
}

/// The body of a chunked message, once all of it is there.
fn dechunk(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = raw.windows(2).position(|window| window == b"\r\n")?;
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..line]).ok()?.trim(), 16).ok()?;
        raw = &raw[line + 2..];
        if size == 0 {
            return raw.starts_with(b"\r\n").then_some(body);
        }
        body.extend_from_slice(raw.get(..size)?);
        raw = raw.get(size + 2..)?;
    }
}

/// An address nothing listens on, so connections to it are refused.
fn refusing() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], free_port()))
}

/// An address that takes no connection: its queue of waiting ones is full,
/// so a new one gets no answer. Holds for as long as the value lives.
struct Unanswering {
    addr: SocketAddr,
    _listener: TcpListener,
    _waiting: Vec<TcpStream>,
}

impl Unanswering {
    async fn start() -> Self {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut waiting = Vec::new();
        // Nothing accepts them, so they pile up until the queue is full.
        while let Ok(connected) = tokio::time::timeout(ms(500), TcpStream::connect(addr)).await {
            waiting.push(connected.expect("a connection until the queue is full"));
            assert!(waiting.len() < 64, "the queue never filled");
        }
        Self { addr, _listener: listener, _waiting: waiting }
    }
}

/// A certificate for `secure.test` and a client that trusts it and no other.
/// `protocols` is what the client offers in the handshake.
struct Secure {
    tls: windgap_core::Tls,
    trusted: rustls::RootCertStore,
}

impl Secure {
    fn new() -> Self {
        Self::named(&["secure.test"])
    }

    /// A certificate for these names.
    fn named(names: &[&str]) -> Self {
        let names = names.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        let made = rcgen::generate_simple_self_signed(names).expect("a certificate");
        let mut trusted = rustls::RootCertStore::empty();
        trusted.add(made.cert.der().clone()).unwrap();
        let tls = windgap_core::Tls {
            certificate: made.cert.pem().into(),
            private_key: made.signing_key.serialize_pem().into(),
        };
        Self { tls, trusted }
    }

    /// An HTTPS listener for `secure.test` with this certificate.
    fn listener(&self, routes: Vec<Route>) -> Snapshot {
        let listener = Listener {
            name: "https".into(),
            port: 443,
            hostname: Some("secure.test".into()),
            tls: Some(self.tls.clone()),
            routes: routes.into_iter().map(Arc::new).collect(),
        };
        Snapshot { version: "test".into(), listeners: vec![listener] }
    }

    /// Connects to the proxy's HTTPS port as `name`.
    async fn connect(
        &self,
        proxy: &Proxy,
        name: &'static str,
        protocols: &[&[u8]],
    ) -> std::io::Result<TlsStream<TcpStream>> {
        let provider = rustls::crypto::CryptoProvider::get_default().expect("the proxy installed one").clone();
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(self.trusted.clone())
            .with_no_client_auth();
        config.alpn_protocols = protocols.iter().map(|protocol| protocol.to_vec()).collect();
        let stream = TcpStream::connect(("127.0.0.1", proxy.ports[&443])).await.unwrap();
        TlsConnector::from(Arc::new(config)).connect(name.try_into().unwrap(), stream).await
    }
}

/// What a client got.
struct Got {
    /// 0 when the proxy closed without an answer.
    status: u16,
    head: String,
    body: Vec<u8>,
    took: Duration,
}

impl Got {
    fn header(&self, name: &str) -> Option<&str> {
        header(&self.head, name)
    }

    /// Whether the whole body the head announced arrived.
    fn whole(&self) -> bool {
        self.header("content-length").and_then(|value| value.parse::<usize>().ok()) == Some(self.body.len())
    }
}

fn request(method: &str, path: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let head =
        format!("{method} {path} HTTP/1.1\r\nhost: test.local\r\n{headers}content-length: {}\r\n\r\n", body.len());
    [head.as_bytes(), body].concat()
}

/// Sends bytes on a new connection and reads until the proxy closes it.
async fn exchange(port: u16, raw: &[u8]) -> Got {
    let started = Instant::now();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.expect("a connection to the proxy");
    stream.write_all(raw).await.expect("sending the request");
    read_to_close(&mut stream, started).await
}

async fn read_to_close(stream: &mut (impl AsyncRead + Unpin), started: Instant) -> Got {
    let mut raw = Vec::new();
    // A reset after the answer still leaves the answer in `raw`.
    let read = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut raw)).await;
    assert!(read.is_ok(), "the proxy kept the connection open");
    let took = started.elapsed();
    let end = raw.windows(4).position(|window| window == b"\r\n\r\n").map_or(raw.len(), |at| at + 4);
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let status = head.split_whitespace().nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
    Got { status, head, body: raw[end..].to_vec(), took }
}

/// One request that asks the proxy to close the connection after it.
async fn send(port: u16, method: &str, path: &str, body: &[u8]) -> Got {
    exchange(port, &request(method, path, "connection: close\r\n", body)).await
}

async fn get(port: u16, path: &str) -> Got {
    send(port, "GET", path, b"").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_routed_or_answered_by_the_proxy() {
    let backend = Upstream::start(|_, _| Reply { body: b"from the backend".to_vec(), ..reply(200) }).await;
    let mut app = route("/app", &[backend.addr]);
    app.request_headers = HeaderModifier {
        set: vec![(HeaderName::from_static("x-set"), HeaderValue::from_static("by-the-route"))],
        add: vec![(HeaderName::from_static("x-list"), HeaderValue::from_static("added"))],
        remove: vec![HeaderName::from_static("x-secret")],
    };
    app.response_headers = HeaderModifier {
        set: vec![(HeaderName::from_static("x-from"), HeaderValue::from_static("the-route"))],
        add: vec![(HeaderName::from_static("x-seen"), HeaderValue::from_static("the-route"))],
        remove: vec![HeaderName::from_static("x-internal")],
    };
    let mut unresolved = route("/unresolved", &[]);
    unresolved.backends[0].resolved = false;
    let mut moved = route("/moved", &[]);
    moved.backends.clear();
    moved.redirect = Some(Redirect {
        scheme: Some("https".into()),
        hostname: None,
        port: None,
        path: None,
        status: StatusCode::MOVED_PERMANENTLY,
    });
    let plain = route("/plain", &[backend.addr]);
    let proxy = Proxy::start(http(vec![app, plain, route("/empty", &[]), unresolved, moved]), limits()).await;

    let headers = "connection: close\r\nx-set: by-the-client\r\nx-list: sent\r\nx-secret: hidden\r\n";
    let got = exchange(proxy.http(), &request("POST", "/app/one?x=1", headers, b"hello")).await;
    assert_eq!((got.status, got.body.as_slice()), (200, b"from the backend".as_slice()));
    let hits = backend.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].method.as_str(), hits[0].path.as_str()), ("POST", "/app/one?x=1"));
    assert_eq!(hits[0].body, b"hello");
    assert_eq!(header(&hits[0].head, "x-set"), Some("by-the-route"));
    assert!(header(&hits[0].head, "x-secret").is_none());
    let list: Vec<&str> = hits[0].head.lines().filter(|line| line.to_ascii_lowercase().starts_with("x-list")).collect();
    assert_eq!(list.len(), 2, "{list:?}");
    // The route changes the answer's headers too.
    assert_eq!(got.header("x-from"), Some("the-route"));
    assert!(got.header("x-internal").is_none());
    let seen: Vec<&str> = got.head.lines().filter(|line| line.to_ascii_lowercase().starts_with("x-seen")).collect();
    assert_eq!(seen.len(), 2, "{seen:?}");

    assert_eq!(get(proxy.http(), "/no-route").await.status, 404);
    assert_eq!(get(proxy.http(), "/empty").await.status, 503);
    assert_eq!(get(proxy.http(), "/unresolved").await.status, 500);
    let moved = get(proxy.http(), "/moved/x?y=1").await;
    assert_eq!((moved.status, moved.header("location")), (301, Some("https://test.local/moved/x?y=1")));
    assert_eq!(backend.hits().len(), 1);
    // A route that changes no header leaves the answer as the backend sent it.
    assert_eq!(get(proxy.http(), "/plain").await.header("x-from"), Some("backend"));

    let upstream = backend.addr;
    assert_eq!(
        proxy.access_log(),
        [
            format!(
                "INFO access: method=POST path=\"/app/one\" status=200 route=\"default/test/app\" upstream={upstream} tries=1"
            ),
            "INFO access: method=GET path=\"/no-route\" status=404 route=\"\" tries=0".to_string(),
            "INFO access: method=GET path=\"/empty\" status=503 route=\"default/test/empty\" tries=0".to_string(),
            "INFO access: method=GET path=\"/unresolved\" status=500 route=\"default/test/unresolved\" tries=0"
                .to_string(),
            "INFO access: method=GET path=\"/moved/x\" status=301 route=\"default/test/moved\" tries=0".to_string(),
            format!(
                "INFO access: method=GET path=\"/plain\" status=200 route=\"default/test/plain\" upstream={upstream} tries=1"
            ),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_route_sends_a_request_on_with_another_path_and_host() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let mut strip = route("/api", &[backend.addr]);
    strip.rewrite =
        Some(Rewrite { hostname: Some("inside.test".into()), path: Some(PathModifier::Prefix(String::new())) });
    let mut swap = route("/v1", &[backend.addr]);
    swap.rewrite = Some(Rewrite { hostname: None, path: Some(PathModifier::Prefix("/v2/".into())) });
    let mut whole = route("/status", &[backend.addr]);
    whole.rewrite = Some(Rewrite { hostname: None, path: Some(PathModifier::Full("/healthz".into())) });
    let mut host = route("/host", &[backend.addr]);
    host.rewrite = Some(Rewrite { hostname: Some("other.test".into()), path: None });
    // A rewrite and a header change of the same route: the rewrite names the host.
    host.request_headers.set = vec![(HeaderName::from_static("host"), HeaderValue::from_static("header.test"))];
    let proxy = Proxy::start(http(vec![strip, swap, whole, host, route("/", &[backend.addr])]), limits()).await;

    let paths = [
        ("/api/users?page=2", "/users?page=2", "inside.test"),
        ("/api", "/", "inside.test"),
        ("/api?x=1", "/?x=1", "inside.test"),
        ("/v1/items/7", "/v2/items/7", "test.local"),
        ("/v1", "/v2", "test.local"),
        ("/status/deep?probe=1", "/healthz?probe=1", "test.local"),
        ("/host/kept?a=b", "/host/kept?a=b", "other.test"),
        ("/plain/kept", "/plain/kept", "test.local"),
    ];
    for (sent, _, _) in paths {
        assert_eq!(get(proxy.http(), sent).await.status, 200, "{sent}");
    }
    let hits = backend.hits();
    assert_eq!(hits.len(), paths.len());
    for (hit, (sent, wanted, host)) in hits.iter().zip(paths) {
        assert_eq!(hit.path, wanted, "{sent}");
        assert_eq!(header(&hit.head, "host"), Some(host), "{sent}");
    }
    // The log has the path the client asked for.
    assert!(proxy.access_log()[0].contains("path=\"/api/users\" status=200"), "{:?}", proxy.access_log()[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redirect_can_name_another_path() {
    let redirect = |path: PathModifier| Redirect {
        scheme: None,
        hostname: None,
        port: None,
        path: Some(path),
        status: StatusCode::FOUND,
    };
    let mut prefix = route("/old", &[]);
    prefix.backends.clear();
    prefix.redirect = Some(redirect(PathModifier::Prefix("/new".into())));
    let mut whole = route("/login", &[]);
    whole.backends.clear();
    whole.redirect = Some(Redirect {
        hostname: Some("accounts.test".into()),
        status: StatusCode::PERMANENT_REDIRECT,
        ..redirect(PathModifier::Full("/sign-in".into()))
    });
    let proxy = Proxy::start(http(vec![prefix, whole]), limits()).await;

    let location = |path: &'static str| {
        let port = proxy.http();
        async move {
            let got = get(port, path).await;
            (got.status, got.header("location").map(str::to_string))
        }
    };
    let to = |location: &str| Some(location.to_string());
    assert_eq!(location("/old/page?x=1").await, (302, to("http://test.local/new/page?x=1")));
    assert_eq!(location("/old").await, (302, to("http://test.local/new")));
    assert_eq!(location("/old/").await, (302, to("http://test.local/new/")));
    assert_eq!(location("/login/now?next=%2Fhome").await, (308, to("http://accounts.test/sign-in?next=%2Fhome")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_query_parameter_picks_the_route_and_a_backend_has_its_own_headers() {
    let one = Upstream::start(|_, _| Reply { body: b"one".to_vec(), ..reply(200) }).await;
    let two = Upstream::start(|_, _| Reply { body: b"two".to_vec(), ..reply(200) }).await;
    let named = |name: &'static str, addr: SocketAddr| windgap_core::Backend {
        name: name.into(),
        weight: 1,
        resolved: true,
        endpoints: vec![addr],
        request_headers: HeaderModifier {
            set: vec![(HeaderName::from_static("x-backend"), HeaderValue::from_static(name))],
            remove: vec![HeaderName::from_static("x-secret")],
            ..HeaderModifier::default()
        },
        response_headers: HeaderModifier {
            set: vec![(HeaderName::from_static("x-served-by"), HeaderValue::from_static(name))],
            ..HeaderModifier::default()
        },
        // The backend's own path under the route's host.
        rewrite: Some(Rewrite { hostname: None, path: Some(PathModifier::Prefix(format!("/{name}"))) }),
        ..windgap_core::Backend::default()
    };
    let mut split = route("/split", &[]);
    split.backends = vec![named("one", one.addr), named("two", two.addr)];
    split.request_headers.set = vec![(HeaderName::from_static("x-route"), HeaderValue::from_static("split"))];
    split.rewrite = Some(Rewrite { hostname: Some("split.test".into()), path: Some(PathModifier::Full("/x".into())) });
    let mut beta = route("/", &[two.addr]);
    beta.matches[0].query = vec![QueryMatch { name: "version".into(), value: "beta 2".into() }];
    let proxy = Proxy::start(http(vec![split, beta, route("/", &[one.addr])]), limits()).await;

    // The headers of a backend go with the requests that it gets.
    let headers = "connection: close\r\nx-secret: hidden\r\n";
    for _ in 0..24 {
        let got = exchange(proxy.http(), &request("GET", "/split/page?n=1", headers, b"")).await;
        assert_eq!(got.status, 200);
        assert_eq!(got.header("x-served-by").map(str::as_bytes), Some(got.body.as_slice()));
    }
    assert_eq!(one.hits().len() + two.hits().len(), 24);
    for (name, upstream) in [("one", &one), ("two", &two)] {
        assert!(!upstream.hits().is_empty(), "{name} got no request");
        for hit in upstream.hits() {
            assert_eq!(header(&hit.head, "x-backend"), Some(name));
            assert_eq!(header(&hit.head, "x-route"), Some("split"));
            assert!(header(&hit.head, "x-secret").is_none());
            assert_eq!(hit.path, format!("/{name}/page?n=1"));
            assert_eq!(header(&hit.head, "host"), Some("split.test"));
        }
    }

    let served = |path: &'static str| {
        let port = proxy.http();
        async move { String::from_utf8(get(port, path).await.body).unwrap() }
    };
    assert_eq!(served("/page").await, "one");
    assert_eq!(served("/page?version=beta%202").await, "two");
    assert_eq!(served("/page?a=b&version=beta+2").await, "two");
    assert_eq!(served("/page?version=beta").await, "one");
    assert_eq!(served("/page?version=beta&version=beta+2").await, "one");
    // A backend without header changes leaves the answer alone.
    assert!(get(proxy.http(), "/page").await.header("x-served-by").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_is_told_which_origins_may_read_an_answer() {
    // A backend with a CORS answer of its own, wider than the route's.
    let own = "access-control-allow-origin: *\r\naccess-control-allow-methods: DELETE\r\n";
    let backend = Upstream::start(move |_, _| Reply { headers: own, ..reply(200) }).await;
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let mut open = route("/", &[backend.addr]);
    open.cors = Some(Cors {
        allow_origins: names(&["https://*.shop.test"]),
        allow_credentials: true,
        allow_methods: names(&["GET", "PUT"]),
        allow_headers: names(&["x-ask"]),
        expose_headers: names(&["x-from"]),
        max_age: 600,
    });
    // The same policy on a rule that answers with a redirect.
    let mut moved = route("/moved", &[]);
    moved.backends.clear();
    moved.cors = open.cors.clone();
    moved.redirect = Some(Redirect {
        scheme: None,
        hostname: Some("new.shop.test".into()),
        port: None,
        path: None,
        status: StatusCode::FOUND,
    });
    let proxy = Proxy::start(http(vec![open, moved]), limits()).await;
    let preflight = |origin: &str| {
        let asks = "access-control-request-method: PUT\r\naccess-control-request-headers: x-ask\r\n";
        request("OPTIONS", "/cart", &format!("origin: {origin}\r\n{asks}connection: close\r\n"), b"")
    };

    // The proxy answers a preflight by itself.
    let allowed = exchange(proxy.http(), &preflight("https://www.shop.test")).await;
    assert_eq!(allowed.status, 204);
    assert_eq!(allowed.header("access-control-allow-origin"), Some("https://www.shop.test"));
    assert_eq!(allowed.header("access-control-allow-credentials"), Some("true"));
    assert_eq!(allowed.header("access-control-allow-methods"), Some("GET, PUT"));
    assert_eq!(allowed.header("access-control-allow-headers"), Some("x-ask"));
    assert_eq!(allowed.header("access-control-max-age"), Some("600"));
    let refused = exchange(proxy.http(), &preflight("https://evil.test")).await;
    assert_eq!(refused.status, 204);
    assert_eq!(refused.header("access-control-allow-origin"), None);
    assert_eq!(refused.header("access-control-allow-methods"), None);
    assert!(backend.hits().is_empty());

    // A request goes to the backend, and its answer says who may read it.
    let from = |origin: &str| request("GET", "/cart", &format!("origin: {origin}\r\nconnection: close\r\n"), b"");
    let allowed = exchange(proxy.http(), &from("https://www.shop.test")).await;
    assert_eq!((allowed.status, allowed.body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(allowed.header("access-control-allow-origin"), Some("https://www.shop.test"));
    assert_eq!(allowed.header("access-control-allow-credentials"), Some("true"));
    assert_eq!(allowed.header("access-control-expose-headers"), Some("x-from"));
    assert_eq!(allowed.header("access-control-allow-methods"), None);
    assert_eq!(allowed.header("vary"), Some("origin"));
    let refused = exchange(proxy.http(), &from("https://evil.test")).await;
    assert_eq!(refused.status, 200);
    assert_eq!(refused.header("access-control-allow-origin"), None);
    assert_eq!(refused.header("access-control-allow-methods"), None);
    assert_eq!(refused.header("vary"), Some("origin"));
    // An OPTIONS request that is no preflight is the backend's to answer.
    let plain = exchange(proxy.http(), &request("OPTIONS", "/cart", "connection: close\r\n", b"")).await;
    assert_eq!(plain.status, 200);
    assert_eq!(backend.hits().len(), 3);

    // A page of an allowed origin may follow the rule's redirect.
    let from = |origin: &str| request("GET", "/moved", &format!("origin: {origin}\r\nconnection: close\r\n"), b"");
    let allowed = exchange(proxy.http(), &from("https://www.shop.test")).await;
    assert_eq!((allowed.status, allowed.header("location")), (302, Some("http://new.shop.test/moved")));
    assert_eq!(allowed.header("access-control-allow-origin"), Some("https://www.shop.test"));
    assert_eq!(allowed.header("vary"), Some("origin"));
    let refused = exchange(proxy.http(), &from("https://evil.test")).await;
    assert_eq!((refused.status, refused.header("access-control-allow-origin")), (302, None));
    assert_eq!(refused.header("vary"), Some("origin"));
}

/// Waits until a backend has had `count` requests.
async fn hits_of(backend: &Upstream, count: usize) -> Vec<Hit> {
    let started = Instant::now();
    while backend.hits().len() < count && started.elapsed() < PATIENCE {
        tokio::time::sleep(ms(10)).await;
    }
    backend.hits()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_gets_a_copy_and_its_answer_is_dropped() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    // Slower than the backend, and with another answer.
    let shadow = Upstream::start(|_, _| Reply { after: ms(300), body: b"shadow".to_vec(), ..reply(500) }).await;
    let rare = Upstream::start(|_, _| reply(200)).await;
    let mirror = |to: &Upstream, numerator, denominator| Mirror {
        name: "shadow".into(),
        endpoints: vec![to.addr],
        numerator,
        denominator,
        ..Mirror::default()
    };
    let mut copied = route("/", &[backend.addr]);
    copied.request_headers.set = vec![(HeaderName::from_static("x-route"), HeaderValue::from_static("copied"))];
    copied.rewrite = Some(Rewrite { hostname: None, path: Some(PathModifier::Prefix("/v2".into())) });
    copied.mirrors = vec![mirror(&shadow, 1, 1), mirror(&rare, 1, 4), mirror(&rare, 1, 1)];
    // A mirror that takes no connection changes nothing.
    copied.mirrors[2].endpoints = vec![refusing()];
    let proxy = Proxy::start(http(vec![copied]), limits()).await;

    let got = send(proxy.http(), "POST", "/orders?id=7", b"an order").await;
    assert_eq!((got.status, got.body.as_slice()), (200, b"ok".as_slice()));
    assert!(got.took < ms(300), "the request waited for its mirror: {:?}", got.took);
    let copies = hits_of(&shadow, 1).await;
    assert_eq!(copies.len(), 1);
    // The copy is what the route makes of the request.
    assert_eq!((copies[0].method.as_str(), copies[0].path.as_str()), ("POST", "/v2/orders?id=7"));
    assert_eq!(copies[0].body, b"an order");
    assert_eq!(header(&copies[0].head, "x-route"), Some("copied"));
    assert_eq!(header(&copies[0].head, "host"), Some("test.local"));

    // A request without a body is copied as well, and one in four to `rare`.
    for _ in 0..7 {
        assert_eq!(get(proxy.http(), "/").await.status, 200);
    }
    assert_eq!(hits_of(&shadow, 8).await.len(), 8);
    assert_eq!(hits_of(&rare, 2).await.len(), 2);
    assert_eq!(backend.hits().len(), 8);

    // A body too large to keep is not copied.
    let large = vec![b'x'; crate::mirror::BODY_MOST + 1];
    assert_eq!(send(proxy.http(), "POST", "/large", &large).await.status, 200);
    assert_eq!(hits_of(&backend, 9).await.len(), 9);
    tokio::time::sleep(ms(200)).await;
    assert_eq!(shadow.hits().len(), 8);
}

/// A mirror that answers every request with `103` and then `200`, on a
/// connection it keeps. Counts its connections and its requests.
async fn hinting_first() -> (SocketAddr, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connections, requests) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let counts = (connections.clone(), requests.clone());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counts.0.fetch_add(1, Ordering::SeqCst);
            let requests = counts.1.clone();
            tokio::spawn(async move {
                while read_message(&mut stream).await.is_some() {
                    requests.fetch_add(1, Ordering::SeqCst);
                    let answer = "HTTP/1.1 103 Early Hints\r\nlink: </a.css>\r\n\r\n\
                                  HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    stream.write_all(answer.as_bytes()).await.ok()?;
                }
                Some(())
            });
        }
    });
    (addr, connections, requests)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_that_answers_early_first_keeps_its_connection() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let (shadow, connections, requests) = hinting_first().await;
    let mut copied = route("/", &[backend.addr]);
    copied.mirrors = vec![Mirror {
        name: "shadow".into(),
        endpoints: vec![shadow],
        numerator: 1,
        denominator: 1,
        ..Mirror::default()
    }];
    let proxy = Proxy::start(http(vec![copied]), limits()).await;

    // One connection from the client, so one runtime makes every copy.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy.http())).await.unwrap();
    for sent in 1..=3 {
        stream.write_all(b"GET / HTTP/1.1\r\nhost: test.local\r\n\r\n").await.unwrap();
        let (head, _) = read_message(&mut stream).await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let started = Instant::now();
        while requests.load(Ordering::SeqCst) < sent {
            assert!(started.elapsed() < PATIENCE, "the mirror got {} of {sent}", requests.load(Ordering::SeqCst));
            tokio::time::sleep(ms(10)).await;
        }
        // Time for the copy's answer to be read to its end.
        tokio::time::sleep(ms(100)).await;
    }
    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

/// A backend that answers its first connection with 503 once it has the
/// start of a body, and every later one with 200 and the body it got.
async fn failing_once_mid_body(start: &'static [u8]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((mut stream, _)) = listener.accept().await {
            let failing = std::mem::take(&mut first);
            tokio::spawn(async move {
                if failing {
                    let wanted = [b"\r\n\r\n".as_slice(), start].concat();
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !raw.windows(wanted.len()).any(|window| window == wanted) {
                        let read = stream.read(&mut chunk).await.ok().filter(|read| *read > 0)?;
                        raw.extend_from_slice(&chunk[..read]);
                    }
                    let answer = "HTTP/1.1 503 Test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                    return stream.write_all(answer.as_bytes()).await.ok();
                }
                let (_, body) = read_message(&mut stream).await?;
                let head = format!("HTTP/1.1 200 Test\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                stream.write_all(&[head.as_bytes(), &body].concat()).await.ok()
            });
        }
    });
    backend
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mirror_gets_the_body_once_when_a_request_is_tried_again() {
    let shadow = Upstream::start(|_, _| reply(200)).await;
    let mut tried = route("/", &[failing_once_mid_body(b"AB").await]);
    tried.retry = retry(1, &[503], ms(10));
    let (numerator, denominator) = (1, 1);
    let shadowed =
        Mirror { name: "shadow".into(), endpoints: vec![shadow.addr], numerator, denominator, ..Mirror::default() };
    tried.mirrors = vec![shadowed];
    let proxy = Proxy::start(http(vec![tried]), limits()).await;

    // The body comes in two parts, and the first try fails between them.
    let started = Instant::now();
    let mut stream = TcpStream::connect(("127.0.0.1", proxy.http())).await.unwrap();
    let head = "PUT /order HTTP/1.1\r\nhost: test.local\r\nconnection: close\r\ncontent-length: 4\r\n\r\nAB";
    stream.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(ms(200)).await;
    stream.write_all(b"CD").await.unwrap();
    let got = read_to_close(&mut stream, started).await;
    assert_eq!((got.status, got.body.as_slice()), (200, b"ABCD".as_slice()));

    let copies = hits_of(&shadow, 1).await;
    assert_eq!(copies.len(), 1);
    assert_eq!(copies[0].body, b"ABCD");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_longer_than_the_routes_timeout_gets_504() {
    let slow =
        |_: usize, hit: &Hit| Reply { after: if hit.path.contains("slow") { ms(3000) } else { ms(0) }, ..reply(200) };
    let backend = Upstream::start(slow).await;
    let mut limited = route("/", &[backend.addr]);
    limited.timeouts.request = Some(ms(400));
    let proxy = Proxy::start(http(vec![limited]), limits()).await;

    assert_eq!(get(proxy.http(), "/quick").await.status, 200);
    let got = get(proxy.http(), "/slow").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(400)), "{:?}", got.took);
    // No retry stanza: one try.
    assert_eq!(backend.hits().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_try_is_made_again_only_for_a_safe_method() {
    let backend = Upstream::start(|_, _| Reply { after: ms(3000), ..reply(200) }).await;
    let mut tried = route("/", &[backend.addr]);
    tried.timeouts.backend_request = Some(ms(300));
    tried.retry = retry(2, &[], ms(20));
    let proxy = Proxy::start(http(vec![tried]), limits()).await;

    let got = get(proxy.http(), "/read").await;
    assert_eq!(got.status, 504);
    assert!(got.took >= ms(900), "three tries of 300 ms: {:?}", got.took);
    assert_eq!(backend.hits().len(), 3);

    // The backend may have acted on it already.
    let got = send(proxy.http(), "POST", "/write", b"x=1").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(300)), "{:?}", got.took);
    assert_eq!(backend.hits().iter().filter(|hit| hit.method == "POST").count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_request_timeout_covers_every_try() {
    let backend = Upstream::start(|_, _| Reply { after: ms(3000), ..reply(200) }).await;
    let mut tried = route("/", &[backend.addr]);
    tried.timeouts.request = Some(ms(700));
    tried.timeouts.backend_request = Some(ms(300));
    tried.retry = retry(10, &[], ms(10));
    let proxy = Proxy::start(http(vec![tried]), limits()).await;

    let got = get(proxy.http(), "/").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(700)), "{:?}", got.took);
    // Two whole tries and the start of a third, not the eleven the route allows.
    let tries = backend.hits().len();
    assert!((2..=3).contains(&tries), "{tries} tries");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_connection_is_tried_again_for_any_method() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let (refused, also_refused) = (refusing(), refusing());
    let mut tried = route("/tried", &[refused, backend.addr]);
    tried.retry = retry(1, &[], ms(10));
    let mut nowhere = route("/nowhere", &[refused, also_refused]);
    nowhere.retry = retry(3, &[], ms(10));
    let once = route("/once", &[refused, backend.addr]);
    let proxy = Proxy::start(http(vec![tried, nowhere, once]), limits()).await;

    // The first pick of a route is its first endpoint.
    let got = send(proxy.http(), "POST", "/tried", b"x=1").await;
    assert_eq!(got.status, 200);
    let hits = backend.hits();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].body, b"x=1");

    assert_eq!(send(proxy.http(), "POST", "/nowhere", b"x=1").await.status, 502);
    // Without a retry stanza the first failure is the answer.
    assert_eq!(get(proxy.http(), "/once").await.status, 502);
    assert_eq!(backend.hits().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listed_status_is_tried_again_with_the_same_body() {
    // The first request to reach either pod fails.
    let seen = Arc::new(AtomicUsize::new(0));
    let flaky = |seen: Arc<AtomicUsize>| {
        move |_: usize, _: &Hit| reply(if seen.fetch_add(1, Ordering::Relaxed) == 0 { 503 } else { 200 })
    };
    let (one, two) = (Upstream::start(flaky(seen.clone())).await, Upstream::start(flaky(seen)).await);
    let down = Upstream::start(|n, _| Reply { body: format!("try {n}").into_bytes(), ..reply(503) }).await;
    let broken = Upstream::start(|_, _| reply(500)).await;

    let mut tried = route("/tried", &[one.addr, two.addr]);
    tried.retry = retry(2, &[503], ms(10));
    let mut given_up = route("/down", &[down.addr]);
    given_up.retry = retry(2, &[503], ms(10));
    let mut other_status = route("/broken", &[broken.addr]);
    other_status.retry = retry(2, &[503], ms(10));
    let plain = route("/plain", &[down.addr]);
    let proxy = Proxy::start(http(vec![tried, given_up, other_status, plain]), limits()).await;

    let body = vec![b'a'; 10 * 1024];
    let got = send(proxy.http(), "POST", "/tried", &body).await;
    assert_eq!(got.status, 200);
    // The new try went to the other pod, with the whole body.
    assert_eq!((one.hits().len(), two.hits().len()), (1, 1));
    assert!(one.hits()[0].body == body && two.hits()[0].body == body);

    // Out of tries: the client gets the last answer.
    let got = get(proxy.http(), "/down").await;
    assert_eq!((got.status, got.body.as_slice()), (503, b"try 2".as_slice()));
    assert_eq!(down.hits().len(), 3);

    // A status the route does not name, and a route with no retry stanza.
    assert_eq!(get(proxy.http(), "/broken").await.status, 500);
    assert_eq!(broken.hits().len(), 1);
    assert_eq!(get(proxy.http(), "/plain").await.status, 503);
    assert_eq!(down.hits().len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_too_large_to_keep_is_not_sent_again() {
    let backend = Upstream::start(|_, _| reply(503)).await;
    let mut tried = route("/", &[backend.addr]);
    tried.retry = retry(3, &[503], ms(10));
    let proxy = Proxy::start(http(vec![tried]), limits()).await;

    // Pingora keeps the first 64 KB of a body to send it again.
    let small = vec![b'a'; 60 * 1024];
    assert_eq!(send(proxy.http(), "POST", "/small", &small).await.status, 503);
    let hits = backend.hits();
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|hit| hit.body == small));

    let large = vec![b'a'; 100 * 1024];
    assert_eq!(send(proxy.http(), "POST", "/large", &large).await.status, 503);
    let hits = backend.hits();
    assert_eq!(hits.len(), 5, "one try for the large body");
    assert!(hits[4].body == large);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_try_counts_the_body_from_its_start() {
    let backend =
        Upstream::start(|n, hit| Reply { body: hit.body.clone(), ..reply(if n == 0 { 503 } else { 200 }) }).await;
    let mut tried = route("/", &[backend.addr]);
    tried.retry = retry(1, &[503], ms(10));
    let limits = Limits { request_body: Some(1000), ..Limits::default() };
    let proxy = Proxy::start_limited(http(vec![tried]), limits, 1).await;

    // Over half of the limit: counted on both tries it would be over it.
    let body = vec![b'a'; 600];
    let got = send(proxy.http(), "POST", "/order", &body).await;
    assert_eq!(got.status, 200);
    assert!(got.body == body);
    assert_eq!(backend.hits().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wait_between_tries_doubles_up_to_ten_times_the_first() {
    let backend = Upstream::start(|_, _| reply(503)).await;
    let mut tried = route("/", &[backend.addr]);
    tried.retry = retry(6, &[503], ms(50));
    let proxy = Proxy::start(http(vec![tried]), limits()).await;

    assert_eq!(get(proxy.http(), "/").await.status, 503);
    let hits = backend.hits();
    assert_eq!(hits.len(), 7);
    let waits: Vec<Duration> = hits.windows(2).map(|pair| pair[1].at - pair[0].at).collect();
    // Each wait is spread between half of its length and all of it.
    for (wait, full) in waits.iter().zip([50, 100, 200, 400, 500, 500]) {
        assert!(*wait >= ms(full / 2) && *wait <= ms(full + 250), "waited {waits:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gateways_limits_hold_without_route_timeouts() {
    let slow =
        |_: usize, hit: &Hit| Reply { after: if hit.path.contains("slow") { ms(3000) } else { ms(0) }, ..reply(200) };
    let backend = Upstream::start(slow).await;
    let mut patient = route("/patient", &[backend.addr]);
    patient.timeouts.backend_request = Some(ms(10_000));
    let timeouts =
        Timeouts { idle_seconds: 1, client: Some(ms(400)), backend_connect: Some(ms(400)), backend: Some(ms(800)) };
    let proxy = Proxy::start(http(vec![patient, route("/", &[backend.addr])]), timeouts).await;

    // A backend that says nothing.
    let got = get(proxy.http(), "/slow").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(800)), "{:?}", got.took);
    // The shorter of the route's limit and the Gateway's wins.
    let got = get(proxy.http(), "/patient/slow").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(800)), "{:?}", got.took);

    // A client that stops in the middle of its body, before the backend's
    // time to answer is over.
    let stalled = b"POST /upload HTTP/1.1\r\nhost: test.local\r\ncontent-length: 10\r\n\r\nab";
    let got = exchange(proxy.http(), stalled).await;
    assert_eq!(got.status, 408);
    assert!(about(got.took, ms(400)), "{:?}", got.took);

    // A connection with no request on it is closed after the idle time.
    let mut stream = TcpStream::connect(("127.0.0.1", proxy.http())).await.unwrap();
    stream.write_all(&request("GET", "/quick", "", b"")).await.unwrap();
    let (head, _) = read_message(&mut stream).await.expect("an answer");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let idle = Instant::now();
    let closed = tokio::time::timeout(PATIENCE, stream.read(&mut [0u8; 16])).await.expect("the proxy to close");
    assert!(matches!(closed, Ok(0) | Err(_)));
    assert!(about(idle.elapsed(), ms(1000)), "{:?}", idle.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_that_outlives_the_timeout_is_cut() {
    // Ten parts, 150 ms apart.
    let dripping = |_: usize, _: &Hit| Reply { body: vec![b'a'; 1000], parts: 10, gap: ms(150), ..reply(200) };
    let backend = Upstream::start(dripping).await;
    let mut limited = route("/limited", &[backend.addr]);
    limited.timeouts.request = Some(ms(500));
    let proxy = Proxy::start(http(vec![limited, route("/", &[backend.addr])]), limits()).await;

    let got = get(proxy.http(), "/whole").await;
    assert!(got.status == 200 && got.whole());

    let got = get(proxy.http(), "/limited").await;
    assert_eq!(got.status, 200);
    assert!(!got.whole() && !got.body.is_empty(), "{} bytes", got.body.len());
    assert!(about(got.took, ms(500)), "{:?}", got.took);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_probes_and_the_connections_follow_the_proxys_state() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let proxy = Proxy::start(http(vec![route("/", &[backend.addr])]), limits()).await;
    let probe = |path: &'static str| async move { get(proxy.admin, path).await.status };
    // One request on a connection the client would keep.
    let kept = || async {
        let mut stream = TcpStream::connect(("127.0.0.1", proxy.http())).await.unwrap();
        stream.write_all(&request("GET", "/", "", b"")).await.unwrap();
        read_message(&mut stream).await.expect("an answer").0
    };

    assert_eq!((probe("/healthz").await, probe("/readyz").await, probe("/other").await), (200, 503, 404));
    proxy.lifecycle.set_configured();
    assert_eq!(probe("/readyz").await, 200);
    let head = kept().await;
    assert!(head.starts_with("HTTP/1.1 200") && header(&head, "connection") != Some("close"), "{head}");

    // Shutting down: not ready, still serving, and asking clients to leave.
    proxy.lifecycle.start_draining();
    assert_eq!((probe("/healthz").await, probe("/readyz").await), (200, 503));
    let head = kept().await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(header(&head, "connection").map(str::to_ascii_lowercase).as_deref(), Some("close"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_https_listener_answers_with_the_gateways_certificate() {
    let backend = Upstream::start(|_, _| Reply { body: b"over tls".to_vec(), ..reply(200) }).await;
    let secure = Secure::new();
    let proxy = Proxy::start(secure.listener(vec![route("/", &[backend.addr])]), limits()).await;

    let started = Instant::now();
    let mut stream = secure.connect(&proxy, "secure.test", &[]).await.expect("a handshake");
    stream.write_all(&request("GET", "/", "connection: close\r\n", b"")).await.unwrap();
    let got = read_to_close(&mut stream, started).await;
    assert_eq!((got.status, got.body.as_slice()), (200, b"over tls".as_slice()));
    assert!(header(&backend.hits()[0].head, "host").is_some());

    // No listener serves this name.
    assert!(secure.connect(&proxy, "other.test", &[]).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_another_https_listener_than_its_connection_gets_421() {
    let first = Upstream::start(|_, _| Reply { body: b"first".to_vec(), ..reply(200) }).await;
    let second = Upstream::start(|_, _| Reply { body: b"second".to_vec(), ..reply(200) }).await;
    let secure = Secure::named(&["first.test", "second.test"]);
    let listener = |name: &str, backend: &Upstream| Listener {
        name: name.into(),
        port: 443,
        hostname: Some(format!("{name}.test")),
        tls: Some(secure.tls.clone()),
        routes: vec![Arc::new(Route { hostnames: vec![format!("{name}.test")], ..route("/", &[backend.addr]) })],
    };
    let snapshot =
        Snapshot { version: "test".into(), listeners: vec![listener("first", &first), listener("second", &second)] };
    let proxy = Proxy::start(snapshot, limits()).await;

    let over_http1 = |host: &'static str| {
        let (secure, proxy) = (&secure, &proxy);
        async move {
            let started = Instant::now();
            let mut stream = secure.connect(proxy, "first.test", &[]).await.expect("a handshake");
            let head = format!("GET / HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            let got = read_to_close(&mut stream, started).await;
            (got.status, got.body)
        }
    };
    assert_eq!(over_http1("first.test").await, (200, b"first".to_vec()));
    assert_eq!(over_http1("FIRST.test:443").await, (200, b"first".to_vec()));
    assert_eq!(over_http1("second.test").await.0, 421);
    // No listener takes this host.
    assert_eq!(over_http1("other.test").await.0, 404);

    let stream = secure.connect(&proxy, "second.test", &[b"h2"]).await.expect("a handshake");
    let (client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);
    let over_http2 = |host: &'static str| {
        let mut client = client.clone();
        async move {
            let head = http::Request::builder().uri(format!("https://{host}/")).body(()).unwrap();
            let (answer, _) = client.send_request(head, true).unwrap();
            let answer = answer.await.expect("an answer");
            let (status, mut receiving) = (answer.status().as_u16(), answer.into_body());
            let mut received = Vec::new();
            while let Some(part) = receiving.data().await {
                received.extend_from_slice(&part.expect("the body"));
            }
            (status, received)
        }
    };
    assert_eq!(over_http2("second.test").await, (200, b"second".to_vec()));
    assert_eq!(over_http2("first.test").await.0, 421);
    // The connection goes on for its own listener.
    assert_eq!(over_http2("second.test").await, (200, b"second".to_vec()));
    assert_eq!((first.hits().len(), second.hits().len()), (2, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_reaches_only_the_routes_of_its_hosts_listener() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let listener = |name: &str, hostname: Option<&str>| Listener {
        name: name.into(),
        port: 80,
        hostname: hostname.map(str::to_string),
        tls: None,
        routes: vec![Arc::new(Route {
            hostnames: hostname.iter().map(|host| host.to_string()).collect(),
            ..route(&format!("/{name}"), &[backend.addr])
        })],
    };
    let snapshot = Snapshot {
        version: "test".into(),
        listeners: vec![listener("any", None), listener("wide", Some("*.example.test"))],
    };
    let proxy = Proxy::start(snapshot, limits()).await;

    let status = |host: &'static str, path: &'static str| {
        let port = proxy.http();
        async move {
            let head = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
            exchange(port, head.as_bytes()).await.status
        }
    };
    assert_eq!(status("other.test", "/any").await, 200);
    assert_eq!(status("other.test", "/wide").await, 404);
    assert_eq!(status("a.example.test", "/wide").await, 200);
    // The listener for every host does not take what another one has.
    assert_eq!(status("a.example.test", "/any").await, 404);
}

/// The sockets that listen on a loopback port.
#[cfg(target_os = "linux")]
fn listening(port: u16) -> usize {
    let local = format!("0100007F:{port:04X}");
    let sockets = std::fs::read_to_string("/proc/self/net/tcp").expect("the kernel's list of sockets");
    let listens = |line: &&str| {
        let mut fields = line.split_whitespace().skip(1);
        fields.next() == Some(local.as_str()) && fields.nth(1) == Some("0A")
    };
    sockets.lines().filter(listens).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_runtime_answers_on_the_gateways_ports() {
    const RUNTIMES: usize = 4;
    let backend = Upstream::start(|_, _| reply(200)).await;
    let secure = Secure::new();
    let mut snapshot = secure.listener(vec![route("/", &[backend.addr])]);
    snapshot.listeners.extend(http(vec![route("/", &[backend.addr])]).listeners);
    let proxy = Proxy::start_with(snapshot, limits(), RUNTIMES, crate::READ_BUFFER).await;

    #[cfg(target_os = "linux")]
    for port in proxy.ports.values() {
        let started = Instant::now();
        while listening(*port) != RUNTIMES {
            assert!(started.elapsed() < PATIENCE, "{} sockets listen on port {port}", listening(*port));
            tokio::time::sleep(ms(20)).await;
        }
    }

    // More connections at a time than there are runtimes.
    let plain: Vec<_> = (0..16).map(|_| tokio::spawn(get(proxy.http(), "/"))).collect();
    for answer in plain {
        assert_eq!(answer.await.unwrap().status, 200);
    }
    for _ in 0..16 {
        let started = Instant::now();
        let mut stream = secure.connect(&proxy, "secure.test", &[]).await.expect("a handshake");
        stream.write_all(&request("GET", "/", "connection: close\r\n", b"")).await.unwrap();
        assert_eq!(read_to_close(&mut stream, started).await.status, 200);
    }
    assert_eq!(backend.hits().len(), 32);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_larger_than_the_read_buffer_arrives_whole() {
    // The default, the smallest the proxy takes, and Pingora's default.
    for read_buffer in [crate::READ_BUFFER, *crate::READ_BUFFERS.start(), 64 * 1024] {
        a_large_request_arrives_whole(read_buffer).await;
    }
}

/// A header of 32 KiB and a body of 320 KiB, over HTTP and over TLS.
async fn a_large_request_arrives_whole(read_buffer: usize) {
    let backend = Upstream::start(|_, hit| Reply { body: hit.body.clone(), ..reply(200) }).await;
    let secure = Secure::new();
    let mut snapshot = secure.listener(vec![route("/", &[backend.addr])]);
    snapshot.listeners.extend(http(vec![route("/", &[backend.addr])]).listeners);
    let proxy = Proxy::start_with(snapshot, limits(), 1, read_buffer).await;

    let long = "a".repeat(2 * crate::READ_BUFFER);
    let headers = format!("connection: close\r\nx-long: {long}\r\n");
    let body: Vec<u8> = (0..20 * crate::READ_BUFFER).map(|at| (at % 251) as u8).collect();
    let raw = request("POST", "/", &headers, &body);

    let plain = exchange(proxy.http(), &raw).await;
    assert_eq!(plain.status, 200, "read buffer {read_buffer}");
    assert!(plain.body == body, "the body came back whole, read buffer {read_buffer}");

    let started = Instant::now();
    let mut stream = secure.connect(&proxy, "secure.test", &[]).await.expect("a handshake");
    stream.write_all(&raw).await.unwrap();
    // Without it the end of a large request can stay in the client's TLS buffer.
    stream.flush().await.unwrap();
    let tls = read_to_close(&mut stream, started).await;
    assert_eq!(tls.status, 200, "read buffer {read_buffer}");
    assert!(tls.body == body, "the body came back whole over TLS, read buffer {read_buffer}");

    let hits = backend.hits();
    assert_eq!(hits.len(), 2);
    for hit in &hits {
        assert_eq!(header(&hit.head, "x-long"), Some(long.as_str()));
        assert!(hit.body == body);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_requests_share_a_connection_and_are_tried_again() {
    // The first request to reach the pod fails.
    let backend =
        Upstream::start(|n, hit| Reply { body: hit.body.clone(), ..reply(if n == 0 { 503 } else { 200 }) }).await;
    let mut tried = route("/", &[backend.addr]);
    tried.hostnames = vec!["secure.test".into()];
    tried.retry = retry(1, &[503], ms(10));
    let secure = Secure::new();
    let proxy = Proxy::start(secure.listener(vec![tried]), limits()).await;

    let stream = secure.connect(&proxy, "secure.test", &[b"h2", b"http/1.1"]).await.expect("a handshake");
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    let (client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);

    let post = |path: &'static str, body: &'static [u8]| {
        let mut client = client.clone();
        async move {
            let uri = format!("https://secure.test{path}");
            let head = http::Request::builder().method("POST").uri(uri).body(()).unwrap();
            let (answer, mut sending) = client.send_request(head, false).unwrap();
            sending.send_data(bytes::Bytes::from_static(body), true).unwrap();
            let answer = answer.await.expect("an answer");
            let (status, mut receiving) = (answer.status().as_u16(), answer.into_body());
            let mut received = Vec::new();
            while let Some(part) = receiving.data().await {
                let part = part.expect("the body");
                receiving.flow_control().release_capacity(part.len()).unwrap();
                received.extend_from_slice(&part);
            }
            (status, received)
        }
    };

    // Two at once on the one connection. The route is found by `:authority`.
    let (first, second) = tokio::join!(post("/one", b"first body"), post("/two", b"second body"));
    assert_eq!(first, (200, b"first body".to_vec()));
    assert_eq!(second, (200, b"second body".to_vec()));
    // Three requests reached the pod: one of the two was sent again, whole.
    let hits = backend.hits();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].body, if hits[0].path == "/one" { b"first body".as_slice() } else { b"second body" });
    assert_eq!(hits.iter().filter(|hit| hit.path == hits[0].path).count(), 2);
}

/// A backend that speaks HTTP/2 from the first byte, without TLS. It answers
/// with the path it was asked for.
async fn http2_only() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                // An HTTP/1 request is no preface: the handshake fails.
                let Ok(mut connection) = h2::server::handshake(stream).await else { return };
                while let Some(Ok((asked, mut answering))) = connection.accept().await {
                    let body = bytes::Bytes::from(asked.uri().path().to_string());
                    let head = http::Response::builder().status(200).body(()).unwrap();
                    if let Ok(mut sending) = answering.send_response(head, false) {
                        let _ = sending.send_data(body, true);
                    }
                }
            });
        }
    });
    backend
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_without_tls_works_to_a_backend_and_from_a_client() {
    let backend = http2_only().await;
    let mut over_http2 = route("/", &[backend]);
    over_http2.backends[0].protocol = BackendProtocol::H2c;
    let mut moved = route("/old", &[backend]);
    moved.backends[0].protocol = BackendProtocol::H2c;
    moved.rewrite = Some(Rewrite { hostname: None, path: Some(PathModifier::Prefix("/new".into())) });
    let plain = Upstream::start(|_, _| reply(200)).await;
    let proxy = Proxy::start(http(vec![over_http2, moved, route("/p", &[plain.addr])]), limits()).await;

    // An HTTP/1 client reaches a backend that speaks HTTP/2 only.
    let got = get(proxy.http(), "/from-http1").await;
    assert_eq!((got.status, dechunk(&got.body)), (200, Some(b"/from-http1".to_vec())));

    // A client that starts with an HTTP/2 preface is answered in HTTP/2.
    let stream = TcpStream::connect(("127.0.0.1", proxy.http())).await.unwrap();
    let (mut client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);
    // A new path keeps the host, which HTTP/2 has in the address.
    for (asked, wanted) in [("/from-http2", "/from-http2"), ("/old/item", "/new/item")] {
        let head = http::Request::builder().uri(format!("http://test.local{asked}")).body(()).unwrap();
        let (answer, _) = client.send_request(head, true).unwrap();
        let answer = tokio::time::timeout(PATIENCE, answer).await.expect("an answer in time").expect("an answer");
        assert_eq!(answer.status(), 200, "{asked}");
        let mut receiving = answer.into_body();
        let part = receiving.data().await.expect("a body").expect("the body");
        assert_eq!(part.as_ref(), wanted.as_bytes());
    }

    // An HTTP/1 request shorter than a preface is read at once.
    let short = exchange(proxy.http(), b"GET /p HTTP/1.0\r\n\r\n").await;
    assert_eq!(short.status, 200);
    assert!(short.took < SLACK, "the short request took {:?}", short.took);
    // So is one that starts like a preface and is none.
    let near = exchange(proxy.http(), b"PRI * HTTP/1.1\r\nhost: test.local\r\nconnection: close\r\n\r\n").await;
    assert_ne!(near.status, 0);
}

/// A backend that answers an upgrade and sends back what it gets.
async fn echoing() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (head, _) = read_message(&mut stream).await?;
                assert!(
                    header(&head, "upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket")),
                    "{head}"
                );
                let switch = "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\n\r\n";
                stream.write_all(switch.as_bytes()).await.ok()?;
                let (mut reading, mut writing) = stream.split();
                tokio::io::copy(&mut reading, &mut writing).await.ok()
            });
        }
    });
    backend
}

/// A connection to the proxy that a backend took as a WebSocket.
async fn upgraded(port: u16) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let upgrade = "GET /chat HTTP/1.1\r\nhost: test.local\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\
                   sec-websocket-version: 13\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    stream.write_all(upgrade.as_bytes()).await.unwrap();
    let (head, _) = read_message(&mut stream).await.expect("an answer");
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    stream
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_lives_while_data_moves() {
    let backend = echoing().await;
    let timeouts = Timeouts { client: Some(ms(600)), backend: Some(ms(600)), ..limits() };
    let proxy = Proxy::start(http(vec![route("/", &[backend])]), timeouts).await;

    let mut stream = upgraded(proxy.http()).await;

    // Longer than both limits in total, never silent for as long as one.
    let opened = Instant::now();
    for n in 0..8 {
        let sent = format!("message {n}");
        stream.write_all(sent.as_bytes()).await.unwrap();
        let mut received = vec![0u8; sent.len()];
        tokio::time::timeout(PATIENCE, stream.read_exact(&mut received))
            .await
            .expect("an echo")
            .expect("an open socket");
        assert_eq!(received, sent.as_bytes());
        tokio::time::sleep(ms(200)).await;
    }
    assert!(opened.elapsed() > ms(1500));

    // Silent: closed when the limit is over.
    let silent = Instant::now();
    let closed = tokio::time::timeout(PATIENCE, stream.read(&mut [0u8; 16])).await.expect("the proxy to close");
    assert!(matches!(closed, Ok(0) | Err(_)));
    assert!(silent.elapsed() <= ms(600) + SLACK, "{:?}", silent.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backend_that_does_not_take_the_connection_gets_504_or_another_try() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let silent = Unanswering::start().await;
    let mut tried = route("/tried", &[silent.addr, backend.addr]);
    tried.retry = retry(1, &[], ms(10));
    let timeouts = Timeouts { backend_connect: Some(ms(400)), ..limits() };
    let proxy = Proxy::start(http(vec![tried, route("/", &[silent.addr])]), timeouts).await;

    let got = get(proxy.http(), "/").await;
    assert_eq!(got.status, 504);
    assert!(about(got.took, ms(400)), "{:?}", got.took);

    // Nothing reached a backend, so any method goes to the next pod.
    let got = send(proxy.http(), "POST", "/tried", b"x=1").await;
    assert_eq!(got.status, 200);
    assert!(about(got.took, ms(400)), "{:?}", got.took);
    assert_eq!(backend.hits().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_over_the_limit_gets_413() {
    let backend = Upstream::start(|_, hit| Reply { body: hit.body.clone(), ..reply(200) }).await;
    let socket = echoing().await;
    let mut chat = route("/chat", &[socket]);
    chat.name = "default/chat".into();
    let limits = Limits { request_body: Some(1000), ..Limits::default() };
    let proxy = Proxy::start_limited(http(vec![chat, route("/", &[backend.addr])]), limits, 1).await;

    // As large as the limit, with a length and in chunks.
    let most = vec![b'a'; 1000];
    let whole = send(proxy.http(), "POST", "/most", &most).await;
    assert_eq!(whole.status, 200);
    assert!(whole.body == most);
    let chunked = |body: &[u8]| {
        let head =
            "POST /chunks HTTP/1.1\r\nhost: test.local\r\nconnection: close\r\ntransfer-encoding: chunked\r\n\r\n";
        let mut raw = head.as_bytes().to_vec();
        for part in body.chunks(300) {
            raw.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            raw.extend_from_slice(part);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        raw
    };
    assert_eq!(exchange(proxy.http(), &chunked(&most)).await.status, 200);
    assert_eq!(backend.hits().len(), 2);

    // One byte more. The length says so before the body is read.
    let over = vec![b'a'; 1001];
    assert_eq!(send(proxy.http(), "POST", "/over", &over).await.status, 413);
    assert_eq!(backend.hits().len(), 2, "the pod did not get the request");
    // In chunks the proxy learns it while it passes the body on.
    assert_eq!(exchange(proxy.http(), &chunked(&over)).await.status, 413);
    assert!(backend.hits().iter().all(|hit| hit.body.len() <= 1000), "no pod got a whole body over the limit");
    let log = proxy.access_log();
    assert_eq!(log.iter().filter(|line| line.contains("status=413")).count(), 2, "{log:?}");

    // The data of a WebSocket is not a body.
    let mut stream = upgraded(proxy.http()).await;
    let sent = vec![b'w'; 4000];
    stream.write_all(&sent).await.unwrap();
    let mut received = vec![0u8; sent.len()];
    tokio::time::timeout(PATIENCE, stream.read_exact(&mut received)).await.expect("an echo").expect("an open socket");
    assert!(received == sent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_head_over_the_limit_gets_431() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let secure = Secure::new();
    let mut snapshot = secure.listener(vec![route("/", &[backend.addr])]);
    snapshot.listeners.extend(http(vec![route("/", &[backend.addr])]).listeners);
    let limits = Limits { request_header: Some(2048), ..Limits::default() };
    let proxy = Proxy::start_limited(snapshot, limits, 1).await;
    let long = "a".repeat(2048);

    let short = request("GET", "/short", "connection: close\r\nx-short: yes\r\n", b"");
    assert_eq!(exchange(proxy.http(), &short).await.status, 200);
    let headers = format!("connection: close\r\nx-long: {long}\r\n");
    assert_eq!(exchange(proxy.http(), &request("GET", "/long", &headers, b"")).await.status, 431);

    // HTTP/2 counts the headers of each request by its own rule.
    let stream = secure.connect(&proxy, "secure.test", &[b"h2"]).await.expect("a handshake");
    let (client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);
    let get = |path: &'static str, long: Option<&str>| {
        let mut client = client.clone();
        let mut head = http::Request::builder().uri(format!("https://secure.test{path}"));
        if let Some(long) = long {
            head = head.header("x-long", long);
        }
        async move {
            let (answer, _) = client.send_request(head.body(()).unwrap(), true).unwrap();
            answer.await.expect("an answer").status().as_u16()
        }
    };
    assert_eq!(get("/short", None).await, 200);
    assert_eq!(get("/long", Some(&long)).await, 431);
    // The connection outlives the refused request.
    assert_eq!(get("/again", None).await, 200);

    let paths: Vec<String> = backend.hits().into_iter().map(|hit| hit.path).collect();
    assert_eq!(paths, ["/short", "/short", "/again"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_proxy_closes_new_connections() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let limits = Limits { connections: Some(2), ..Limits::default() };
    // Two runtimes, each with its own socket: the count is for the proxy.
    let proxy = Proxy::start_limited(http(vec![route("/", &[backend.addr])]), limits, 2).await;
    let port = proxy.http();

    /// A connection that stays open after its request is answered.
    async fn kept(port: u16) -> Option<TcpStream> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        stream.write_all(&request("GET", "/", "", b"")).await.ok()?;
        let (head, _) = tokio::time::timeout(PATIENCE, read_message(&mut stream)).await.ok()??;
        head.starts_with("HTTP/1.1 200").then_some(stream)
    }
    // The start of the proxy left a connection that it may still count.
    let started = Instant::now();
    let mut open = Vec::new();
    while open.len() < 2 {
        assert!(started.elapsed() < PATIENCE, "the proxy took no connection");
        match kept(port).await {
            Some(stream) => open.push(stream),
            None => tokio::time::sleep(ms(20)).await,
        }
    }

    for _ in 0..4 {
        assert!(kept(port).await.is_none(), "a third connection was served");
    }

    // A place is free again when a connection ends.
    open.pop();
    let started = Instant::now();
    let third = loop {
        assert!(started.elapsed() < PATIENCE, "the proxy stayed full");
        match kept(port).await {
            Some(stream) => break stream,
            None => tokio::time::sleep(ms(20)).await,
        }
    };
    assert!(kept(port).await.is_none(), "a third connection was served");
    drop((open, third));
}

/// What a failed check of Pingora's own limits asks for.
const OWN_LIMITS: &str = "Pingora's own limits changed: correct \"Some limits hold without a setting\" in \
                          docs/configuration.md and this test";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_proxys_own_limits_hold_without_a_setting() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let secure = Secure::new();
    let mut snapshot = secure.listener(vec![route("/", &[backend.addr])]);
    snapshot.listeners.extend(http(vec![route("/", &[backend.addr])]).listeners);
    let proxy = Proxy::start(snapshot, limits()).await;

    // HTTP/1: 256 headers and a head of 1 MiB.
    let get = |path: &str, headers: String| request("GET", path, &format!("connection: close\r\n{headers}"), b"");
    let headers = |count: usize| (0..count).map(|n| format!("x-{n}: a\r\n")).collect::<String>();
    assert_eq!(exchange(proxy.http(), &get("/many", headers(200))).await.status, 200, "{OWN_LIMITS}");
    assert_eq!(exchange(proxy.http(), &get("/more", headers(300))).await.status, 400, "{OWN_LIMITS}");
    let long = |kib: usize| format!("x-long: {}\r\n", "a".repeat(kib * 1024));
    assert_eq!(exchange(proxy.http(), &get("/long", long(1000))).await.status, 200, "{OWN_LIMITS}");
    assert_eq!(exchange(proxy.http(), &get("/longer", long(1100))).await.status, 400, "{OWN_LIMITS}");

    // HTTP/2: 64 KiB of headers, and 100 requests at a time on a connection.
    let stream = secure.connect(&proxy, "secure.test", &[b"h2"]).await.expect("a handshake");
    let (client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);
    for (path, kib, status) in [("/long", 60, 200), ("/longer", 70, 431)] {
        let mut client = client.clone();
        let uri = format!("https://secure.test{path}");
        let head = http::Request::builder().uri(uri).header("x-long", "a".repeat(kib * 1024));
        let (answer, _) = client.send_request(head.body(()).unwrap(), true).unwrap();
        assert_eq!(answer.await.expect("an answer").status().as_u16(), status, "{kib} KiB: {OWN_LIMITS}");
    }
    assert_eq!(client.current_max_send_streams(), 100, "{OWN_LIMITS}");

    let paths: Vec<String> = backend.hits().into_iter().map(|hit| hit.path).collect();
    assert_eq!(paths, ["/many", "/long", "/long"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_above_pingoras_holds_for_http2_only() {
    let backend = Upstream::start(|_, _| reply(200)).await;
    let secure = Secure::new();
    let mut snapshot = secure.listener(vec![route("/", &[backend.addr])]);
    snapshot.listeners.extend(http(vec![route("/", &[backend.addr])]).listeners);
    let limits = Limits { request_header: Some(2 * 1024 * 1024), ..Limits::default() };
    let proxy = Proxy::start_limited(snapshot, limits, 1).await;

    // More than HTTP/2 takes without the setting.
    let stream = secure.connect(&proxy, "secure.test", &[b"h2"]).await.expect("a handshake");
    let (mut client, connection) = h2::client::handshake(stream).await.expect("an HTTP/2 connection");
    tokio::spawn(connection);
    let head = http::Request::builder().uri("https://secure.test/long").header("x-long", "a".repeat(150 * 1024));
    let (answer, _) = client.send_request(head.body(()).unwrap(), true).unwrap();
    assert_eq!(answer.await.expect("an answer").status().as_u16(), 200);

    // Under the setting, over what Pingora reads of an HTTP/1 head.
    let headers = format!("connection: close\r\nx-long: {}\r\n", "a".repeat(1100 * 1024));
    assert_eq!(exchange(proxy.http(), &request("GET", "/longer", &headers, b"")).await.status, 400, "{OWN_LIMITS}");
    assert_eq!(backend.hits().len(), 1);
}
