//! Copies of requests for the mirrors of a route.
//!
//! A copy never holds up the request it was made from: it is sent on its
//! own, and what the mirror answers is dropped.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, EXPECT, HOST, TE, TRANSFER_ENCODING, UPGRADE};
use http::{StatusCode, Uri, Version};
use pingora::connectors::http::Connector;
use pingora::http::RequestHeader;
use pingora::upstreams::peer::HttpPeer;
use pingora::{Error, ErrorType, Result};
use tokio::sync::OnceCell;
use windgap_core::BackendProtocol;

/// The largest request body that is copied. A request with a larger one is
/// not mirrored: its copy would have to be kept whole while it is sent.
pub const BODY_MOST: usize = 64 * 1024;
/// Copies that may be on their way at a time, for each runtime. A mirror
/// that falls behind gets fewer copies.
const IN_FLIGHT_MOST: usize = 1024;
/// How much of a mirror's answer is read to keep its connection.
const ANSWER_MOST: usize = 64 * 1024;

/// A request for mirrors, while its body arrives.
pub struct Mirrored {
    head: RequestHeader,
    to: Vec<(SocketAddr, BackendProtocol)>,
    body: Vec<Bytes>,
    size: usize,
}

impl Mirrored {
    pub fn new(head: RequestHeader, to: Vec<(SocketAddr, BackendProtocol)>) -> Self {
        Self { head, to, body: Vec::new(), size: 0 }
    }

    /// Takes a part of the body. False when the body is too large to copy.
    pub fn push(&mut self, part: &Bytes) -> bool {
        self.size += part.len();
        self.body.push(part.clone());
        self.size <= BODY_MOST
    }

    /// Forgets the body taken so far.
    pub fn restart(&mut self) {
        self.body.clear();
        self.size = 0;
    }
}

/// The waits of a copy: the Gateway's for its backends.
#[derive(Clone, Copy)]
pub struct Waits {
    pub connect: Option<Duration>,
    pub silence: Option<Duration>,
}

/// Sends copies to mirrors. One for each runtime: the connections it keeps
/// belong to the runtime that opened them.
pub struct Mirrors {
    /// Made for the first copy: a connector holds the system's root
    /// certificates, and most proxies send no copy.
    connector: OnceCell<Connector>,
    in_flight: AtomicUsize,
}

/// A place among the copies on their way.
struct Place(Arc<Mirrors>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Mirrors {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { connector: OnceCell::new(), in_flight: AtomicUsize::new(0) })
    }

    /// Sends a request to each of its mirrors, without waiting for any.
    pub fn send(self: &Arc<Self>, request: Mirrored, waits: Waits) {
        for (addr, protocol) in request.to {
            if self.in_flight.fetch_add(1, Ordering::Relaxed) >= IN_FLIGHT_MOST {
                self.in_flight.fetch_sub(1, Ordering::Relaxed);
                tracing::debug!(%addr, "a mirror is behind: a request was not copied");
                continue;
            }
            let place = Place(self.clone());
            let (head, body, size) = (request.head.clone(), request.body.clone(), request.size);
            tokio::spawn(async move {
                let head = match for_mirror(head, protocol, size) {
                    Ok(head) => head,
                    Err(error) => return tracing::debug!(%addr, %error, "a request could not be copied"),
                };
                if let Err(error) = place.0.copy(addr, protocol, head, body, waits).await {
                    tracing::debug!(%addr, %error, "a mirror did not take a request");
                }
            });
        }
    }

    async fn copy(
        &self,
        addr: SocketAddr,
        protocol: BackendProtocol,
        head: RequestHeader,
        body: Vec<Bytes>,
        waits: Waits,
    ) -> Result<()> {
        let mut peer = HttpPeer::new(addr, false, String::new());
        peer.options.connection_timeout = waits.connect;
        peer.options.total_connection_timeout = waits.connect;
        peer.options.read_timeout = waits.silence;
        peer.options.write_timeout = waits.silence;
        if protocol == BackendProtocol::H2c {
            peer.options.set_http_version(2, 2);
        }
        // Reading the certificates takes a while: not on a thread that serves requests.
        let made = || async { tokio::task::spawn_blocking(|| Connector::new(None)).await };
        let connector = self.connector.get_or_try_init(made).await;
        let connector = connector.map_err(|_| Error::explain(ErrorType::InternalError, "no connector for copies"))?;
        let (mut session, _) = connector.get_http_session(&peer).await?;
        session.set_read_timeout(waits.silence);
        session.set_write_timeout(waits.silence);
        session.write_request_header(Box::new(head)).await?;
        for part in body {
            session.write_request_body(part, false).await?;
        }
        session.finish_request_body().await?;
        // Only the answer after the informational ones has a body.
        loop {
            session.read_response_header().await?;
            match session.response_header().map(|head| head.status) {
                Some(StatusCode::SWITCHING_PROTOCOLS) | None => return Ok(()),
                Some(status) if status.is_informational() => {}
                Some(_) => break,
            }
        }
        // A connection is kept only when its answer was read to the end.
        let mut read = 0;
        while let Some(part) = session.read_response_body().await? {
            read += part.len();
            if read > ANSWER_MOST {
                return Ok(());
            }
        }
        connector.release_http_session(session, &peer, None).await;
        Ok(())
    }
}

