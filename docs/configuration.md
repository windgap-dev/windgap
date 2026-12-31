# Configuration

Windgap is configured in two places:

- **Helm values** set up the controller and the defaults of every Gateway.
- **A `WindgapParameters` resource** changes the proxies of one Gateway, or of every Gateway of a GatewayClass.

## Helm values

| Helm value | Default | Meaning |
|---|---|---|
| `controller.replicas` | 2 | Controller replicas |
| `proxy.replicas` | 2 | Proxy replicas per Gateway |
| `proxy.resources` | 100m CPU, 64Mi memory requested | Resources of the proxy container |
| `proxy.shutdown.delaySeconds` | 5 | How long a proxy keeps serving after SIGTERM, see [Shutdown](architecture.md#shutdown) |
| `proxy.shutdown.drainTimeoutSeconds` | 60 | How long it then waits for the requests in flight |
| `proxy.serviceType` | `LoadBalancer` | Type of each Gateway's Service |
| `proxy.accessLog.enabled` | `true` | The [access log](#access-log) of every Gateway |
| `proxy.parameters` | `{}` | Any other [`WindgapParameters`](#windgapparameters) field for every Gateway, such as `autoscaling`, `timeouts`, `limits`, `connection`, `service`, `pod` and `overlays`. It wins over the values above |
| `watchNamespaces` | all | The namespaces the controller works in, see [Security](security.md#what-the-controller-can-reach) |

The `proxy.*` values are the defaults of every Gateway of the chart's GatewayClass. The values of the config stream, the NetworkPolicy and the roles are in [Security](security.md). Every value has a comment in [`values.yaml`](../deploy/helm/windgap/values.yaml).

## WindgapParameters

A `WindgapParameters` resource (short name `wgp`) holds the settings of a Gateway's proxies. Two places point at one:

- **The GatewayClass**, with `spec.parametersRef`. It applies to every Gateway of the class. The chart creates this one for you, named `<release>-defaults`, from the `proxy.*` Helm values. Change the Helm values, not the resource: the next `helm upgrade` writes it again.
- **A Gateway**, with `spec.infrastructure.parametersRef`. The `WindgapParameters` must be in the Gateway's namespace.

The values are layered field by field: the Gateway's win over the class's, which win over the built-in defaults. A Gateway that sets only `service.annotations` keeps everything else from the layers below.

Most installs only need the Helm values:

```yaml
proxy:
  replicas: 3
  # Any other WindgapParameters field, for every Gateway.
  parameters:
    service:
      annotations:
        service.beta.kubernetes.io/aws-load-balancer-scheme: internal
```

And a `WindgapParameters` of its own for a Gateway that differs:

```yaml
apiVersion: gateway.windgap.dev/v1alpha1
kind: WindgapParameters
metadata:
  name: edge
spec:
  autoscaling:
    minReplicas: 2
    maxReplicas: 6
    targetCPUUtilizationPercentage: 60
  resources:
    requests: {cpu: 100m, memory: 64Mi}
  service:
    annotations:
      service.beta.kubernetes.io/aws-load-balancer-scheme: internal
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: edge
spec:
  gatewayClassName: windgap
  infrastructure:
    parametersRef:
      group: gateway.windgap.dev
      kind: WindgapParameters
      name: edge
  listeners:
    - {name: http, port: 80, protocol: HTTP}
```

| Field | Meaning |
|---|---|
| `replicas` | A fixed number of proxies |
| `autoscaling` | `minReplicas` (default 2), `maxReplicas`, `targetCPUUtilizationPercentage` (default 80), `targetMemoryUtilizationPercentage`, `behavior`. The controller creates a HorizontalPodAutoscaler and stops setting the replica count |
| `autoscaling.external` | `true` when KEDA or your own autoscaler scales the Deployment. The controller creates none and leaves the count alone |
| `image`, `resources` | The proxy container |
| `shutdown` | `delaySeconds` and `drainTimeoutSeconds`, see [Shutdown](architecture.md#shutdown) |
| `timeouts` | `idleSeconds`, `clientSeconds`, `backendConnectSeconds`, `backendSeconds`, see [Timeouts](#timeouts) |
| `connection` | `readBufferBytes`, see [Read buffer](#read-buffer) |
| `accessLog` | `enabled`, see [Access log](#access-log) |
| `service` | `type`, `annotations`, `externalTrafficPolicy`, `loadBalancerClass` |
| `pod` | `labels`, `annotations`, `nodeSelector`, `tolerations`, `priorityClassName` |
| `overlays` | Changes to the generated `deployment`, `service`, `horizontalPodAutoscaler` and `podDisruptionBudget` that no field above covers, see [Overlays](#overlays) |

Things to know:

- **`replicas` and `autoscaling` are one choice.** A `WindgapParameters` that sets either replaces both from the layers below, so a Gateway can use a fixed count under a class that autoscales.
- **Autoscaling needs a metrics server and a resource request** for the resource it scales on. Without the request the parameters are rejected.
- **Most changes roll the proxies**, one at a time and without dropped requests. Changes to replicas, the autoscaler and Service annotations do not.
- **Parameters that cannot be used change nothing.** A reference to a missing `WindgapParameters`, or values that cannot work, set `Accepted: False` with reason `InvalidParameters` on the Gateway or the GatewayClass. The proxies keep running with their last settings and keep serving.
- **Labels and annotations for one Gateway need no `WindgapParameters`.** Set `spec.infrastructure.labels` and `annotations` on the Gateway. They go on every resource of that Gateway and on its pods, and win over the same key from `pod.labels` or `service.annotations`. A change of them rolls the proxies.
- **A GatewayClass of your own starts from the built-in defaults**, not from the Helm values, unless its `parametersRef` names the chart's `<release>-defaults`.

## Timeouts

Every Gateway has these limits. Change them in `timeouts` of its `WindgapParameters`, or for all Gateways in the Helm value `proxy.parameters.timeouts`. `0` turns a limit off.

| Field | Default | What it limits | The client gets |
|---|---|---|---|
| `idleSeconds` | 90 | A connection that carries no request. HTTP/1 keep-alive and HTTP/2 | The connection is closed |
| `clientSeconds` | 60 | A wait for the client: the next part of a request body, or the client taking the response | `408`, or a closed connection |
| `backendConnectSeconds` | 5 | Connecting to a backend pod | `504` |
| `backendSeconds` | 60 | A wait for the backend: the start of the response, or its next part | `504` |

Things to know:

- **They limit silence, not length.** A download that takes ten minutes is fine as long as data keeps moving. A request whose backend says nothing for 60 seconds is cut. Raise `backendSeconds` on a Gateway with slow endpoints, long polling or streams that go quiet.
- **A WebSocket that stays silent for `clientSeconds` or `backendSeconds`, whichever is shorter, is closed.** Keep data moving in both directions, as WebSocket pings do, or raise both values for that Gateway.
- **Keep `idleSeconds` above the idle time of the load balancer in front**, or the load balancer sends requests on connections the proxy has just closed.
- **The first request header of a connection has a fixed limit of 60 seconds.** It comes from Pingora and has no setting.
- **A change rolls the proxies.**

## Limits

A proxy limits neither the size of a request nor the number of its connections until you set a limit. Set one in `limits` of a Gateway's `WindgapParameters`, or for all Gateways in the Helm value `proxy.parameters.limits`. `0` means no limit and is the default of all three.

| Field | What it limits | The client gets |
|---|---|---|
| `maxRequestBodyBytes` | The body of one request | `413` |
| `maxRequestHeaderBytes` | The head of one request: the request line and all its headers | `431` |
| `maxConnections` | The client connections one proxy holds at a time | The connection is closed |

```yaml
apiVersion: gateway.windgap.dev/v1alpha1
kind: WindgapParameters
metadata:
  name: edge
spec:
  limits:
    maxRequestBodyBytes: 10485760    # 10 MiB
    maxRequestHeaderBytes: 65536     # 64 KiB
    maxConnections: 20000
```

Things to know:

- **Some limits hold without a setting.** They come from Pingora. An HTTP/1 request with a head over 1 MiB, or with more than 256 headers, gets `400`. An HTTP/2 request with more than 64 KiB of headers gets `431`, and an HTTP/2 connection carries at most 100 requests at a time. `maxRequestHeaderBytes` replaces the 64 KiB of HTTP/2, with a lower or a higher value. The others have no setting, so an HTTP/1 head over 1 MiB gets `400` whatever you set.
- **A body with a `Content-Length` over the limit never reaches a backend.** A body without one, sent in chunks or over HTTP/2, is counted while it passes. The backend has then received the start of the request, but not its end.
- **The data of a WebSocket is not counted** as a body.
- **HTTP/1 and HTTP/2 count a head differently.** For HTTP/1 it is the bytes the client sent. For HTTP/2 it is the bytes of every header's name and value, plus 32 for each header.
- **The proxy has read an HTTP/1 head when it checks it**, up to the 1 MiB above. The limit keeps large heads away from the backends. It does not lower what a proxy reads.
- **`maxConnections` is for each proxy, not for the Gateway.** A Gateway with three replicas and a limit of 20000 holds up to 60000 connections, and with autoscaling the total moves with the replicas. A connection that waits for its next request counts too. The health port is not counted.
- **A full proxy closes a new connection without an answer**, for TLS before the handshake. It writes a warning with the number it refused, at most every 10 seconds. A load balancer that checks the Gateway's port sees a full proxy as failed, so set the limit above what a proxy has in normal use.
- **A change rolls the proxies.**

## Access log

Every proxy writes one line per request to stdout:

```text
2026-12-29T10:15:30.123456Z  INFO access: method=GET path="/cart" status=200 route="shop/cart/0" upstream=10.42.0.17:8080 tries=1
```

`route` is the namespace, name and rule of the HTTPRoute, `upstream` the backend pod, and a failed request ends with `error=`.

The lines are written by a thread of their own, so a request never waits for the log: it only puts its line into a buffer, which that thread writes out every few milliseconds. When stdout cannot keep up, the buffer of 4 MiB fills, further lines are dropped, and a `WARN access: dropped=<count>` line says how many, at most once a second. On shutdown the proxy writes what is in the buffer before it exits.

Turn the log off for a Gateway with `accessLog.enabled: false` in its `WindgapParameters`, or for all Gateways with the Helm value `proxy.accessLog.enabled`. A change rolls the proxies.

## Read buffer

A proxy reads from each client connection into a buffer of 16 KiB. `connection.readBufferBytes` in a Gateway's `WindgapParameters` sets another size, from 4096 to 1048576, and the Helm value `proxy.parameters.connection.readBufferBytes` sets it for all Gateways. A change rolls the proxies.

```yaml
apiVersion: gateway.windgap.dev/v1alpha1
kind: WindgapParameters
metadata:
  name: uploads
spec:
  connection:
    readBufferBytes: 65536
```

- **It is not a limit.** A request header or body larger than the buffer passes as before.
- **Every open client connection holds one buffer.** 64 KiB instead of 16 costs 48 KiB for each connection: about 49 MiB for 1,024 open connections.
- **A larger buffer helps a Gateway whose requests are a little larger than 16 KiB.** With uploads of 16 KiB each, a 64 KiB buffer served about 13% more requests a second in our measurements. With uploads of 64 KiB to 8 MiB, and with requests without a body, the size made no difference.

## Overlays

An overlay is a piece of a Kubernetes resource that is merged into the one the controller generates. Use it for what the fields above do not cover: a sidecar, an extra environment variable, a security context, a Service field.

```yaml
apiVersion: gateway.windgap.dev/v1alpha1
kind: WindgapParameters
metadata:
  name: edge
spec:
  overlays:
    deployment:
      spec:
        template:
          spec:
            containers:
              - name: proxy          # merged into the proxy container
                env:
                  - {name: EXTRA_FLAG, value: "on"}
              - name: log-shipper    # a new container
                image: example.com/log-shipper:1.0
    service:
      spec:
        sessionAffinity: ClientIP
    podDisruptionBudget:
      spec:
        maxUnavailable: {$patch: delete}
        minAvailable: 1
```

How the merge works:

- **Objects merge key by key.** Lists whose items all have a `name`, such as containers, env and ports, merge by that name. Any other list is replaced as a whole.
- **`$patch: delete` removes** the field or the named list item it sits in. **`$patch: replace`** puts the rest of its object in place of the generated one instead of merging. A `null` does not work for this: the API server drops it before the controller sees it.
- **Overlays of the class and of the Gateway are combined**, the Gateway's on top.
- **Some fields cannot be set:** `apiVersion`, `kind`, `metadata.name`, `metadata.namespace`, `spec.selector`, the Deployment's `spec.replicas`, the pod's service account and the autoscaler's `spec.scaleTargetRef`. The controller's own labels always stay.
- **A refused overlay changes nothing.** The controller tries all resources of a Gateway against the API server first. If one is refused, none is changed, and the Gateway shows `Accepted: False` with reason `InvalidParameters` and the API server's message.

An overlay can add a container that runs next to the proxy. The Helm value `controller.allowImageAndOverlays` limits who may do that: see [Who can change the proxies](security.md#who-can-change-the-proxies).

Overlays depend on the shape of the resources Windgap generates, such as the container name `proxy`. That shape can change between versions, so prefer a typed field when one exists.
