//! Cross-origin requests: which origins may read an answer, and the headers
//! that tell a browser so.

use http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
};
use http::{HeaderName, HeaderValue};

/// The headers a CORS answer is made of.
pub const CORS_HEADERS: [HeaderName; 6] = [
    ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_ALLOW_CREDENTIALS,
    ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_HEADERS,
    ACCESS_CONTROL_EXPOSE_HEADERS,
    ACCESS_CONTROL_MAX_AGE,
];

/// The CORS filter of a route rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Cors {
    /// `*` for every origin, or `scheme://host[:port]`, where the host may
    /// be `*` or start with `*.`.
    pub allow_origins: Vec<String>,
    pub allow_credentials: bool,
    /// Methods, or `*` for every one.
    pub allow_methods: Vec<String>,
    /// Request header names, or `*` for every one.
    pub allow_headers: Vec<String>,
    /// Response header names, or `*` for every one.
    pub expose_headers: Vec<String>,
    /// Seconds a browser may keep the answer to a preflight.
    pub max_age: u32,
}

/// A [`Cors`] made ready to answer requests.
#[derive(Debug)]
pub struct CorsPolicy {
    origins: Vec<Origin>,
    credentials: bool,
    methods: Names,
    headers: Names,
    exposed: Names,
    max_age: HeaderValue,
}

/// A list of a filter: nothing, everything, or names in a header's value.
#[derive(Debug)]
enum Names {
    None,
    Any,
    Listed(HeaderValue),
}

impl Names {
    fn new(names: &[String]) -> Self {
        if names.iter().any(|name| name == "*") {
            return Self::Any;
        }
        match HeaderValue::from_str(&names.join(", ")) {
            Ok(listed) if !names.is_empty() => Self::Listed(listed),
            _ => Self::None,
        }
    }

    /// The value for a browser that asked for `asked`. Where everything is
    /// allowed, it gets back what it asked for.
    fn answer(&self, asked: Option<&HeaderValue>) -> Option<HeaderValue> {
        match self {
            Self::None => None,
            Self::Any => asked.cloned(),
            Self::Listed(listed) => asked.map(|_| listed.clone()),
        }
    }
}

/// An origin, or a pattern for origins.
#[derive(Debug, PartialEq, Eq)]
enum Origin {
    Any,
    At { scheme: String, host: Host, port: u16 },
}

#[derive(Debug, PartialEq, Eq)]
enum Host {
    Any,
    Exact(String),
    /// Every host that ends with this, which starts with a dot.
    Under(String),
}

/// The parts of `scheme://host[:port]`, in lower case. A scheme's own port
/// stands in for a port that is not written.
fn parts(origin: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = origin.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let (host, port) = match rest.rsplit_once(':') {
        // A colon inside the brackets of an IPv6 address is no port.
        Some((host, port)) if !port.ends_with(']') => (host, port.parse().ok()?),
        _ => (rest, if scheme == "https" { 443 } else { 80 }),
    };
    (!host.is_empty()).then(|| (scheme, host.to_ascii_lowercase(), port))
}

impl Origin {
    fn new(pattern: &str) -> Option<Self> {
        if pattern == "*" {
            return Some(Self::Any);
        }
        let (scheme, host, port) = parts(pattern)?;
        let host = match host.strip_prefix('*') {
            Some("") => Host::Any,
            Some(under) => Host::Under(under.to_string()),
            None => Host::Exact(host),
        };
        Some(Self::At { scheme, host, port })
    }

    fn matches(&self, origin: &str) -> bool {
        let Self::At { scheme, host, port } = self else { return true };
        let Some((its_scheme, its_host, its_port)) = parts(origin) else { return false };
        *scheme == its_scheme
            && *port == its_port
            && match host {
                Host::Any => true,
                Host::Exact(host) => *host == its_host,
                Host::Under(under) => its_host.len() > under.len() && its_host.ends_with(under.as_str()),
            }
    }
}

impl CorsPolicy {
    pub fn new(cors: &Cors) -> Self {
        Self {
            // A pattern that does not parse allows nothing.
            origins: cors.allow_origins.iter().filter_map(|pattern| Origin::new(pattern)).collect(),
            credentials: cors.allow_credentials,
            methods: Names::new(&cors.allow_methods),
            headers: Names::new(&cors.allow_headers),
            exposed: Names::new(&cors.expose_headers),
            max_age: HeaderValue::from(cors.max_age),
        }
    }

