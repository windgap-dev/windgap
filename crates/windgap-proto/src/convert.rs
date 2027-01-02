use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use windgap_core as core;

use crate::v1alpha1 as pb;
use crate::v1alpha1::path_match::Kind;
use crate::v1alpha1::path_modifier::To;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConvertError {
    #[error("listener {0:?}: port {1} is out of range")]
    Port(String, u32),
    #[error("route {0:?}: a match has no path")]
    MissingPath(String),
    #[error("route {0:?}: invalid method {1:?}")]
    Method(String, String),
    #[error("route {0:?}: invalid header name {1:?}")]
    HeaderName(String, String),
    #[error("backend {0:?}: invalid endpoint {1}:{2}")]
    Endpoint(String, String, u32),
    #[error("route {0:?}: invalid header value for {1:?}")]
    HeaderValue(String, String),
    #[error("route {0:?}: invalid redirect")]
    Redirect(String),
    #[error("route {0:?}: a path to go to is empty")]
    PathModifier(String),
    #[error("backend {0:?}: unknown protocol {1}")]
    Protocol(String, i32),
    #[error("route {0:?}: invalid retry status")]
    Retry(String),
    #[error("a patch names a listener or a route and holds none")]
    EmptyPatch,
}

/// A message of the config stream: a whole snapshot, or a patch to the one
/// the proxy has.
#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    Whole(core::Snapshot),
    Patch(core::Patch),
}

impl From<&core::Snapshot> for pb::Snapshot {
    fn from(s: &core::Snapshot) -> Self {
        Self {
            version: s.version.clone(),
            listeners: s.listeners.iter().map(pb::Listener::from).collect(),
            patch: None,
        }
    }
}

impl From<&core::Listener> for pb::Listener {
    fn from(l: &core::Listener) -> Self {
        Self {
            name: l.name.clone(),
            port: u32::from(l.port),
            routes: l.routes.iter().map(|route| pb::Route::from(route.as_ref())).collect(),
            hostname: l.hostname.clone().unwrap_or_default(),
            tls: l
                .tls
                .as_ref()
                .map(|t| pb::Tls { certificate: t.certificate.to_string(), private_key: t.private_key.to_string() }),
        }
    }
}

impl From<&core::Patch> for pb::Snapshot {
    fn from(patch: &core::Patch) -> Self {
        let wire = pb::Patch {
            base: patch.base.clone(),
            remove: patch.remove.clone(),
            put: patch
                .put
                .iter()
                .map(|(at, listener)| pb::PlacedListener { at: *at, listener: Some(listener.into()) })
                .collect(),
            routes: patch
                .routes
                .iter()
                .map(|routes| pb::RoutesPatch {
                    listener: routes.listener,
                    remove: routes.remove.clone(),
                    put: routes
                        .put
                        .iter()
                        .map(|(at, route)| pb::PlacedRoute { at: *at, route: Some(route.as_ref().into()) })
                        .collect(),
                })
                .collect(),
        };
        Self { version: patch.version.clone(), listeners: Vec::new(), patch: Some(wire) }
    }
}

fn headers_to_pb(headers: &[(http::HeaderName, http::HeaderValue)]) -> Vec<pb::Header> {
    headers
        .iter()
        // Values come from Kubernetes strings, so they are valid UTF-8.
        .map(|(name, value)| pb::Header {
            name: name.to_string(),
            value: value.to_str().unwrap_or_default().to_string(),
        })
        .collect()
}

