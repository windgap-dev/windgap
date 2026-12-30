use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderName, HeaderValue, Method, StatusCode};

use crate::host::normalize_host;

/// Everything one Gateway's proxies need to route traffic.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Snapshot {
    pub version: String,
    pub listeners: Vec<Listener>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub name: String,
    /// The port in the Gateway spec.
    pub port: u16,
    /// The hostname the listener serves. `None` means every host. On a TLS
    /// port it decides which listener's certificate a client gets.
    pub hostname: Option<String>,
    /// Set on listeners that terminate TLS.
    pub tls: Option<Tls>,
    /// In precedence order for ties: oldest route first. Shared, so a
    /// snapshot that keeps a route keeps the same allocation.
    pub routes: Vec<Arc<Route>>,
}

/// A certificate chain and its private key, both PEM. Shared, so a copy of
/// a listener does not copy them.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Tls {
    pub certificate: Arc<str>,
    pub private_key: Arc<str>,
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The key must not reach a log.
        f.debug_struct("Tls").field("certificate_bytes", &self.certificate.len()).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub name: String,
    /// Empty means every host. `*.example.com` matches any subdomain.
    pub hostnames: Vec<String>,
    pub matches: Vec<RouteMatch>,
    /// Applied to the request before it goes to a backend.
    pub request_headers: HeaderModifier,
    /// Applied to a backend's response before it goes to the client.
    pub response_headers: HeaderModifier,
    /// When set, the route answers with a redirect and has no backends.
    pub redirect: Option<Redirect>,
    pub backends: Vec<Backend>,
    pub timeouts: Timeouts,
    /// When set, a try at a backend that fails is made again.
    pub retry: Option<Retry>,
}

/// Timeouts of a route. `None` is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Timeouts {
    /// For the whole request, every try included.
    pub request: Option<Duration>,
    /// For one try at a backend.
    pub backend_request: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    /// Response statuses that are tried again.
    pub codes: Vec<u16>,
    /// Tries after the first one.
    pub attempts: u32,
    /// The wait before the first new try.
    pub backoff: Duration,
}

impl Retry {
    /// The most new tries the proxy makes for one request.
    pub const MAX_ATTEMPTS: u32 = 255;
    /// The longest wait, as a multiple of the first.
    const LONGEST: u32 = 10;

    /// Whether a request that made `tries` tries may make one more.
    pub fn allows_another(&self, tries: usize) -> bool {
        // The first try is not a new one.
        tries <= self.attempts.min(Self::MAX_ATTEMPTS) as usize
    }

