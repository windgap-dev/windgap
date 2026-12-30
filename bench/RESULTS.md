# Benchmark results

Windgap next to six other Gateway API implementations, in one cluster, under
the same tests: Agentgateway, Envoy Gateway, Istio, Kgateway, NGINX Gateway
Fabric and Traefik. The tests look at how a gateway behaves under scale and
change as much as at raw speed. What each test does, and the versions under
test, are in [README.md](README.md).

> **Read these numbers as a comparison.** All tests ran on one machine with
> 12 cores and 16 GB of memory: one k3d node, on which the gateways, the
> backend and the load generator share the CPUs. Every gateway has its
> default settings, one controller and one proxy, and no resource limits.
> Each number is the average of several runs: a single run can differ from
> it by about 10%. The numbers show how the gateways compare under the same
> conditions. They are not what any of them does on dedicated hardware.

## Summary

| Gateway | Bad route does not block others | Route change under traffic | Backend restart | Gateway restart | Requests/s at 256 connections | New route served after (p50) | Cost a year at 5,000 routes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Agentgateway | pass | pass | pass | pass | 110,456 | 19 ms | $367 |
| Envoy Gateway | FAIL | pass | pass | pass | 132,135 | 25 ms | $11,705 |
| Istio | FAIL | pass | pass | pass | 142,798 | 111 ms | $7,951 |
| Kgateway | FAIL | pass | pass | pass | 154,692 | 13 ms | $7,245 |
| NGINX Gateway Fabric | pass | FAIL | FAIL | pass | 110,722, 1.0% failed | 149 ms | $24,127 |
| Traefik | pass | pass | pass | FAIL | 110,412 | 1,998 ms | $9,717 |
| **Windgap** | pass | pass | pass | pass | 216,439 | 9 ms | $158 |

- **Reliability.** Windgap and Agentgateway are the two that pass all four
  pass/fail tests. Windgap failed no request in any test.
- **Throughput.** Windgap serves the most requests a second at every number
  of connections, and the most for each CPU core from 256 connections up.
- **Memory.** Windgap's proxy takes the least memory with thousands of
  routes and up to 64 connections under load. Kgateway's takes less from 256
  connections up.
- **Configuration changes.** A new route is served after 9 ms, the fastest
  of the seven.
- **Cost.** Windgap has the lowest estimated cost at 5,000 routes and at 100
  routes, and the second lowest with ListenerSets, after Agentgateway.

## Data plane

fortio through one gateway at a time, 40 s a run, two backend pods.

![Data plane: throughput, throughput for each CPU core, proxy memory and latency of the seven gateways](../docs/images/benchmark-data-plane.svg)

Requests a second at full speed. "Backend alone" is the same load without a
gateway, the ceiling of the machine:

| Gateway | 16 connections | 64 | 256 | 1,024 | Failed requests |
| --- | --- | --- | --- | --- | --- |
| Backend alone | 220,824 | 481,966 | 575,353 | 650,058 | 0 |
| Agentgateway | 52,234 | 91,703 | 110,456 | 112,990 | 0 |
| Envoy Gateway | 76,000 | 117,821 | 132,135 | 121,704 | 0 |
| Istio | 75,647 | 125,447 | 142,798 | 121,577 | 0 |
| Kgateway | 81,776 | 140,015 | 154,692 | 131,004 | 0 |
| NGINX Gateway Fabric | 99,044 | 157,456 | 110,722 | 3,169 | 1.0% at 256, 49.2% at 1,024 |
| Traefik | 76,841 | 99,901 | 110,412 | 27,700 | 0.5% at 1,024 |
| **Windgap** | 117,008 | 190,258 | 216,439 | 188,236 | 0 |

Proxy memory in the same runs:

| Gateway | 16 connections | 64 | 256 | 1,024 |
| --- | --- | --- | --- | --- |
| Agentgateway | 29 MiB | 41 MiB | 69 MiB | 152 MiB |
| Envoy Gateway | 49 MiB | 57 MiB | 71 MiB | 115 MiB |
| Istio | 46 MiB | 51 MiB | 66 MiB | 122 MiB |
| Kgateway | 27 MiB | 31 MiB | 46 MiB | 88 MiB |
| NGINX Gateway Fabric | 41 MiB | 49 MiB | 78 MiB | 78 MiB, with half its requests failed |
| Traefik | 64 MiB | 85 MiB | 191 MiB | 347 MiB |
| **Windgap** | 20 MiB | 30 MiB | 47 MiB | 106 MiB |

