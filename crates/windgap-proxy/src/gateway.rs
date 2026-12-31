use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use async_trait::async_trait;
use http::header::{
    ACCESS_CONTROL_REQUEST_HEADERS, ACCESS_CONTROL_REQUEST_METHOD, CONTENT_LENGTH, HOST, LOCATION, ORIGIN, VARY,
};
use http::{HeaderName, HeaderValue, Method, Uri};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::protocols::http::ServerSession;
use pingora::proxy::{FailToProxy, ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use pingora::{Error, ErrorSource, ErrorType, Result};
use windgap_core::{
    BackendProtocol, CORS_HEADERS, CompiledRoute, CorsPolicy, HeaderModifier, PathMatch, PathModifier, Pick, Redirect,
    RequestView, RoutingTable,
};

use crate::access::{AccessLog, Entry};
use crate::drain::{InFlight, Lifecycle};
use crate::mirror::{Mirrored, Mirrors, Waits};
use crate::tls::ServerName;

/// A port the proxy listens on.
#[derive(Debug, Clone, Copy)]
pub struct Listener {
    /// The port in the Gateway spec that this one stands for.
    pub gateway_port: u16,
    pub tls: bool,
}

/// Routes requests with the current [`RoutingTable`].
#[derive(Clone)]
pub struct Gateway {
    table: Arc<ArcSwap<RoutingTable>>,
    /// By the port the proxy binds.
    listeners: HashMap<u16, Listener>,
    lifecycle: Arc<Lifecycle>,
    timeouts: Timeouts,
    limits: Limits,
    access: Arc<AccessLog>,
    mirrors: Arc<Mirrors>,
}

/// How long the proxy waits. `None` is no limit.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// For a client connection with no request on it. 0 is no limit.
    pub idle_seconds: u64,
    /// For a client to send or take more bytes.
    pub client: Option<Duration>,
    pub backend_connect: Option<Duration>,
    /// For a backend to send or take more bytes.
    pub backend: Option<Duration>,
}

/// What the proxy refuses. `None` is no limit.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    /// Bytes of a request's body.
    pub request_body: Option<u64>,
    /// Bytes of a request's head: the request line and the headers.
    pub request_header: Option<u32>,
    /// Client connections the proxy holds at a time.
    pub connections: Option<usize>,
}

pub struct Ctx {
    route: Option<Arc<CompiledRoute>>,
    upstream: Option<SocketAddr>,
    /// The place in the route of the backend that `upstream` is of.
    backend: Option<usize>,
    /// The place in the route of the match that the request met.
    matcher: usize,
    /// When the route's request timeout ends.
    deadline: Option<Instant>,
    /// When the time of the current try at a backend ends.
    try_deadline: Option<Instant>,
    /// Tries at a backend so far.
    tries: usize,
    /// The endpoints of the tries before the last one. Empty for all but
    /// the requests that are tried again.
    tried: Vec<SocketAddr>,
    /// Set when a backend's answer was dropped to try again.
    answer_dropped: bool,
    /// Bytes the request's body may still have.
    body_left: Option<u64>,
    /// The origin of a request that may read the answer of a route with a
    /// CORS filter.
    origin: Option<HeaderValue>,
    /// A copy for the route's mirrors, until the whole body has arrived.
    mirrored: Option<Box<Mirrored>>,
    /// Keeps the shutdown waiting for this request.
    _in_flight: InFlight,
}

/// What a request gets after routing.
enum Outcome {
    /// To an endpoint of the backend at a place in the route.
    Forward(SocketAddr, usize),
    Redirect(http::StatusCode, String),
    /// The answer to a browser that asks what another origin may do, with
    /// the headers that say so.
    Preflight(Vec<(HeaderName, HeaderValue)>),
    Fail(u16),
}

impl Gateway {
    pub fn new(
        table: Arc<ArcSwap<RoutingTable>>,
        listeners: HashMap<u16, Listener>,
        lifecycle: Arc<Lifecycle>,
        timeouts: Timeouts,
        limits: Limits,
        access: Arc<AccessLog>,
    ) -> Self {
        Self { table, listeners, lifecycle, timeouts, limits, access, mirrors: Mirrors::new() }
    }