    /// The wait before new try number `number`, counted from 1: it doubles
    /// each time up to ten times the first.
    pub fn wait(&self, number: u32) -> Duration {
        let doubled = 1u32.checked_shl(number.saturating_sub(1)).unwrap_or(u32::MAX);
        self.backoff.saturating_mul(doubled.min(Self::LONGEST))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteMatch {
    pub path: PathMatch,
    pub method: Option<Method>,
    pub headers: Vec<HeaderMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathMatch {
    Exact(String),
    /// Matches whole path segments: `/a` matches `/a` and `/a/b`, not `/ab`.
    Prefix(String),
    /// A regular expression that has to match the whole path, see [`path_regex`].
    Regex(String),
}

/// The largest compiled form of one expression, in bytes.
const REGEX_SIZE_LIMIT: usize = 256 * 1024;

/// Compiles the expression of a [`PathMatch::Regex`]. The syntax is the one
/// of the `regex` crate: no lookaround and no backreferences, so a match
/// takes time linear in the path.
pub fn path_regex(pattern: &str) -> Result<regex::Regex, String> {
    regex::RegexBuilder::new(&format!("^(?:{pattern})$")).size_limit(REGEX_SIZE_LIMIT).build().map_err(|error| {
        match error {
            regex::Error::CompiledTooBig(_) => "the expression is too large".to_string(),
            // The last line says what is wrong; the others draw the pattern.
            other => other.to_string().lines().last().unwrap_or_default().trim_start_matches("error: ").to_string(),
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderMatch {
    pub name: HeaderName,
    pub value: String,
}

/// Header changes, applied in this order: set, add, remove.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeaderModifier {
    /// Replaces every value of the header.
    pub set: Vec<(HeaderName, HeaderValue)>,
    /// Adds a value and keeps the ones already there.
    pub add: Vec<(HeaderName, HeaderValue)>,
    pub remove: Vec<HeaderName>,
}

impl HeaderModifier {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.add.is_empty() && self.remove.is_empty()
    }
}

/// A redirect answer. Unset parts are taken from the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// `http` or `https`.
    pub scheme: Option<String>,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    pub status: StatusCode,
}

impl Redirect {
    /// The `Location` for a request that arrived with `scheme` and `host` on
    /// the Gateway port `listener_port`. The path and query are kept.
    pub fn location(&self, scheme: &str, host: &str, listener_port: u16, path_and_query: &str) -> String {
        let scheme = self.scheme.as_deref().unwrap_or(scheme);
        let host = self.hostname.clone().unwrap_or_else(|| normalize_host(host).into_owned());
        // Gateway API: without a port, a redirect that names a scheme goes to
        // that scheme's port; any other redirect stays on the listener's port.
        let scheme_port = match self.scheme.as_deref() {
            Some("http") => 80,
            Some("https") => 443,
            _ => listener_port,
        };
        let port = self.port.unwrap_or(scheme_port);
        let host = if host.contains(':') { format!("[{host}]") } else { host };
        let default_port = matches!((scheme, port), ("http", 80) | ("https", 443));
        if default_port {
            format!("{scheme}://{host}{path_and_query}")
        } else {
            format!("{scheme}://{host}:{port}{path_and_query}")
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    pub name: String,
    pub weight: u32,
    /// False when the backendRef could not be resolved.
    pub resolved: bool,
    pub endpoints: Vec<SocketAddr>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redirect(scheme: Option<&str>, hostname: Option<&str>, port: Option<u16>) -> Redirect {
        Redirect {
            scheme: scheme.map(str::to_string),
            hostname: hostname.map(str::to_string),
            port,
            status: StatusCode::FOUND,
        }
    }

    #[test]
    fn redirect_location_follows_the_port_rules() {
        // Hostname only: scheme and port come from the request.
        assert_eq!(
            redirect(None, Some("example.org"), None).location("http", "a.com", 80, "/x?y=1"),
            "http://example.org/x?y=1"
        );
        assert_eq!(
            redirect(None, Some("example.org"), None).location("http", "a.com:8080", 8080, "/"),
            "http://example.org:8080/"
        );
        // A named scheme moves to its own port.
        assert_eq!(redirect(Some("https"), None, None).location("http", "A.com:8080", 8080, "/"), "https://a.com/");
        // An explicit port wins and is left out only when it is the default.
        assert_eq!(redirect(Some("https"), None, Some(8443)).location("http", "a.com", 80, "/"), "https://a.com:8443/");
        assert_eq!(redirect(None, None, Some(80)).location("http", "a.com:81", 81, "/"), "http://a.com/");
        assert_eq!(redirect(None, None, None).location("http", "[::1]:81", 81, "/"), "http://[::1]:81/");
    }

    #[test]
    fn the_wait_between_tries_doubles_up_to_a_limit() {
        let retry = Retry { codes: vec![], attempts: 9, backoff: Duration::from_millis(25) };
        let waits: Vec<u128> = [1, 2, 3, 4, 5, 40].iter().map(|n| retry.wait(*n).as_millis()).collect();
        assert_eq!(waits, [25, 50, 100, 200, 250, 250]);
        let two = Retry { attempts: 2, ..retry.clone() };
        assert_eq!([1, 2, 3].map(|tries| two.allows_another(tries)), [true, true, false]);

        // More than the proxy ever makes, and waits too long to count.
        let endless = Retry { attempts: u32::MAX, backoff: Duration::MAX, ..retry.clone() };
        assert!(endless.allows_another(Retry::MAX_ATTEMPTS as usize));
        assert!(!endless.allows_another(Retry::MAX_ATTEMPTS as usize + 1));
        assert_eq!(endless.wait(u32::MAX), Duration::MAX);
        let at_once = Retry { backoff: Duration::ZERO, ..retry };
        assert_eq!(at_once.wait(3), Duration::ZERO);
    }

    #[test]
    fn tls_debug_hides_the_key() {
        let tls = Tls { certificate: "cert".into(), private_key: "secret-key".into() };
        assert!(!format!("{tls:?}").contains("secret-key"));
    }
}