/// Zero stands for no limit.
fn millis(duration: Option<Duration>) -> u64 {
    duration.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn duration(millis: u64) -> Option<Duration> {
    (millis > 0).then(|| Duration::from_millis(millis))
}

fn modifier_to_pb(modifier: &core::HeaderModifier) -> Option<pb::HeaderModifier> {
    (!modifier.is_empty()).then(|| pb::HeaderModifier {
        set: headers_to_pb(&modifier.set),
        add: headers_to_pb(&modifier.add),
        remove: modifier.remove.iter().map(ToString::to_string).collect(),
    })
}

fn path_to_pb(path: &core::PathModifier) -> pb::PathModifier {
    let to = match path {
        core::PathModifier::Full(full) => To::Full(full.clone()),
        core::PathModifier::Prefix(prefix) => To::Prefix(prefix.clone()),
    };
    pb::PathModifier { to: Some(to) }
}

fn endpoints_to_pb(endpoints: &[SocketAddr]) -> Vec<pb::Endpoint> {
    endpoints.iter().map(|e| pb::Endpoint { address: e.ip().to_string(), port: u32::from(e.port()) }).collect()
}

fn endpoints_from_pb(backend: &str, wire: Vec<pb::Endpoint>) -> Result<Vec<SocketAddr>, ConvertError> {
    let endpoint = |e: pb::Endpoint| {
        let ip = e.address.parse::<IpAddr>().ok();
        let addr = ip.zip(u16::try_from(e.port).ok()).map(|(ip, port)| SocketAddr::new(ip, port));
        addr.ok_or_else(|| ConvertError::Endpoint(backend.to_string(), e.address, e.port))
    };
    wire.into_iter().map(endpoint).collect()
}

fn protocol_to_pb(protocol: core::BackendProtocol) -> i32 {
    match protocol {
        core::BackendProtocol::Http1 => pb::BackendProtocol::Http1 as i32,
        core::BackendProtocol::H2c => pb::BackendProtocol::H2c as i32,
    }
}

/// A protocol this proxy does not know is one it cannot speak.
fn protocol_from_pb(backend: &str, wire: i32) -> Result<core::BackendProtocol, ConvertError> {
    match pb::BackendProtocol::try_from(wire) {
        Ok(pb::BackendProtocol::Http1) => Ok(core::BackendProtocol::Http1),
        Ok(pb::BackendProtocol::H2c) => Ok(core::BackendProtocol::H2c),
        Err(_) => Err(ConvertError::Protocol(backend.to_string(), wire)),
    }
}

fn rewrite_to_pb(rewrite: &core::Rewrite) -> pb::Rewrite {
    pb::Rewrite { hostname: rewrite.hostname.clone().unwrap_or_default(), path: rewrite.path.as_ref().map(path_to_pb) }
}

fn rewrite_from_pb(route: &str, wire: pb::Rewrite) -> Result<core::Rewrite, ConvertError> {
    Ok(core::Rewrite {
        hostname: Some(wire.hostname).filter(|h| !h.is_empty()),
        path: wire.path.map(|path| path_from_pb(route, path)).transpose()?,
    })
}

fn path_from_pb(route: &str, wire: pb::PathModifier) -> Result<core::PathModifier, ConvertError> {
    match wire.to {
        Some(To::Full(full)) => Ok(core::PathModifier::Full(full)),
        Some(To::Prefix(prefix)) => Ok(core::PathModifier::Prefix(prefix)),
        None => Err(ConvertError::PathModifier(route.to_string())),
    }
}

impl From<&core::Route> for pb::Route {
    fn from(r: &core::Route) -> Self {
        route_to_pb(r)
    }
}

fn route_to_pb(r: &core::Route) -> pb::Route {
    pb::Route {
        request_headers: modifier_to_pb(&r.request_headers),
        response_headers: modifier_to_pb(&r.response_headers),
        redirect: r.redirect.as_ref().map(|redirect| pb::Redirect {
            scheme: redirect.scheme.clone().unwrap_or_default(),
            hostname: redirect.hostname.clone().unwrap_or_default(),
            port: redirect.port.map_or(0, u32::from),
            status: u32::from(redirect.status.as_u16()),
            path: redirect.path.as_ref().map(path_to_pb),
        }),
        rewrite: r.rewrite.as_ref().map(rewrite_to_pb),
        timeouts: Some(pb::Timeouts {
            request_ms: millis(r.timeouts.request),
            backend_request_ms: millis(r.timeouts.backend_request),
        })
        .filter(|t| *t != pb::Timeouts::default()),
        retry: r.retry.as_ref().map(|retry| pb::Retry {
            codes: retry.codes.iter().map(|code| u32::from(*code)).collect(),
            attempts: retry.attempts,
            backoff_ms: millis(Some(retry.backoff)),
        }),
        name: r.name.clone(),
        hostnames: r.hostnames.clone(),
        matches: r
            .matches
            .iter()
            .map(|m| {
                let (kind, value) = match &m.path {
                    core::PathMatch::Exact(v) => (Kind::Exact, v),
                    core::PathMatch::Prefix(v) => (Kind::Prefix, v),
                    core::PathMatch::Regex(v) => (Kind::Regex, v),
                };
                pb::Match {
                    path: Some(pb::PathMatch { kind: kind.into(), value: value.clone() }),
                    method: m.method.as_ref().map(|m| m.to_string()).unwrap_or_default(),
                    headers: m
                        .headers
                        .iter()
                        .map(|h| pb::HeaderMatch { name: h.name.to_string(), value: h.value.clone() })
                        .collect(),
                    query: m
                        .query
                        .iter()
                        .map(|q| pb::QueryMatch { name: q.name.clone(), value: q.value.clone() })
                        .collect(),
                }
            })
            .collect(),
        backends: r
            .backends
            .iter()
            .map(|b| pb::Backend {
                name: b.name.clone(),
                weight: b.weight,
                resolved: b.resolved,
                endpoints: endpoints_to_pb(&b.endpoints),
                request_headers: modifier_to_pb(&b.request_headers),
                response_headers: modifier_to_pb(&b.response_headers),
                rewrite: b.rewrite.as_ref().map(rewrite_to_pb),
                protocol: protocol_to_pb(b.protocol),
            })
            .collect(),
        cors: r.cors.as_ref().map(|cors| pb::Cors {
            allow_origins: cors.allow_origins.clone(),
            allow_credentials: cors.allow_credentials,
            allow_methods: cors.allow_methods.clone(),
            allow_headers: cors.allow_headers.clone(),
            expose_headers: cors.expose_headers.clone(),
            max_age: cors.max_age,
        }),
        mirrors: r
            .mirrors
            .iter()
            .map(|mirror| pb::Mirror {
                name: mirror.name.clone(),
                endpoints: endpoints_to_pb(&mirror.endpoints),
                protocol: protocol_to_pb(mirror.protocol),
                numerator: mirror.numerator,
                denominator: mirror.denominator,
            })
            .collect(),
    }
}

impl TryFrom<pb::Snapshot> for core::Snapshot {
    type Error = ConvertError;

    fn try_from(s: pb::Snapshot) -> Result<Self, Self::Error> {
        let listeners = s.listeners.into_iter().map(listener_from_pb).collect::<Result<_, ConvertError>>()?;
        Ok(Self { version: s.version, listeners })
    }
}

impl TryFrom<pb::Snapshot> for Update {
    type Error = ConvertError;

    fn try_from(mut s: pb::Snapshot) -> Result<Self, Self::Error> {
        let Some(patch) = s.patch.take() else { return Ok(Self::Whole(s.try_into()?)) };
        let put = patch
            .put
            .into_iter()
            .map(|placed| Ok((placed.at, listener_from_pb(placed.listener.ok_or(ConvertError::EmptyPatch)?)?)));
        let routes = patch.routes.into_iter().map(|routes| {
            let put = routes
                .put
                .into_iter()
                .map(|placed| Ok((placed.at, Arc::new(route_from_pb(placed.route.ok_or(ConvertError::EmptyPatch)?)?))));
            Ok(core::RoutesPatch {
                listener: routes.listener,
                remove: routes.remove,
                put: put.collect::<Result<_, ConvertError>>()?,
            })
        });
        Ok(Self::Patch(core::Patch {
            base: patch.base,
            version: s.version,
            remove: patch.remove,
            put: put.collect::<Result<_, ConvertError>>()?,
            routes: routes.collect::<Result<_, ConvertError>>()?,
        }))
    }
}

fn listener_from_pb(l: pb::Listener) -> Result<core::Listener, ConvertError> {
    let port = u16::try_from(l.port).map_err(|_| ConvertError::Port(l.name.clone(), l.port))?;
    let routes = l.routes.into_iter().map(|route| route_from_pb(route).map(Arc::new)).collect::<Result<_, _>>()?;
    let hostname = Some(l.hostname).filter(|h| !h.is_empty());
    let tls = l.tls.map(|t| core::Tls { certificate: t.certificate.into(), private_key: t.private_key.into() });
    Ok(core::Listener { name: l.name, port, hostname, tls, routes })
}

fn route_from_pb(r: pb::Route) -> Result<core::Route, ConvertError> {
    let matches = r
        .matches
        .into_iter()
        .map(|m| {
            let path = m.path.ok_or_else(|| ConvertError::MissingPath(r.name.clone()))?;
            let path = match path.kind() {
                Kind::Exact => core::PathMatch::Exact(path.value),
                Kind::Prefix => core::PathMatch::Prefix(path.value),
                Kind::Regex => core::PathMatch::Regex(path.value),
                Kind::Unspecified => return Err(ConvertError::MissingPath(r.name.clone())),
            };
            let method = if m.method.is_empty() {
                None
            } else {
                Some(m.method.parse().map_err(|_| ConvertError::Method(r.name.clone(), m.method.clone()))?)
            };
            let headers = m
                .headers
                .into_iter()
                .map(|h| {
                    let name = h.name.parse().map_err(|_| ConvertError::HeaderName(r.name.clone(), h.name.clone()))?;
                    Ok(core::HeaderMatch { name, value: h.value })
                })
                .collect::<Result<_, ConvertError>>()?;
            let query = m.query.into_iter().map(|q| core::QueryMatch { name: q.name, value: q.value }).collect();
            Ok(core::RouteMatch { path, method, headers, query })
        })
        .collect::<Result<_, ConvertError>>()?;

    let backends = r
        .backends
        .into_iter()
        .map(|b| {
            let endpoints = endpoints_from_pb(&b.name, b.endpoints)?;
            let request_headers = modifier_from_pb(&r.name, b.request_headers.unwrap_or_default())?;
            let response_headers = modifier_from_pb(&r.name, b.response_headers.unwrap_or_default())?;
            let rewrite = b.rewrite.map(|rewrite| rewrite_from_pb(&r.name, rewrite)).transpose()?;
            let protocol = protocol_from_pb(&b.name, b.protocol)?;
            Ok(core::Backend {
                name: b.name,
                weight: b.weight,
                resolved: b.resolved,
                endpoints,
                request_headers,
                response_headers,
                rewrite,
                protocol,
            })
        })
        .collect::<Result<_, ConvertError>>()?;

    let request_headers = modifier_from_pb(&r.name, r.request_headers.unwrap_or_default())?;
    let response_headers = modifier_from_pb(&r.name, r.response_headers.unwrap_or_default())?;
    let redirect = r
        .redirect
        .map(|redirect| {
            let invalid = || ConvertError::Redirect(r.name.clone());
            Ok(core::Redirect {
                scheme: Some(redirect.scheme).filter(|s| !s.is_empty()),
                hostname: Some(redirect.hostname).filter(|h| !h.is_empty()),
                port: match redirect.port {
                    0 => None,
                    port => Some(u16::try_from(port).map_err(|_| invalid())?),
                },
                path: redirect.path.map(|path| path_from_pb(&r.name, path)).transpose()?,
                status: u16::try_from(redirect.status)
                    .ok()
                    .and_then(|status| http::StatusCode::from_u16(status).ok())
                    .filter(http::StatusCode::is_redirection)
                    .ok_or_else(invalid)?,
            })
        })
        .transpose()?;

    let rewrite = r.rewrite.map(|rewrite| rewrite_from_pb(&r.name, rewrite)).transpose()?;

    let wire = r.timeouts.unwrap_or_default();
    let timeouts =
        core::Timeouts { request: duration(wire.request_ms), backend_request: duration(wire.backend_request_ms) };
    let retry = r
        .retry
        .map(|retry| {
            let codes = retry.codes.iter().map(|code| u16::try_from(*code)).collect::<Result<_, _>>();
            Ok(core::Retry {
                codes: codes.map_err(|_| ConvertError::Retry(r.name.clone()))?,
                attempts: retry.attempts,
                backoff: Duration::from_millis(retry.backoff_ms),
            })
        })
        .transpose()?;

    let cors = r.cors.map(|cors| core::Cors {
        allow_origins: cors.allow_origins,
        allow_credentials: cors.allow_credentials,
        allow_methods: cors.allow_methods,
        allow_headers: cors.allow_headers,
        expose_headers: cors.expose_headers,
        max_age: cors.max_age,
    });
    let mirrors = r
        .mirrors
        .into_iter()
        .map(|mirror| {
            Ok(core::Mirror {
                endpoints: endpoints_from_pb(&mirror.name, mirror.endpoints)?,
                protocol: protocol_from_pb(&mirror.name, mirror.protocol)?,
                name: mirror.name,
                numerator: mirror.numerator,
                denominator: mirror.denominator,
            })
        })
        .collect::<Result<_, ConvertError>>()?;

    Ok(core::Route {
        name: r.name,
        hostnames: r.hostnames,
        matches,
        request_headers,
        response_headers,
        redirect,
        rewrite,
        backends,
        timeouts,
        retry,
        cors,
        mirrors,
    })
}

fn modifier_from_pb(route: &str, wire: pb::HeaderModifier) -> Result<core::HeaderModifier, ConvertError> {
    Ok(core::HeaderModifier {
        set: headers_from_pb(route, wire.set)?,
        add: headers_from_pb(route, wire.add)?,
        remove: wire
            .remove
            .into_iter()
            .map(|name| name.parse().map_err(|_| ConvertError::HeaderName(route.to_string(), name)))
            .collect::<Result<_, _>>()?,
    })
}

fn headers_from_pb(
    route: &str,
    headers: Vec<pb::Header>,
) -> Result<Vec<(http::HeaderName, http::HeaderValue)>, ConvertError> {
    headers
        .into_iter()
        .map(|h| {
            let name = h.name.parse().map_err(|_| ConvertError::HeaderName(route.to_string(), h.name.clone()))?;
            let value = h.value.parse().map_err(|_| ConvertError::HeaderValue(route.to_string(), h.name))?;
            Ok((name, value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_survives_a_round_trip() {
        let snapshot = core::Snapshot {
            version: "v1".into(),
            listeners: vec![core::Listener {
                name: "https".into(),
                port: 443,
                hostname: Some("*.example.com".into()),
                tls: Some(core::Tls { certificate: "cert".into(), private_key: "key".into() }),
                routes: vec![Arc::new(core::Route {
                    name: "default/web/0".into(),
                    hostnames: vec!["*.example.com".into()],
                    matches: vec![core::RouteMatch {
                        path: core::PathMatch::Prefix("/api".into()),
                        method: Some(http::Method::POST),
                        headers: vec![core::HeaderMatch {
                            name: http::HeaderName::from_static("x-env"),
                            value: "canary".into(),
                        }],
                        query: vec![core::QueryMatch { name: "animal".into(), value: "whale".into() }],
                    }],
                    request_headers: core::HeaderModifier {
                        set: vec![(http::HeaderName::from_static("x-set"), http::HeaderValue::from_static("a"))],
                        add: vec![(http::HeaderName::from_static("x-add"), http::HeaderValue::from_static("b"))],
                        remove: vec![http::HeaderName::from_static("x-remove")],
                    },
                    response_headers: core::HeaderModifier {
                        set: vec![(http::HeaderName::from_static("x-answer"), http::HeaderValue::from_static("c"))],
                        add: vec![],
                        remove: vec![http::HeaderName::from_static("server")],
                    },
                    redirect: Some(core::Redirect {
                        scheme: Some("https".into()),
                        hostname: None,
                        port: Some(8443),
                        path: Some(core::PathModifier::Full("/moved".into())),
                        status: http::StatusCode::MOVED_PERMANENTLY,
                    }),
                    rewrite: Some(core::Rewrite {
                        hostname: Some("inside.example.com".into()),
                        // An empty prefix is one too: it takes the matched one away.
                        path: Some(core::PathModifier::Prefix(String::new())),
                    }),
                    backends: vec![core::Backend {
                        name: "default/web:8080".into(),
                        weight: 3,
                        resolved: true,
                        endpoints: vec!["10.0.0.7:8080".parse().unwrap(), "[fd00::7]:8080".parse().unwrap()],
                        request_headers: core::HeaderModifier {
                            set: vec![(
                                http::HeaderName::from_static("x-backend"),
                                http::HeaderValue::from_static("d"),
                            )],
                            ..Default::default()
                        },
                        response_headers: core::HeaderModifier {
                            remove: vec![http::HeaderName::from_static("x-internal")],
                            ..Default::default()
                        },
                        rewrite: Some(core::Rewrite {
                            hostname: None,
                            path: Some(core::PathModifier::Prefix("/v2".into())),
                        }),
                        protocol: core::BackendProtocol::H2c,
                    }],
                    timeouts: core::Timeouts {
                        request: Some(Duration::from_secs(10)),
                        backend_request: Some(Duration::from_millis(2500)),
                    },
                    retry: Some(core::Retry { codes: vec![502, 503], attempts: 3, backoff: Duration::from_millis(25) }),
                    cors: Some(core::Cors {
                        allow_origins: vec!["https://*.example.com".into()],
                        allow_credentials: true,
                        allow_methods: vec!["GET".into(), "PUT".into()],
                        allow_headers: vec!["x-ask".into()],
                        expose_headers: vec!["*".into()],
                        max_age: 600,
                    }),
                    mirrors: vec![core::Mirror {
                        name: "default/shadow:8080".into(),
                        endpoints: vec!["10.0.0.9:8080".parse().unwrap()],
                        protocol: core::BackendProtocol::H2c,
                        numerator: 1,
                        denominator: 4,
                    }],
                })],
            }],
        };
        let wire = pb::Snapshot::from(&snapshot);
        assert_eq!(core::Snapshot::try_from(wire.clone()), Ok(snapshot.clone()));
        assert_eq!(Update::try_from(wire), Ok(Update::Whole(snapshot)));
    }

    #[test]
    fn a_patch_survives_a_round_trip() {
        let route = |name: &str, path: core::PathMatch| {
            Arc::new(core::Route {
                name: name.into(),
                matches: vec![core::RouteMatch { path, ..Default::default() }],
                ..Default::default()
            })
        };
        let kept = route("default/a/0", core::PathMatch::Exact("/a".into()));
        let listener =
            |name: &str, routes| core::Listener { name: name.into(), port: 80, hostname: None, tls: None, routes };
        let old = core::Snapshot {
            version: "1".into(),
            listeners: vec![listener(
                "one",
                vec![kept.clone(), route("default/b/0", core::PathMatch::Prefix("/b".into()))],
            )],
        };
        let new = core::Snapshot {
            version: "2".into(),
            listeners: vec![
                listener("one", vec![kept, route("default/c/0", core::PathMatch::Regex("/c/[0-9]+".into()))]),
                listener("two", vec![route("default/d/0", core::PathMatch::Prefix("/".into()))]),
            ],
        };
        let patch = core::Patch::between(&old, &new).unwrap();

        let wire = pb::Snapshot::from(&patch);
        assert!(wire.listeners.is_empty());
        let Ok(Update::Patch(back)) = Update::try_from(wire.clone()) else { panic!("not a patch") };
        assert_eq!(back, patch);
        assert_eq!(back.apply(&old), Ok(new));

        let mut empty = wire;
        empty.patch.as_mut().unwrap().put[0].listener = None;
        assert_eq!(Update::try_from(empty), Err(ConvertError::EmptyPatch));
    }

    #[test]
    fn bad_input_is_rejected() {
        let wire = pb::Snapshot {
            version: "v1".into(),
            listeners: vec![pb::Listener { name: "http".into(), port: 70_000, ..Default::default() }],
            patch: None,
        };
        assert_eq!(core::Snapshot::try_from(wire), Err(ConvertError::Port("http".into(), 70_000)));

        // A status that is no status.
        let retry = pb::Retry { codes: vec![503, 70_000], attempts: 1, backoff_ms: 25 };
        let route = pb::Route { name: "default/r/0".into(), retry: Some(retry), ..Default::default() };
        let wire = pb::Snapshot {
            version: "v1".into(),
            listeners: vec![pb::Listener { name: "http".into(), port: 80, routes: vec![route], ..Default::default() }],
            patch: None,
        };
        assert_eq!(core::Snapshot::try_from(wire), Err(ConvertError::Retry("default/r/0".into())));
    }
}