    /// Whether a page from `origin` may read the answers of this route.
    pub fn allows(&self, origin: &HeaderValue) -> bool {
        origin.to_str().is_ok_and(|origin| self.origins.iter().any(|allowed| allowed.matches(origin)))
    }

    /// The headers that every answer to an allowed origin gets.
    fn shared(&self, origin: &HeaderValue) -> Vec<(HeaderName, HeaderValue)> {
        // The origin itself and not `*`: that is right with credentials too.
        let mut headers = vec![(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone())];
        if self.credentials {
            headers.push((ACCESS_CONTROL_ALLOW_CREDENTIALS, HeaderValue::from_static("true")));
        }
        headers
    }

    /// The headers of the answer to a preflight from an allowed origin, which
    /// asks for a method and maybe for headers.
    pub fn preflight(
        &self,
        origin: &HeaderValue,
        method: &HeaderValue,
        headers: Option<&HeaderValue>,
    ) -> Vec<(HeaderName, HeaderValue)> {
        let mut answer = self.shared(origin);
        answer.extend(self.methods.answer(Some(method)).map(|value| (ACCESS_CONTROL_ALLOW_METHODS, value)));
        answer.extend(self.headers.answer(headers).map(|value| (ACCESS_CONTROL_ALLOW_HEADERS, value)));
        let exposed = match &self.exposed {
            Names::Listed(listed) => Some(listed.clone()),
            Names::Any if !self.credentials => Some(HeaderValue::from_static("*")),
            _ => None,
        };
        answer.extend(exposed.map(|value| (ACCESS_CONTROL_EXPOSE_HEADERS, value)));
        answer.push((ACCESS_CONTROL_MAX_AGE, self.max_age.clone()));
        answer
    }