    /// The gateway for one more runtime: it keeps its own connections to
    /// mirrors.
    pub fn for_runtime(&self) -> Self {
        Self { mirrors: Mirrors::new(), ..self.clone() }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Seconds a client connection may stay open with no request on it.
    pub fn idle_seconds(&self) -> u64 {
        self.timeouts.idle_seconds
    }

    fn listener(&self, session: &Session) -> Option<Listener> {
        let bind_port = session.server_addr()?.as_inet()?.port();
        self.listeners.get(&bind_port).copied()
    }

    /// The status for a request whose head shows that it is over a limit.
    fn over_limit(&self, session: &Session) -> Option<u16> {
        // An HTTP/2 connection refuses a larger head by itself.
        if let (Some(most), ServerSession::H1(http1)) = (self.limits.request_header, session.as_downstream())
            && http1.get_headers_raw_bytes().len() > most as usize
        {
            return Some(431);
        }
        let most = self.limits.request_body?;
        let length: u64 = session.req_header().headers.get(CONTENT_LENGTH)?.to_str().ok()?.parse().ok()?;
        (length > most).then_some(413)
    }

    fn route(&self, session: &Session, ctx: &mut Ctx) -> Outcome {
        let Some(listener) = self.listener(session) else { return Outcome::Fail(404) };
        let table = self.table.load();
        let req = session.req_header();
        let host = req.uri.host().or_else(|| req.headers.get(HOST)?.to_str().ok()).unwrap_or_default();
        if listener.tls
            && let Some(name) = server_name(session)
            && table.misdirected(listener.gateway_port, name, host)
        {
            return Outcome::Fail(421);
        }
        let (path, query) = (req.uri.path(), req.uri.query());
        let view = RequestView { host, method: &req.method, path, query, headers: &req.headers };
        let Some(found) = table.find(listener.gateway_port, &view) else { return Outcome::Fail(404) };
        let route = found.route;
        ctx.route = Some(route.clone());
        ctx.deadline = route.timeouts().request.map(|limit| Instant::now() + limit);

        ctx.matcher = found.matcher;
        if let (Some(cors), Some(origin)) = (route.cors(), req.headers.get(ORIGIN)) {
            let allowed = cors.allows(origin);
            if let (&Method::OPTIONS, Some(method)) = (&req.method, req.headers.get(ACCESS_CONTROL_REQUEST_METHOD)) {
                // The backend does not see a preflight. One from an origin
                // that is not allowed gets an answer that allows nothing.
                let asked = req.headers.get(ACCESS_CONTROL_REQUEST_HEADERS);
                return Outcome::Preflight(if allowed { cors.preflight(origin, method, asked) } else { Vec::new() });
            }
            ctx.origin = allowed.then(|| origin.clone());
        }
        if let Some(redirect) = route.redirect() {
            let matched = route.matched(found.matcher).map(|matched| &matched.path);
            return Outcome::Redirect(redirect.status, location(redirect, listener, host, matched, req));
        }
        match route.pick() {
            Pick::Endpoint(addr, backend) => Outcome::Forward(addr, backend),
            Pick::NoEndpoints => Outcome::Fail(503),
            Pick::NoBackend => Outcome::Fail(500),
        }
    }

    fn mirror_waits(&self) -> Waits {
        Waits { connect: self.timeouts.backend_connect, silence: self.timeouts.backend }
    }

    /// Starts the copies of a request for the mirrors of its route. A copy
    /// has the route's header changes and rewrite, and none of a backend's.
    fn mirror(&self, session: &mut Session, ctx: &mut Ctx) -> Result<()> {
        let Some(route) = ctx.route.as_ref().filter(|route| route.has_mirrors()) else { return Ok(()) };
        // The data of a WebSocket is no request to copy.
        if session.is_upgrade_req() {
            return Ok(());
        }
        let to = route.mirrors();
        if to.is_empty() {
            return Ok(());
        }
        let asked = session.req_header();
        let mut head = asked.clone();
        change_request(route.request_headers(), &mut head)?;
        rewrite(route, None, ctx.matcher, asked, &mut head)?;
        let mirrored = Mirrored::new(head, to);
        if session.is_body_empty() {
            self.mirrors.send(mirrored, self.mirror_waits());
        } else {
            // The body goes along as it arrives.
            ctx.mirrored = Some(Box::new(mirrored));
        }
        Ok(())
    }

    /// Whether the route lets this request try a backend again. A request
    /// whose body is too large to send twice, or whose answer has started,
    /// cannot.
    fn may_retry(session: &Session, ctx: &Ctx) -> bool {
        ctx.route.as_ref().and_then(|route| route.retry()).is_some_and(|retry| retry.allows_another(ctx.tries))
            && !session.as_ref().retry_buffer_truncated()
            && session.response_written().is_none()
    }
}

/// The name the client asked for in the TLS handshake of its connection.
fn server_name(session: &Session) -> Option<&str> {
    let tls = session.as_downstream().digest()?.ssl_digest.as_ref()?;
    tls.extension.get::<ServerName>().map(|name| name.0.as_str())
}

/// The sooner of two limits. `None` is no limit.
fn sooner(a: Option<Duration>, b: Option<Duration>) -> Option<Duration> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Between half of `wait` and all of it, so that the new tries of many
/// requests do not arrive together.
fn spread(wait: Duration) -> Duration {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.subsec_nanos());
    wait / 2 + (wait / 2).mul_f64(f64::from(nanos % 1000) / 1000.0)
}