Latency at 5,000 requests a second over 64 connections:

| Gateway | p50 | p90 | p99 | p99.9 | max |
| --- | --- | --- | --- | --- | --- |
| Backend alone | 0.08 ms | 0.16 ms | 0.28 ms | 0.92 ms | 10.9 ms |
| Agentgateway | 0.18 ms | 0.27 ms | 0.36 ms | 0.48 ms | 7.0 ms |
| Envoy Gateway | 0.17 ms | 0.26 ms | 0.35 ms | 0.44 ms | 1.1 ms |
| Istio | 0.18 ms | 0.29 ms | 0.39 ms | 0.47 ms | 2.3 ms |
| Kgateway | 0.17 ms | 0.26 ms | 0.38 ms | 1.32 ms | 48.1 ms |
| NGINX Gateway Fabric | 0.13 ms | 0.20 ms | 0.29 ms | 0.38 ms | 2.3 ms |
| Traefik | 0.19 ms | 0.28 ms | 0.36 ms | 0.57 ms | 2.3 ms |
| **Windgap** | 0.14 ms | 0.22 ms | 0.29 ms | 0.37 ms | 1.3 ms |

Windgap, Agentgateway and Envoy Gateway write an access log line for every
request by default. Istio, Kgateway, NGINX Gateway Fabric and Traefik do not.

### Uploads

The same test with a request body: every request is a POST that uploads a
body, over 64 connections at full speed. Requests a second:

| Gateway | 16 KiB a request | 256 KiB | 1 MiB | 8 MiB |
| --- | --- | --- | --- | --- |
| Backend alone | 331,722 | 71,169 | 28,257 | 4,191 |
| Agentgateway | 80,729 | 28,707 | 12,928 | 2,144 |
| Envoy Gateway | 97,464 | 27,877 | 11,254 | 1,540 |
| Istio | 99,495 | 32,335 | 9,664 | 1,473 |
| Kgateway | 111,782 | 39,575 | 12,365 | 1,602 |
| NGINX Gateway Fabric | 34,528 | 18,957 | 6,731 | refused: over its 1 MiB default limit |
| Traefik | 65,177 | 29,115 | 12,633 | 1,710 |
| **Windgap** | 108,563 | 36,306 | 13,363 | 1,629 |

Windgap is second at 16 and 256 KiB, after Kgateway, first at 1 MiB, and
third at 8 MiB, where Agentgateway does the most. Of the gateways that serve
the uploads, its proxy takes the least memory at every size: 27, 43, 72 and
200 MiB, where the others reach 281 to 405 MiB at 8 MiB.

## Control plane at scale

5,000 routes in 50 namespaces, each route with a Service and endpoints of its
own. Then for five minutes a route changes every second and a Service's
endpoints every two, and then everything is deleted.

![Control plane with 5,000 routes: cost a year, time until all routes are served, proxy memory and controller memory of the seven gateways](../docs/images/benchmark-control-plane.svg)

The cost is an estimate for a fleet: the CPU and memory of 3 controllers and
30 proxies at on-demand prices, times 1.5 for unused room.

| Gateway | Controller CPU while routes change | Proxy CPU while routes change | Controller memory after cleanup | Proxy memory after cleanup | Failed checks while routes change |
| --- | --- | --- | --- | --- | --- |
| Agentgateway | 0.014 cores | 0.003 cores | 273 MiB | 27 MiB | 0 of 1,386 |
| Envoy Gateway | 1.83 cores | 0.46 cores | 216 MiB | 875 MiB | 0 of 1,349 |
| Istio | 0.28 cores | 0.33 cores | 418 MiB | 1,313 MiB | 0 of 1,357 |
| Kgateway | 0.45 cores | 0.23 cores | 262 MiB | 943 MiB | 0 of 1,328 |
| NGINX Gateway Fabric | 0.20 cores | 1.40 cores | 153 MiB | 113 MiB | 0 of 1,335 |
| Traefik | one process with the proxy | 0.96 cores | one process with the proxy | 268 MiB | 0 of 1,299 |
| **Windgap** | 0.007 cores | 0.003 cores | 31 MiB | 15 MiB | 0 of 1,372 |

