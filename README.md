<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/windgap-dark.svg">
    <img src="docs/images/windgap.svg" alt="Windgap" width="340">
  </picture>
</h1>

**A fast, lightweight Kubernetes [Gateway API](https://gateway-api.sigs.k8s.io/) implementation, written in Rust, with a data plane built on [Pingora](https://github.com/cloudflare/pingora).**

Windgap turns the Gateway API resources of a cluster into running proxies. A controller watches `Gateway`, `HTTPRoute` and the resources around them, and gives every Gateway its own Pingora proxies. Routes and certificates reach the proxies in milliseconds, with no reload and no dropped request.

## Key features

- **Gateway API, tested for conformance.** `HTTPRoute` over HTTP and HTTPS, `ListenerSet`, `ReferenceGrant`, header changes, redirects, rewrites, CORS, mirrors, weights, timeouts and retries. Windgap passes all 40 core tests of the `GATEWAY-HTTP` conformance profile of Gateway API v1.7.1, and the 49 tests of the 32 extended features it supports.
- **A fast data plane.** Each proxy runs one Pingora runtime for each CPU. In a [benchmark](bench/RESULTS.md) of seven gateways, Windgap served the most requests a second at every number of connections.
- **Changes without reloads.** The controller sends a proxy only what changed, and the proxy swaps its routing table atomically. A new route is served in about 10 ms, and a change costs the same with ten routes and with ten thousand.
- **A small footprint.** With 5,000 routes, the controller holds about 120 MiB and a proxy about 41 MiB.
- **Highly available by default.** Two controllers, two proxies for each Gateway, a PodDisruptionBudget and a graceful shutdown. Proxies keep serving when no controller runs.
- **One set of proxies for each Gateway.** A Gateway's proxies have their own Deployment, Service and identity, and receive only that Gateway's routes and certificates, over an encrypted stream.
- **Secure defaults.** Non-root pods with a read-only filesystem, a NetworkPolicy around the config stream, and release images that are signed and carry an SBOM.
- **Configured the Kubernetes way.** A `WindgapParameters` resource sets replicas or autoscaling, resources, timeouts, limits and Service settings for one Gateway or for all of them, with overlays for everything else.

## Performance

Windgap next to six other Gateway API implementations, in one cluster, under the same tests:

![Throughput, throughput for each CPU core, proxy memory and latency of seven Gateway API implementations](docs/images/benchmark-data-plane.svg)

Windgap served the most requests a second, was the fastest to serve a new route, failed no request while routes, backends and proxies changed, and had the lowest estimated cost at 5,000 routes. It is not first in every test. All numbers, the control plane results and how the tests run are in the [benchmark results](bench/RESULTS.md).

All seven gateways ran on the same machine, with 12 cores and 16 GB of memory, in the same cluster and with their default settings. Each number is the average of several runs. Read the numbers as a comparison under the same conditions, not as what any of them does on dedicated hardware.

## Getting started

Try Windgap in a local [k3d](https://k3d.io) cluster, from a checkout of this repository:

```sh
task dev:deploy   # creates the cluster, builds the images, installs the charts
task dev:smoke    # creates a Gateway and a route, and sends a request through them
```

A Gateway and a route look like this:

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: edge
spec:
  gatewayClassName: windgap
  listeners:
    - {name: http, port: 80, protocol: HTTP}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata:
  name: echo
spec:
  parentRefs: [{name: edge}]
  hostnames: [echo.example.com]
  rules:
    - backendRefs: [{name: echo, port: 80}]
```

To install a release in your own cluster with Helm, see [Install](docs/install.md).

## Documentation

| Page | What it covers |
|---|---|
| [Install](docs/install.md) | The local cluster, the Helm charts, the images, a first Gateway |
| [Gateway API support](docs/gateway-api.md) | What is supported, conformance, ListenerSets, route timeouts and retries, the roadmap |
| [Configuration](docs/configuration.md) | Helm values, `WindgapParameters`, autoscaling, timeouts, limits, the access log, overlays |
| [Architecture](docs/architecture.md) | How the controller and the proxies work, high availability, shutdown |
| [Security](docs/security.md) | The config stream, proxy identity, the controller's rights, images |
| [Benchmark](bench/RESULTS.md) | Results against six other gateways, and [how to run it](bench/README.md) |
| [Development](docs/development.md) | Building, tests, the conformance suite, the repository layout |
| [Releasing](RELEASING.md) | Versions, what a release publishes, how to check a signature |
| [Changelog](CHANGELOG.md) | What each release changed, and how to upgrade over a breaking change |

## How it works

```mermaid
flowchart LR
  C[windgap-controller] -->|watches| API[(Kubernetes API)]
  C -->|creates| P
  P[windgap-proxy, one Deployment per Gateway] -->|subscribes over gRPC and TLS| C
  Client((Clients)) --> P --> B[Backend pods]
```

The controller translates the Gateway API resources into one snapshot for each Gateway, creates that Gateway's proxies and writes status back. Each proxy subscribes to the controller, receives its snapshot once and after that only the changes, and sends traffic straight to the backend pods. More in [Architecture](docs/architecture.md).

## Contributing

Issues and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). [Development](docs/development.md) describes how to build and test Windgap.

Questions go to [Discussions](https://github.com/windgap-dev/windgap/discussions): [SUPPORT.md](SUPPORT.md) says where to ask and what to expect. [GOVERNANCE.md](GOVERNANCE.md) says who decides, and [MAINTAINERS.md](MAINTAINERS.md) who maintains Windgap.

Windgap is developed with the help of AI coding tools. Every change is reviewed by the maintainer and has to pass the tests, the Gateway API conformance suite and the checks in CI.

## Security

To report a vulnerability, follow [SECURITY.md](SECURITY.md). How Windgap protects a cluster is in [Security](docs/security.md).

## License

Windgap is licensed under the [Apache License 2.0](LICENSE).

Windgap is built on [Pingora](https://github.com/cloudflare/pingora) and uses it as a library. It is not affiliated with Cloudflare.
