# Gateway API support

Windgap implements the [Gateway API](https://gateway-api.sigs.k8s.io/) v1.7, standard channel, for HTTP and HTTPS traffic.

## Conformance

Windgap passes all 40 core tests of the `GATEWAY-HTTP` conformance profile of Gateway API v1.7.1, and the 37 tests of the 21 extended features it supports:

| Area | Extended features |
|---|---|
| Gateways | `GatewayAddressEmpty`, `GatewayHTTPListenerIsolation`, `GatewayHTTPSListenerDetectMisdirectedRequests`, `GatewayInfrastructure`, `GatewayPort8080`, `ListenerSet` |
| Route attachment and matching | `HTTPRouteDestinationPortMatching`, `HTTPRouteMethodMatching`, `HTTPRouteNamedRouteRule`, `HTTPRouteParentRefPort` |
| Redirects | `HTTPRouteSchemeRedirect`, `HTTPRoutePortRedirect`, `HTTPRoute303RedirectStatusCode`, `HTTPRoute307RedirectStatusCode`, `HTTPRoute308RedirectStatusCode` |
| Header changes | `HTTPRouteResponseHeaderModification` |
| Timeouts and retries | `HTTPRouteBackendTimeout`, `HTTPRouteRequestTimeout`, `HTTPRouteRetryCodes`, `HTTPRouteRetryConnectionError` |
| Backends | `HTTPRouteBackendProtocolWebSocket` |

The GatewayClass names these features in `status.supportedFeatures`.

CI runs the suite on every change. To run it yourself, see [Development](development.md#conformance).

## Supported

| Area | Supported |
|---|---|
| Listeners | `HTTP`, and `HTTPS` with TLS terminated at the proxy (HTTP/2 and HTTP/1.1). Several listeners can share a port with different hostnames: each request goes to one of them. See [Listeners that share a port](#listeners-that-share-a-port) |
| ListenerSets | Listeners that other namespaces add to a Gateway whose `allowedListeners` takes them, each with its own hostname and certificate. See [ListenerSets](#listenersets) |
| Certificates | A `kubernetes.io/tls` Secret per listener, also in another namespace with a `ReferenceGrant`. The first `certificateRef` is served |
| Route attachment | `allowedRoutes` by namespace (`Same`, `All`, `Selector`) and by kind. A `parentRef` can name one listener with `sectionName`, or the listeners of one port with `port` |
| Route matching | Hostnames (exact and wildcard), path (`Exact`, `PathPrefix`, `RegularExpression`), method, headers (`Exact`). An expression has to match the whole path, in the syntax of Rust's [`regex`](https://docs.rs/regex/latest/regex/#syntax): no look-around and no backreferences. A rule can have a `name` |
| Filters | `RequestHeaderModifier`, `ResponseHeaderModifier`, `RequestRedirect` (scheme, hostname, port, and the status codes 301, 302, 303, 307 and 308) |
| Backends | `Service`, also in another namespace with a `ReferenceGrant`, weights. WebSocket upgrades, also to a Service port with `appProtocol: kubernetes.io/ws` |
| Proxy settings | `WindgapParameters` for a GatewayClass or for one Gateway: replicas or autoscaling, resources, timeouts, shutdown times, the read buffer, Service and pod settings, and overlays for everything else. See [Gateway settings](configuration.md) |
| Timeouts | Per Gateway, with defaults: idle connections, slow clients, backend connect and slow backends. See [Timeouts](configuration.md#timeouts). Per route rule: `timeouts.request` and `timeouts.backendRequest`. See [Route timeouts and retries](#route-timeouts-and-retries) |
| Retries | `retry` on a route rule: `attempts`, `codes` and `backoff`. A new try goes to another backend pod when there is one |
| Access log | One line per request on stdout, written off the request path. On by default, see [Access log](configuration.md#access-log) |
| Gateway metadata | `spec.infrastructure.labels` and `annotations` of a Gateway go on its Deployment, pods, Service, PodDisruptionBudget and autoscaler |
| Status | `GatewayClass`, `Gateway` (conditions, listeners, addresses, attached ListenerSets), `ListenerSet`, `HTTPRoute` parents. Conditions set by others are kept |

## Roadmap

- `TLS` listeners (passthrough), client certificates, TLS to backends
- Precedence between routes by the hostnames they were written with (`GatewayRouteHostnameIntersectionPrecedence`). Today, where a listener's hostname narrows a route's hostname, the narrowed hostname decides which route is more specific
- Addresses that a Gateway asks for in `spec.addresses`
- Other filters: URL rewrites, redirects that change the path, mirrors, CORS, and filters on a `backendRef`
- Regular expression matches of headers, and query parameter matches
- `GRPCRoute`, `TLSRoute`, `TCPRoute`, `UDPRoute`
- Health checks of backends
- Client certificates on the config stream between proxy and controller

A route that uses an unsupported match or filter, or a path expression that does not compile, is rejected with `Accepted: False` and reason `UnsupportedValue`. It is not served partially.

## Listeners that share a port

Listeners of a Gateway and of its ListenerSets can have the same port with different hostnames. A request on that port is for one of them. With three listeners on a port, for `shop.example.com`, for `*.example.com` and one without a hostname:

| A request for | Goes to the listener |
|---|---|
| `shop.example.com` | For `shop.example.com` |
| `blog.example.com` | For `*.example.com` |
| `other.test` | Without a hostname |

Things to know:

- **The hostname that fits best wins.** An exact hostname comes before a wildcard, a longer wildcard before a shorter one, and a listener without a hostname takes what is left.
- **Only the routes of that listener can answer.** When none of them matches, the request gets `404`, also when a route of another listener on the port would match.
- **On HTTPS, a request has to be for the listener its connection was made for.** The server name of the TLS handshake picks the listener and its certificate. A request on that connection for a host of another listener gets `421 Misdirected Request`, which tells the client to open a new connection for it. Browsers do that by themselves.
- **A connection without a server name is not checked for `421`.** Its requests are routed by their host alone.
- **A port with one listener works as before.**

## ListenerSets

A `ListenerSet` lets a team add listeners to a shared Gateway from its own namespace: its own hostname, its own certificate, its own routes.

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: edge, namespace: infra}
spec:
  gatewayClassName: windgap
  allowedListeners:
    namespaces: {from: All}        # None by default; also Same and Selector
  listeners:
    - {name: http, port: 80, protocol: HTTP}
---
apiVersion: gateway.networking.k8s.io/v1
kind: ListenerSet
metadata: {name: shop, namespace: team-shop}
spec:
  parentRef: {name: edge, namespace: infra}
  listeners:
    - name: https
      port: 443
      protocol: HTTPS
      hostname: "*.shop.example.com"
      tls: {certificateRefs: [{name: shop-tls}]}
```

Things to know:

- **Routes attach to the ListenerSet**, with a `parentRef` of kind `ListenerSet`. A `parentRef` to the Gateway reaches only the Gateway's own listeners.
- **`Same` in a ListenerSet means its own namespace**, for `allowedRoutes` and for a certificate without a namespace. A certificate in another namespace needs a `ReferenceGrant` from kind `ListenerSet`.
- **The Gateway's listeners come first, then the oldest ListenerSet.** A listener that wants a port and hostname that an earlier one has is not served, and its status says `Conflicted` with `HostnameConflict` or `ProtocolConflict`. A ListenerSet is accepted while at least one of its listeners is served.
- **The proxies are the Gateway's.** A ListenerSet adds no pods, and a port that no listener had before rolls the Gateway's proxies once.
- **The cluster needs the `ListenerSet` kind** (`gateway.networking.k8s.io/v1`). The controller looks for it when it starts: restart the controller after installing the CRD.

## Route timeouts and retries

A rule of an `HTTPRoute` can limit how long a request takes and say when to send it again:

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: orders
spec:
  parentRefs: [{name: edge}]
  rules:
    - timeouts:
        request: 10s          # the whole request, all tries together
        backendRequest: 2s    # one try
      retry:
        attempts: 2           # new tries after the first one
        codes: [502, 503]
        backoff: 100ms
      backendRefs: [{name: orders, port: 80}]
```

**Timeouts.** A request that runs out of time gets `504`. `request` counts from the moment the proxy has the request header, `backendRequest` from the start of each try. They apply together with the [Gateway's timeouts](configuration.md#timeouts): for each wait the shortest limit wins. Unlike the Gateway's, they limit length, not silence, so set none on a rule that serves long downloads, streams or WebSockets. A limit that passes after the response has started cuts the response.

**Retries.** A rule without `retry` is tried once. With `retry`, the proxy sends a request again when:

| What happened | Retried for |
|---|---|
| The connection to the backend pod failed | Every method |
| The backend answered with a status in `codes` | Every method. That response is dropped. When the tries run out, the client gets the last response |
| The backend did not answer within `backendRequest` or the Gateway's `backendSeconds`, or the connection broke before a response | `GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS` and `TRACE` only. Another method may have changed something already |

Things to know:

- **`attempts` counts new tries**, so `2` is up to three requests to the backends. The default is 1 and the most is 255. `0` turns retries off.
- **A new try goes to a backend pod that was not tried yet**, when the rule has one.
- **The wait before a new try starts at `backoff`** (default 25 ms), doubles with each try up to ten times `backoff`, and is spread randomly between half of that and all of it.
- **`timeouts.request` covers all tries and waits.** When it passes, the client gets `504` and nothing is tried again.
- **Nothing is retried once the response has started, or when more than 64 KB of the request body has been read.** That is the part of a body Pingora keeps to send again.
- **`codes` must be between 400 and 599.** Other values reject the route with `UnsupportedValue`.
- **The access log of a proxy has the number of tries** of each request.