The same test at other sizes:

| Gateway | 100 routes: cost a year | 100 routes with long requests: proxy memory | 50 ListenerSets with 800 routes: all served after | ListenerSets: cost a year |
| --- | --- | --- | --- | --- |
| Agentgateway | $93 | 40 MiB | 0.3 s | $91 |
| Envoy Gateway | $404 | 108 MiB | 0.7 s | $511 |
| Istio | $352 | 136 MiB | 0.7 s | $365 |
| Kgateway | $274 | 140 MiB | 0.7 s | $255 |
| NGINX Gateway Fabric | $2,775 | 448 MiB | 1.3 s | $6,658 |
| Traefik | $958 | 135 MiB | no support for ListenerSets | - |
| **Windgap** | $78 | 18 MiB | 0.3 s | $111 |

With long requests, 10 s requests stay open through every gateway while the
routes change. NGINX Gateway Fabric dropped 1 of 2,851; the others dropped
none. In the ListenerSet test each tenant has a certificate of its own and
requests go over TLS.

## Reliability under change

| Gateway | Bad route | Route change under traffic | Backend restart | Gateway restart |
| --- | --- | --- | --- | --- |
| Agentgateway | pass | pass, 0 of 180,115 failed | pass, 0 of 331,086 failed | pass, 0 of 309,971 failed |
| Envoy Gateway | FAIL: later routes blocked | pass, 0 of 182,828 failed | pass, 0 of 351,303 failed | pass, 0 of 482,751 failed |
| Istio | FAIL: later routes blocked | pass, 0 of 198,559 failed | pass, 0 of 331,528 failed | pass, 0 of 231,354 failed |
| Kgateway | FAIL: later routes blocked | pass, 0 of 181,802 failed | pass, 0 of 333,194 failed | pass, 0 of 330,458 failed |
| NGINX Gateway Fabric | pass | FAIL: 70 of 209,856 failed | FAIL: 23 of 349,630 failed | pass, 0 of 134,628 failed |
| Traefik | pass | pass, 0 of 340,673 failed | pass, 0 of 340,362 failed | FAIL: 156 of 148,361 failed |
| **Windgap** | pass | pass, 0 of 188,440 failed | pass, 0 of 343,243 failed | pass, 0 of 238,557 failed |

- **Bad route.** A good route, a route that not every proxy can take, then
  another good route, which has to work. With the three Envoy-based gateways
  the bad route stops every later update until it is deleted. Windgap
  refuses the bad route in its status (`Accepted: False`) and goes on. It
  does not serve that route, whose path expression uses a look-ahead.
- **Route change under traffic.** 20 changes to a route that 32 clients send
  requests to.
- **Restarts.** Two rolling restarts of the backend, then of the gateway's
  proxy, under the traffic of 32 clients. Every gateway runs one proxy pod
  here; Windgap's default is two.

## Time from creating a route to serving it

300 routes, one at a time, and 300 routes created back to back in 7 s:

| Gateway | One at a time: p50 | p99 | Back to back: p50 | p99 |
| --- | --- | --- | --- | --- |
| Agentgateway | 19 ms | 31 ms | 37 ms | 100 ms |
| Envoy Gateway | 25 ms | 59 ms | 52 ms | 122 ms |
| Istio | 111 ms | 123 ms | 2,264 ms | 5,602 ms |
| Kgateway | 13 ms | 42 ms | 87 ms | 160 ms |
| NGINX Gateway Fabric | 149 ms | 212 ms | 530 ms | 935 ms |
| Traefik | 1,998 ms | 2,114 ms | 1,563 ms | 2,638 ms |
| **Windgap** | 9 ms | 29 ms | 25 ms | 85 ms |

Windgap goes from 404 to 200 with no other answer in between. Envoy Gateway
answered 503 for some routes first, and NGINX Gateway Fabric broke some
connections.

## How the tests run

One k3d cluster holds all seven gateways at the same time, each with one
Gateway and an address of its own. The benchmark tool runs as a pod, creates
the routes, sends the traffic with fortio, and reads CPU, memory and network
of every controller and proxy from the kubelet. The whole run takes about two
hours:

```sh
task bench:up && task bench:install && task bench:image
task bench:all
```

The setup and every test are described in [README.md](README.md).