    /// The headers to set on a backend's answer to an allowed origin. `names`
    /// are the names of the answer's own headers.
    pub fn answer<'a>(
        &self,
        origin: &HeaderValue,
        names: impl Iterator<Item = &'a HeaderName>,
    ) -> Vec<(HeaderName, HeaderValue)> {
        let mut answer = self.shared(origin);
        let exposed = match &self.exposed {
            Names::None => None,
            Names::Listed(listed) => Some(listed.clone()),
            Names::Any if !self.credentials => Some(HeaderValue::from_static("*")),
            // With credentials a browser takes no `*`: the names themselves.
            Names::Any => {
                let names: Vec<&str> = names.map(HeaderName::as_str).collect();
                HeaderValue::from_str(&names.join(", ")).ok().filter(|_| !names.is_empty())
            }
        };
        answer.extend(exposed.map(|value| (ACCESS_CONTROL_EXPOSE_HEADERS, value)));
        answer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &'static str) -> HeaderValue {
        HeaderValue::from_static(text)
    }

    fn policy(cors: Cors) -> CorsPolicy {
        CorsPolicy::new(&cors)
    }

    fn origins(allowed: &[&str]) -> CorsPolicy {
        policy(Cors { allow_origins: allowed.iter().map(|origin| origin.to_string()).collect(), ..Cors::default() })
    }

    fn get<'a>(headers: &'a [(HeaderName, HeaderValue)], name: &str) -> Option<&'a str> {
        headers.iter().find(|(header, _)| header == name).and_then(|(_, value)| value.to_str().ok())
    }

    #[test]
    fn an_origin_is_allowed_by_its_scheme_host_and_port() {
        let listed = origins(&["https://www.foo.com", "https://*.bar.com", "http://*:8080"]);
        for allowed in [
            "https://www.foo.com",
            "https://WWW.foo.com",
            // The port of the scheme is the same origin.
            "https://www.foo.com:443",
            "https://www.bar.com",
            "https://a.b.bar.com",
            "http://anything.test:8080",
        ] {
            assert!(listed.allows(&value(allowed)), "{allowed}");
        }
        for refused in [
            "http://www.foo.com",
            "https://www.foo.com:8443",
            "https://foo.com",
            // A wildcard stands for at least one label.
            "https://bar.com",
            "https://notbar.com",
            "https://www.bar.com.evil.test",
            "http://anything.test",
            "null",
            "",
        ] {
            assert!(!listed.allows(&value(refused)), "{refused}");
        }
        assert!(!origins(&[]).allows(&value("https://www.foo.com")));
        let any = origins(&["*"]);
        assert!(any.allows(&value("https://foobar.com:12345")) && any.allows(&value("null")));
    }

    #[test]
    fn a_preflight_is_told_what_the_filter_allows() {
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let listed = policy(Cors {
            allow_origins: names(&["https://www.foo.com"]),
            allow_credentials: true,
            allow_methods: names(&["GET", "OPTIONS"]),
            allow_headers: names(&["x-header-1", "x-header-2"]),
            expose_headers: names(&["x-header-3", "x-header-4"]),
            max_age: 3600,
        });
        let origin = value("https://www.foo.com");
        let answer = listed.preflight(&origin, &value("GET"), Some(&value("x-header-1")));
        assert_eq!(get(&answer, "access-control-allow-origin"), Some("https://www.foo.com"));
        assert_eq!(get(&answer, "access-control-allow-credentials"), Some("true"));
        assert_eq!(get(&answer, "access-control-allow-methods"), Some("GET, OPTIONS"));
        assert_eq!(get(&answer, "access-control-allow-headers"), Some("x-header-1, x-header-2"));
        assert_eq!(get(&answer, "access-control-expose-headers"), Some("x-header-3, x-header-4"));
        assert_eq!(get(&answer, "access-control-max-age"), Some("3600"));
        // Headers that were not asked for are not named.
        let answer = listed.preflight(&origin, &value("GET"), None);
        assert_eq!(get(&answer, "access-control-allow-headers"), None);

        // Where everything is allowed, the browser gets back what it asked for.
        let any = policy(Cors {
            allow_origins: names(&["*"]),
            allow_methods: names(&["*"]),
            allow_headers: names(&["*"]),
            max_age: 5,
            ..Cors::default()
        });
        let origin = value("https://other.test");
        let answer = any.preflight(&origin, &value("PUT"), Some(&value("x-a, x-b")));
        assert_eq!(get(&answer, "access-control-allow-origin"), Some("https://other.test"));
        assert_eq!(get(&answer, "access-control-allow-credentials"), None);
        assert_eq!(get(&answer, "access-control-allow-methods"), Some("PUT"));
        assert_eq!(get(&answer, "access-control-allow-headers"), Some("x-a, x-b"));
        assert_eq!(get(&answer, "access-control-expose-headers"), None);

        // A filter that lists nothing names nothing.
        let bare = origins(&["*"]).preflight(&origin, &value("PUT"), Some(&value("x-a")));
        assert_eq!(get(&bare, "access-control-allow-methods"), None);
        assert_eq!(get(&bare, "access-control-allow-headers"), None);
    }

    #[test]
    fn an_answer_names_the_origin_and_the_headers_to_show() {
        let own = [HeaderName::from_static("content-type"), HeaderName::from_static("x-trace")];
        let origin = value("https://www.foo.com");
        let exposing = |expose: &[&str], allow_credentials| {
            policy(Cors {
                allow_origins: vec!["*".into()],
                allow_credentials,
                expose_headers: expose.iter().map(|name| name.to_string()).collect(),
                ..Cors::default()
            })
        };
        let answer = exposing(&["x-trace"], true).answer(&origin, own.iter());
        assert_eq!(get(&answer, "access-control-allow-origin"), Some("https://www.foo.com"));
        assert_eq!(get(&answer, "access-control-allow-credentials"), Some("true"));
        assert_eq!(get(&answer, "access-control-expose-headers"), Some("x-trace"));
        // Nothing of a preflight.
        assert_eq!(get(&answer, "access-control-max-age"), None);

        let answer = exposing(&[], false).answer(&origin, own.iter());
        assert_eq!(get(&answer, "access-control-allow-credentials"), None);
        assert_eq!(get(&answer, "access-control-expose-headers"), None);

        assert_eq!(
            get(&exposing(&["*"], false).answer(&origin, own.iter()), "access-control-expose-headers"),
            Some("*")
        );
        // With credentials `*` means nothing to a browser.
        let named = exposing(&["*"], true).answer(&origin, own.iter());
        assert_eq!(get(&named, "access-control-expose-headers"), Some("content-type, x-trace"));
    }
}