/// A request head as a mirror gets it: without what belongs to the client's
/// connection, and with the body's length, since the body is sent whole.
fn for_mirror(mut head: RequestHeader, protocol: BackendProtocol, size: usize) -> Result<RequestHeader> {
    let invalid = |what| Error::explain(ErrorType::InvalidHTTPHeader, what);
    let had_length = head.headers.contains_key(CONTENT_LENGTH);
    // What `Connection` names is for the client's connection too.
    let named: Vec<String> = head
        .headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    for name in named {
        head.remove_header(name.as_str());
    }
    for name in [CONNECTION, TRANSFER_ENCODING, UPGRADE, TE, EXPECT, CONTENT_LENGTH] {
        head.remove_header(&name);
    }
    head.remove_header("keep-alive");
    head.remove_header("proxy-connection");
    if size > 0 || had_length {
        head.insert_header(CONTENT_LENGTH, size)?;
    }
    let path = head.uri.path_and_query().map_or("/", |path| path.as_str()).to_string();
    let host = head.headers.get(HOST).and_then(|host| host.to_str().ok()).map(str::to_string);
    let host = host.or_else(|| head.uri.authority().map(|authority| authority.to_string()));
    match protocol {
        BackendProtocol::Http1 => {
            head.set_version(Version::HTTP_11);
            head.set_uri(path.parse::<Uri>().map_err(|_| invalid("the copy has no path"))?);
            if let Some(host) = host {
                head.insert_header(HOST, host)?;
            }
        }
        BackendProtocol::H2c => {
            // HTTP/2 has the host in the address.
            let host = host.ok_or_else(|| invalid("the copy has no host"))?;
            let uri = Uri::builder().scheme("http").authority(host).path_and_query(path).build();
            head.set_version(Version::HTTP_2);
            head.set_uri(uri.map_err(|_| invalid("the copy has no address"))?);
            head.remove_header(&HOST);
        }
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(method: &str, uri: &str, headers: &[(&'static str, &'static str)]) -> RequestHeader {
        let mut head = RequestHeader::build(method, uri.as_bytes(), None).unwrap();
        for (name, value) in headers {
            head.insert_header(*name, *value).unwrap();
        }
        head
    }

    fn get<'a>(head: &'a RequestHeader, name: &str) -> Option<&'a str> {
        head.headers.get(name).and_then(|value| value.to_str().ok())
    }

    #[test]
    fn a_copy_has_its_own_framing() {
        let chunked = head(
            "POST",
            "/orders?id=7",
            &[("host", "shop.test"), ("transfer-encoding", "chunked"), ("connection", "keep-alive"), ("x-kept", "yes")],
        );
        let copy = for_mirror(chunked, BackendProtocol::Http1, 11).unwrap();
        assert_eq!(copy.uri.to_string(), "/orders?id=7");
        assert_eq!(copy.version, Version::HTTP_11);
        assert_eq!(get(&copy, "content-length"), Some("11"));
        assert_eq!(get(&copy, "host"), Some("shop.test"));
        assert_eq!(get(&copy, "x-kept"), Some("yes"));
        assert_eq!((get(&copy, "transfer-encoding"), get(&copy, "connection")), (None, None));

        // What `Connection` names stays with the client's connection.
        let named = head("GET", "/", &[("host", "shop.test"), ("connection", "X-Hop, close"), ("x-hop", "private")]);
        let copy = for_mirror(named, BackendProtocol::Http1, 0).unwrap();
        assert_eq!(
            (get(&copy, "x-hop"), get(&copy, "connection"), get(&copy, "host")),
            (None, None, Some("shop.test"))
        );

        // A request without a body gets no length it did not have.
        let bare = for_mirror(head("GET", "/", &[("host", "shop.test")]), BackendProtocol::Http1, 0).unwrap();
        assert_eq!(get(&bare, "content-length"), None);
        let empty = head("POST", "/", &[("host", "shop.test"), ("content-length", "0")]);
        assert_eq!(get(&for_mirror(empty, BackendProtocol::Http1, 0).unwrap(), "content-length"), Some("0"));
    }

    #[test]
    fn a_copy_names_its_host_in_the_way_of_the_mirrors_protocol() {
        // From an HTTP/2 client: the host is in the address.
        let mut from_http2 = head("GET", "/", &[]);
        from_http2.set_uri("https://shop.test/cart".parse().unwrap());
        let copy = for_mirror(from_http2, BackendProtocol::Http1, 0).unwrap();
        assert_eq!((copy.uri.to_string().as_str(), get(&copy, "host")), ("/cart", Some("shop.test")));

        let from_http1 = head("GET", "/cart", &[("host", "shop.test")]);
        let copy = for_mirror(from_http1, BackendProtocol::H2c, 0).unwrap();
        assert_eq!(copy.uri.to_string(), "http://shop.test/cart");
        assert_eq!((copy.version, get(&copy, "host")), (Version::HTTP_2, None));
        assert!(for_mirror(head("GET", "/cart", &[]), BackendProtocol::H2c, 0).is_err());
    }

    #[test]
    fn a_body_over_the_limit_is_not_copied() {
        let mut request = Mirrored::new(head("POST", "/", &[]), vec![]);
        assert!(request.push(&Bytes::from(vec![0; BODY_MOST])));
        assert!(!request.push(&Bytes::from_static(b"x")));
        // A new try sends the body again from its start.
        request.restart();
        assert!(request.push(&Bytes::from(vec![0; BODY_MOST])));
        assert_eq!((request.body.len(), request.size), (1, BODY_MOST));
    }
}
