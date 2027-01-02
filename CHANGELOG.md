# Changelog

What changed in each release of Windgap, written for the people who run it. A breaking change comes with the steps to upgrade.

The notes of each [GitHub release](https://github.com/windgap-dev/windgap/releases) repeat its section and add every merged pull request with its author. [RELEASING.md](RELEASING.md) says which version number a change raises.

## Unreleased

### Added

- **The charts describe themselves.** Both charts carry a README, an icon and the metadata that [Artifact Hub](https://artifacthub.io) shows: the category, links to the documentation and, for `windgap-crds`, the `WindgapParameters` CRD.

## 0.5.0

### Added

- **URL rewrites.** The `URLRewrite` filter of an `HTTPRoute` changes the host or the path of a request before it goes to the backend, with `ReplaceFullPath` or `ReplacePrefixMatch`. See [docs/gateway-api.md](docs/gateway-api.md#rewrites-and-new-paths).
- **Redirects to another path.** `RequestRedirect` takes a `path`, in the same two ways.
- **Matches on query parameters**, by exact name and value.
- **Filters on a `backendRef`.** `RequestHeaderModifier`, `ResponseHeaderModifier` and `URLRewrite` on one backend of a rule apply to the requests that go to that backend.
- **CORS.** The `CORS` filter answers a browser's preflight requests at the proxy and adds the CORS headers to the answers of a rule. See [docs/gateway-api.md](docs/gateway-api.md#cors).
- **Mirrors.** The `RequestMirror` filter sends a copy of a rule's requests, or of a share of them, to another Service. A request does not wait for its copy. See [docs/gateway-api.md](docs/gateway-api.md#mirrors).
- **HTTP/2 without TLS.** A Service port with `appProtocol: kubernetes.io/h2c` is spoken to in HTTP/2, and a client can start with HTTP/2 on an `HTTP` listener. See [docs/gateway-api.md](docs/gateway-api.md#http2-without-tls).
- **Eleven more Gateway API features pass their conformance tests** and are named in the GatewayClass status: 49 tests of 32 extended features now. See [docs/gateway-api.md](docs/gateway-api.md#conformance).

### Fixed

- **A request that is tried again is no longer refused for its size.** With a `maxRequestBodyBytes` limit, a request whose body was over half of the limit got `413` on a new try, because the body was counted on every try.

## 0.4.0

### Breaking changes

- **Listeners that share a port are isolated.** A request now reaches only the routes of the listener whose hostname fits its host best. Before, it could reach a route of any listener on that port. On HTTPS, a request for a host of another listener than the one its connection was made for now gets `421 Misdirected Request`, and the client opens a new connection for it. A port with one listener works as before. To upgrade, look at the Gateways with several listeners on one port: a route that was reached through a listener with a wider hostname, or with none, has to be attached to the listener that takes the request's host. Windgap passes the conformance tests of `GatewayHTTPListenerIsolation` and `GatewayHTTPSListenerDetectMisdirectedRequests`. See [docs/gateway-api.md](docs/gateway-api.md#listeners-that-share-a-port).

## 0.3.0

### Added

- **Twelve more Gateway API features are named in the GatewayClass status**, so tools and the conformance suite see them: method matches, redirects of the scheme and the port, the redirect status codes 303, 307 and 308, a `parentRef` with a `port`, listeners on port 8080, WebSocket backends, named rules, and a Gateway address without a value. Windgap did all of this before and now passes the conformance tests for it: 35 tests of 19 extended features. See [docs/gateway-api.md](docs/gateway-api.md#conformance).

## 0.2.0

### Added

- **Limits for request bodies, request heads and client connections.** `limits.maxRequestBodyBytes`, `limits.maxRequestHeaderBytes` and `limits.maxConnections` in `WindgapParameters` make a proxy answer `413` or `431`, or close a connection that is one too many. None is set by default, so nothing changes until you set one. Upgrade the `windgap-crds` chart first: it has the new fields. See [docs/configuration.md](docs/configuration.md#limits).

## 0.1.1

### Changed

- **Gateway API v1.7.1.** The conformance suite and the CRDs that the documentation installs are now v1.7.1. Windgap passes the same tests as with v1.7.0.
- **Rust 1.101.0.** The images are built with Rust 1.101.0.

## 0.1.0

The first release of Windgap.

### Added

- **The controller and the proxy**, as the images `windgap-controller` and `windgap-proxy` for linux/amd64 and linux/arm64, and the Helm charts `windgap` and `windgap-crds`. Images and charts are signed, and the images carry an SBOM and the licenses of their dependencies.
- **Gateway API v1.7, standard channel, for HTTP and HTTPS:** `Gateway`, `HTTPRoute`, `ListenerSet` and `ReferenceGrant`, with header changes, redirects, weights, timeouts and retries. Windgap passes the 40 core tests of the `GATEWAY-HTTP` conformance profile and the 21 tests of the seven extended features it supports. [docs/gateway-api.md](docs/gateway-api.md) lists what is supported and what is not.
- **`WindgapParameters`** (`gateway.windgap.dev/v1alpha1`), for one Gateway or for a GatewayClass: replicas or autoscaling, resources, timeouts, shutdown times, the read buffer, Service and pod settings, and overlays. See [docs/configuration.md](docs/configuration.md).
- **Proxies for each Gateway**, with their own Deployment, Service and identity. They receive only that Gateway's routes and certificates, over an encrypted stream, and take a change without a reload.
- **High availability by default:** two controllers with leader election, two proxies for each Gateway, a PodDisruptionBudget and a graceful shutdown. Proxies keep serving when no controller runs.
- **An access log**, one line for each request, and a health port on every proxy.