fn status(code: u16, why: &'static str) -> Box<Error> {
    Error::explain(ErrorType::HTTPStatus(code), why)
}

/// The status for a request that failed, or 0 when the client is gone.
fn error_status(error: &Error) -> u16 {
    use ErrorType::{ConnectTimedout, ConnectionClosed, ReadError, ReadTimedout, WriteError};
    use ErrorType::{HTTPStatus, TLSHandshakeTimedout, WriteTimedout};
    match (error.esource(), error.etype()) {
        (_, HTTPStatus(code)) => *code,
        (ErrorSource::Upstream, ConnectTimedout | TLSHandshakeTimedout | ReadTimedout | WriteTimedout) => 504,
        (ErrorSource::Upstream, _) => 502,
        (ErrorSource::Downstream, ReadTimedout) => 408,
        (ErrorSource::Downstream, WriteError | ReadError | ConnectionClosed | WriteTimedout) => 0,
        (ErrorSource::Downstream, _) => 400,
        (ErrorSource::Internal | ErrorSource::Unset, _) => 500,
    }
}

fn location(
    redirect: &Redirect,
    listener: Listener,
    host: &str,
    matched: Option<&PathMatch>,
    req: &RequestHeader,
) -> String {
    let scheme = if listener.tls { "https" } else { "http" };
    let path_and_query = match (&redirect.path, matched) {
        (Some(new_path), Some(matched)) => target(new_path, matched, req),
        _ => req.uri.path_and_query().map_or("/", |p| p.as_str()).to_string(),
    };
    redirect.location(scheme, host, listener.gateway_port, &path_and_query)
}

/// The path and query of a request after `new_path`. The query stays.
fn target(new_path: &PathModifier, matched: &PathMatch, req: &RequestHeader) -> String {
    let path = new_path.apply(matched, req.uri.path());
    match req.uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    }
}

/// Gives `request` the host and the path that the route's rewrite names, or
/// the rewrite of its backend at `place`. `asked` is the request as the
/// client sent it.
fn rewrite(
    route: &CompiledRoute,
    place: Option<usize>,
    matcher: usize,
    asked: &RequestHeader,
    request: &mut RequestHeader,
) -> Result<()> {
    let (host, new_path) = route.rewrite(place);
    if let Some(host) = host {
        request.insert_header(HOST, host)?;
    }
    if let (Some(new_path), Some(matched)) = (new_path, route.matched(matcher)) {
        let target = target(new_path, &matched.path, asked);
        let no_path = |_| status(500, "the route's new path is no path");
        // The host of an HTTP/2 request is in its address: it stays.
        let mut parts = request.uri.clone().into_parts();
        parts.path_and_query = Some(target.parse().map_err(no_path)?);
        request.set_uri(Uri::from_parts(parts).or_else(|_| target.parse()).map_err(no_path)?);
    }
    Ok(())
}

