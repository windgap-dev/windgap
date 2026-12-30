use std::borrow::Cow;
use std::cmp::Reverse;

/// A Gateway API hostname: exact, or a wildcard that covers subdomains.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    Exact(String),
    /// Holds the suffix including the leading dot: `.example.com`.
    Wildcard(String),
    Any,
}

impl HostPattern {
    pub fn parse(hostname: &str) -> Self {
        let hostname = hostname.to_ascii_lowercase();
        match hostname.strip_prefix('*') {
            Some(suffix) if suffix.starts_with('.') => Self::Wildcard(suffix.to_string()),
            _ => Self::Exact(hostname),
        }
    }

    /// `host` must be lowercase and without a port, see [`normalize_host`].
    pub fn matches(&self, host: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(h) => h == host,
            Self::Wildcard(suffix) => host.len() > suffix.len() && host.ends_with(suffix.as_str()),
        }
    }

    /// Lower sorts first: exact, then the longest wildcard, then any.
    pub fn precedence(&self) -> (u8, Reverse<usize>) {
        match self {
            Self::Exact(h) => (0u8, Reverse(h.len())),
            Self::Wildcard(s) => (1, Reverse(s.len())),
            Self::Any => (2, Reverse(0)),
        }
    }
}

/// Lowercases the host and drops the port.
pub fn normalize_host(host: &str) -> Cow<'_, str> {
    let without_port = if host.starts_with('[') {
        host.split_once(']').map_or(host, |(addr, _)| &addr[1..])
    } else {
        host.rsplit_once(':').map_or(host, |(name, _)| name)
    };
    // Most clients send it in lowercase: nothing to copy then.
    if without_port.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(without_port.to_ascii_lowercase())
    } else {
        Cow::Borrowed(without_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_covers_subdomains_and_not_the_domain_itself() {
        let wildcard = HostPattern::parse("*.Example.com");
        assert_eq!(wildcard, HostPattern::Wildcard(".example.com".into()));
        assert!(wildcard.matches("a.example.com"));
        assert!(wildcard.matches("a.b.example.com"));
        assert!(!wildcard.matches("example.com"));
        assert!(!wildcard.matches("badexample.com"));

        let exact = HostPattern::parse("Example.com");
        assert!(exact.matches("example.com"));
        assert!(!exact.matches("a.example.com"));
        // A star anywhere else is not a wildcard.
        assert_eq!(HostPattern::parse("*example.com"), HostPattern::Exact("*example.com".into()));
        assert!(HostPattern::Any.matches("anything"));
    }

    #[test]
    fn the_most_specific_pattern_sorts_first() {
        let mut patterns =
            ["*.com", "a.example.com", "*.example.com"].map(HostPattern::parse).into_iter().chain([HostPattern::Any]);
        let mut sorted: Vec<HostPattern> = patterns.by_ref().collect();
        sorted.reverse();
        sorted.sort_by_key(HostPattern::precedence);
        let wildcard = |suffix: &str| HostPattern::Wildcard(suffix.into());
        assert_eq!(
            sorted,
            [HostPattern::Exact("a.example.com".into()), wildcard(".example.com"), wildcard(".com"), HostPattern::Any]
        );
    }

    #[test]
    fn a_host_is_compared_without_its_port_and_case() {
        assert_eq!(normalize_host("Example.COM"), "example.com");
        assert_eq!(normalize_host("example.com:8080"), "example.com");
        assert_eq!(normalize_host("[::1]:8080"), "::1");
        assert_eq!(normalize_host("[2001:DB8::1]"), "2001:db8::1");
        assert_eq!(normalize_host(""), "");
        assert!(matches!(normalize_host("example.com:8080"), Cow::Borrowed(_)));
    }
}