/// Makes an answer say what the route's CORS policy says to the origin of
/// its request, if that origin is allowed. The policy stands in place of
/// CORS headers the answer has.
fn answer_cors(cors: &CorsPolicy, origin: Option<&HeaderValue>, response: &mut ResponseHeader) -> Result<()> {
    for name in CORS_HEADERS {
        response.remove_header(&name);
    }
    if let Some(origin) = origin {
        for (name, value) in cors.answer(origin, response.headers.keys()) {
            response.insert_header(name, value)?;
        }
    }
    // The answer is another one for another origin: a cache has to know.
    response.append_header(VARY, "origin")?;
    Ok(())
}

fn change_request(changes: &HeaderModifier, request: &mut RequestHeader) -> Result<()> {
    for (name, value) in &changes.set {
        request.insert_header(name.clone(), value.clone())?;
    }
    for (name, value) in &changes.add {
        request.append_header(name.clone(), value.clone())?;
    }
    for name in &changes.remove {
        request.remove_header(name);
    }
    Ok(())
}

fn change_response(changes: &HeaderModifier, response: &mut ResponseHeader) -> Result<()> {
    for (name, value) in &changes.set {
        response.insert_header(name.clone(), value.clone())?;
    }
    for (name, value) in &changes.add {
        response.append_header(name.clone(), value.clone())?;
    }
    for name in &changes.remove {
        response.remove_header(name);
    }
    Ok(())
}

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = Ctx;

    fn new_ctx(&self) -> Ctx {
        Ctx {
            route: None,
            upstream: None,
            backend: None,
            matcher: 0,
            deadline: None,
            try_deadline: None,
            tries: 0,
            tried: Vec::new(),
            answer_dropped: false,
            body_left: None,
            origin: None,
            mirrored: None,
            _in_flight: self.lifecycle.track(),
        }
    }

    async fn request_filter(&self, session: &mut Session, ctx: &mut Ctx) -> Result<bool> {
        session.set_read_timeout(self.timeouts.client);
        session.set_write_timeout(self.timeouts.client);
        if self.lifecycle.is_draining() {
            // Asks an HTTP/1 client to open its next connection elsewhere.
            session.set_keepalive(None);
        } else if session.get_keepalive().is_some() {
            // Pingora keeps an HTTP/1 connection without a limit by default.
            // A client that asked to close keeps that.
            session.set_keepalive(Some(self.timeouts.idle_seconds));
        }
        if let Some(status) = self.over_limit(session) {
            // What the client still sends is not read.
            session.set_keepalive(None);
            session.respond_error(status).await?;
            return Ok(true);
        }
        // The data of a WebSocket is no request body.
        ctx.body_left = self.limits.request_body.filter(|_| !session.is_upgrade_req());
        match self.route(session, ctx) {
            Outcome::Forward(addr, backend) => {
                ctx.upstream = Some(addr);
                ctx.backend = Some(backend);
                self.mirror(session, ctx)?;
                Ok(false)
            }
            Outcome::Preflight(headers) => {
                let mut response = ResponseHeader::build(204, Some(headers.len()))?;
                for (name, value) in headers {
                    response.insert_header(name, value)?;
                }
                session.write_response_header(Box::new(response), true).await?;
                Ok(true)
            }
            Outcome::Redirect(status, location) => {
                let mut response = ResponseHeader::build(status, Some(2))?;
                response.insert_header(LOCATION, location)?;
                response.insert_header(CONTENT_LENGTH, 0)?;
                // A browser checks a redirect like any answer before it follows it.
                if let Some(cors) = ctx.route.as_ref().and_then(|route| route.cors()) {
                    answer_cors(cors, ctx.origin.as_ref(), &mut response)?;
                }
                session.write_response_header(Box::new(response), true).await?;
                Ok(true)
            }
            Outcome::Fail(status) => {
                session.respond_error(status).await?;
                Ok(true)
            }
        }
    }

    /// Counts a body whose length the head did not give.
    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Ctx,
    ) -> Result<()> {
        if let Some(left) = &mut ctx.body_left {
            let part = body.as_ref().map_or(0, |part| part.len() as u64);
            *left =
                left.checked_sub(part).ok_or_else(|| status(413, "the request body is over the Gateway's limit"))?;
        }
        if let Some(mut mirrored) = ctx.mirrored.take() {
            let fits = body.as_ref().is_none_or(|part| mirrored.push(part));
            if fits && end_of_stream {
                self.mirrors.send(*mirrored, self.mirror_waits());
            } else if fits {
                ctx.mirrored = Some(mirrored);
            }
        }
        Ok(())
    }

    /// Runs once for every try at a backend.
    async fn upstream_peer(&self, session: &mut Session, ctx: &mut Ctx) -> Result<Box<HttpPeer>> {
        let internal = || Error::explain(ErrorType::InternalError, "no upstream chosen");
        let route = ctx.route.clone().ok_or_else(internal)?;
        let mut addr = ctx.upstream.ok_or_else(internal)?;
        let left = |deadline: Option<Instant>| deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if ctx.tries > 0 {
            ctx.tried.push(addr);
            // The body so far passes the body filter again on a new try.
            ctx.body_left = self.limits.request_body.filter(|_| !session.is_upgrade_req());
            if let Some(mirrored) = &mut ctx.mirrored {
                mirrored.restart();
            }
            if let Some(retry) = route.retry() {
                let wait = spread(retry.wait(u32::try_from(ctx.tries).unwrap_or(u32::MAX)));
                tokio::time::sleep(left(ctx.deadline).map_or(wait, |left| wait.min(left))).await;
            }
            let backend;
            (addr, backend) = match route.pick_another(&ctx.tried) {
                Pick::Endpoint(addr, backend) => (addr, backend),
                Pick::NoEndpoints => return Err(status(503, "no endpoint for a new try")),
                Pick::NoBackend => return Err(status(500, "no backend for a new try")),
            };
            ctx.upstream = Some(addr);
            ctx.backend = Some(backend);
        }
        let left = left(ctx.deadline);
        if left.is_some_and(|left| left.is_zero()) {
            return Err(status(504, "the route's request timeout ended"));
        }
        // What this try may take: the rest of the request's time, and no
        // more than the route gives one try.
        let limit = sooner(left, route.timeouts().backend_request);
        ctx.try_deadline = limit.map(|limit| Instant::now() + limit);
        ctx.tries += 1;

        let mut peer = HttpPeer::new(addr, false, String::new());
        let protocol = ctx.backend.and_then(|place| route.backend(place)).map(|backend| backend.protocol);
        if protocol == Some(BackendProtocol::H2c) {
            // Without TLS nothing is agreed on: HTTP/2 is all that is offered.
            peer.options.set_http_version(2, 2);
        }
        let connect = sooner(self.timeouts.backend_connect, limit);
        let wait = sooner(self.timeouts.backend, limit);
        peer.options.connection_timeout = connect;
        peer.options.total_connection_timeout = connect;
        peer.options.read_timeout = wait;
        peer.options.write_timeout = wait;
        Ok(Box::new(peer))
    }

    fn fail_to_connect(&self, session: &mut Session, _peer: &HttpPeer, ctx: &mut Ctx, mut e: Box<Error>) -> Box<Error> {
        // Nothing reached the backend, so any request can go again.
        if Self::may_retry(session, ctx) {
            e.set_retry(true);
        }
        e
    }

    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: Box<Error>,
        ctx: &mut Ctx,
        client_reused: bool,
    ) -> Box<Error> {
        let mut e = e.more_context(format!("Peer: {peer}"));
        let answer_dropped = std::mem::take(&mut ctx.answer_dropped);
        let idempotent = session.req_header().method.is_idempotent();
        // A request that may have reached the backend goes again only when
        // doing it twice is harmless, or the backend answered with a status
        // the route names.
        let again = answer_dropped || (idempotent && *e.esource() == ErrorSource::Upstream);
        if again && Self::may_retry(session, ctx) {
            e.set_retry(true);
        } else if !idempotent || session.as_ref().retry_buffer_truncated() {
            e.set_retry(false);
        } else {
            // Pingora's own rule: a kept connection the backend had closed.
            e.retry.decide_reuse(client_reused);
        }
        e
    }

    async fn upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Ctx,
    ) -> Result<()> {
        let code = upstream_response.status.as_u16();
        let listed =
            ctx.route.as_ref().and_then(|route| route.retry()).is_some_and(|retry| retry.codes.contains(&code));
        if listed && Self::may_retry(session, ctx) {
            ctx.answer_dropped = true;
            return Err(status(code, "the backend answered with a status the route tries again"));
        }
        let Some(route) = &ctx.route else { return Ok(()) };
        change_response(route.response_headers(), upstream_response)?;
        if let Some(backend) = ctx.backend.and_then(|place| route.backend(place)) {
            change_response(&backend.response_headers, upstream_response)?;
        }
        if let Some(cors) = route.cors() {
            answer_cors(cors, ctx.origin.as_ref(), upstream_response)?;
        }
        Ok(())
    }

    fn upstream_response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Ctx,
    ) -> Result<Option<Duration>> {
        if !end_of_stream && ctx.try_deadline.is_some_and(|at| Instant::now() >= at) {
            let mut e = Error::explain(ErrorType::ReadTimedout, "the route's timeout ended before the answer did");
            e.esource = ErrorSource::Upstream;
            return Err(e);
        }
        Ok(None)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Ctx,
    ) -> Result<()> {
        let Some(route) = &ctx.route else { return Ok(()) };
        change_request(route.request_headers(), upstream_request)?;
        if let Some(backend) = ctx.backend.and_then(|place| route.backend(place)) {
            change_request(&backend.request_headers, upstream_request)?;
        }
        rewrite(route, ctx.backend, ctx.matcher, session.req_header(), upstream_request)
    }

    async fn fail_to_proxy(&self, session: &mut Session, error: &Error, _ctx: &mut Ctx) -> FailToProxy {
        let code = error_status(error);
        if code > 0
            && let Err(error) = session.respond_error(code).await
        {
            tracing::debug!(%error, "could not send the error response");
        }
        FailToProxy { error_code: code, can_reuse_downstream: false }
    }

    async fn logging(&self, session: &mut Session, error: Option<&Error>, ctx: &mut Ctx) {
        if !self.access.enabled() {
            return;
        }
        let req = session.req_header();
        self.access.record(&Entry {
            at: SystemTime::now(),
            method: &req.method,
            path: req.uri.path(),
            status: session.response_written().map_or(0, |r| r.status.as_u16()),
            route: ctx.route.as_deref().map_or("", CompiledRoute::name),
            upstream: ctx.upstream,
            tries: ctx.tries,
            error: error.map(|error| error as &dyn std::fmt::Display),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(source: ErrorSource, kind: ErrorType) -> u16 {
        let mut error = Error::new(kind);
        error.esource = source;
        error_status(&error)
    }

    #[test]
    fn the_sooner_limit_wins_and_waits_are_spread() {
        let (one, two) = (Some(Duration::from_secs(1)), Some(Duration::from_secs(2)));
        assert_eq!(sooner(one, two), one);
        assert_eq!(sooner(None, two), two);
        assert_eq!(sooner(one, None), one);
        assert_eq!(sooner(None, None), None);
        let wait = Duration::from_millis(100);
        for _ in 0..50 {
            assert!((wait / 2..=wait).contains(&spread(wait)));
        }
    }

    #[test]
    fn a_timeout_has_its_own_status() {
        assert_eq!(failed(ErrorSource::Upstream, ErrorType::ReadTimedout), 504);
        assert_eq!(failed(ErrorSource::Upstream, ErrorType::ConnectTimedout), 504);
        assert_eq!(failed(ErrorSource::Upstream, ErrorType::ConnectRefused), 502);
        assert_eq!(failed(ErrorSource::Downstream, ErrorType::ReadTimedout), 408);
        assert_eq!(failed(ErrorSource::Downstream, ErrorType::ConnectionClosed), 0);
        assert_eq!(failed(ErrorSource::Downstream, ErrorType::InvalidHTTPHeader), 400);
        assert_eq!(failed(ErrorSource::Internal, ErrorType::InternalError), 500);
        assert_eq!(failed(ErrorSource::Upstream, ErrorType::HTTPStatus(503)), 503);
    }
}
