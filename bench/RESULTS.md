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
| **Windgap** | pass | pass | pass | pass | 215,926 | 9 ms | $159 |
| Agentgateway | pass | pass | pass | pass | 110,051 | 19 ms | $313 |
| Envoy Gateway | FAIL | pass | pass | pass | 132,836 | 25 ms | $10,902 |
| Istio | FAIL | pass | pass | pass | 142,167 | 111 ms | $6,355 |
| Kgateway | FAIL | pass | pass | pass | 160,067 | 12 ms | $6,698 |
| NGINX Gateway Fabric | pass | FAIL | FAIL | pass | 109,645, 1.1% failed | 150 ms | $27,559 |
| Traefik | pass | pass | pass | FAIL | 113,374 | 1,999 ms | $11,214 |

- **Reliability.** Windgap and Agentgateway are the two that pass all four
  pass/fail tests. Windgap failed no request in any test.
- **Throughput.** Windgap serves the most requests a second at every number
  of connections, and the most for each CPU core from 256 connections up.
- **Memory.** Windgap's proxy takes the least memory with thousands of
  routes and up to 256 connections under load. Kgateway's takes less at
  1,024 connections.
- **HTTPRoute features.** With a query match, a rewrite, header changes on
  a backend, CORS or an HTTP/2 backend, Windgap still serves the most
  requests a second. With a mirror it is second, 2% behind NGINX Gateway
  Fabric, whose mirror got 1.1% of the requests.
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
| Backend alone | 223,443 | 472,568 | 570,112 | 625,645 | 0 |
| **Windgap** | 111,698 | 186,404 | 215,926 | 189,512 | 0 |
| Agentgateway | 54,201 | 91,643 | 110,051 | 113,026 | 0 |
| Envoy Gateway | 77,564 | 116,790 | 132,836 | 120,516 | 0 |
| Istio | 76,164 | 127,089 | 142,167 | 122,998 | 0 |
| Kgateway | 84,525 | 148,665 | 160,067 | 137,325 | 0 |
| NGINX Gateway Fabric | 97,949 | 163,117 | 109,645 | 3,601 | 1.1% at 256, 44.5% at 1,024 |
| Traefik | 76,106 | 100,168 | 113,374 | 32,945 | 0.4% at 1,024 |

Proxy memory in the same runs:

| Gateway | 16 connections | 64 | 256 | 1,024 |
| --- | --- | --- | --- | --- |
| **Windgap** | 19 MiB | 28 MiB | 46 MiB | 104 MiB |
| Agentgateway | 32 MiB | 44 MiB | 73 MiB | 156 MiB |
| Envoy Gateway | 49 MiB | 55 MiB | 70 MiB | 113 MiB |
| Istio | 49 MiB | 52 MiB | 68 MiB | 126 MiB |
| Kgateway | 29 MiB | 32 MiB | 49 MiB | 94 MiB |
| NGINX Gateway Fabric | 40 MiB | 44 MiB | 53 MiB | 117 MiB, with 44.5% of its requests failed |
| Traefik | 72 MiB | 111 MiB | 240 MiB | 524 MiB |

Latency at 5,000 requests a second over 64 connections:

| Gateway | p50 | p90 | p99 | p99.9 | max |
| --- | --- | --- | --- | --- | --- |
| Backend alone | 0.10 ms | 0.18 ms | 0.30 ms | 0.57 ms | 10.0 ms |
| **Windgap** | 0.14 ms | 0.22 ms | 0.29 ms | 0.38 ms | 3.0 ms |
| Agentgateway | 0.18 ms | 0.28 ms | 0.36 ms | 0.44 ms | 1.6 ms |
| Envoy Gateway | 0.18 ms | 0.28 ms | 0.39 ms | 0.49 ms | 1.8 ms |
| Istio | 0.19 ms | 0.29 ms | 0.40 ms | 0.49 ms | 1.1 ms |
| Kgateway | 0.18 ms | 0.27 ms | 0.38 ms | 0.48 ms | 1.0 ms |
| NGINX Gateway Fabric | 0.13 ms | 0.20 ms | 0.29 ms | 0.36 ms | 0.7 ms |
| Traefik | 0.19 ms | 0.28 ms | 0.37 ms | 0.65 ms | 3.1 ms |

Windgap, Agentgateway and Envoy Gateway write an access log line for every
request by default. Istio, Kgateway, NGINX Gateway Fabric and Traefik do not.

### Uploads

The same test with a request body: every request is a POST that uploads a
body, over 64 connections at full speed. Requests a second:

| Gateway | 16 KiB a request | 256 KiB | 1 MiB | 8 MiB |
| --- | --- | --- | --- | --- |
| Backend alone | 331,722 | 71,169 | 28,257 | 4,191 |
| **Windgap** | 108,563 | 36,306 | 13,363 | 1,629 |
| Agentgateway | 80,729 | 28,707 | 12,928 | 2,144 |
| Envoy Gateway | 97,464 | 27,877 | 11,254 | 1,540 |
| Istio | 99,495 | 32,335 | 9,664 | 1,473 |
| Kgateway | 111,782 | 39,575 | 12,365 | 1,602 |
| NGINX Gateway Fabric | 34,528 | 18,957 | 6,731 | refused: over its 1 MiB default limit |
| Traefik | 65,177 | 29,115 | 12,633 | 1,710 |

Windgap is second at 16 and 256 KiB, after Kgateway, first at 1 MiB, and
third at 8 MiB, where Agentgateway does the most. Of the gateways that serve
the uploads, its proxy takes the least memory at every size: 27, 43, 72 and
200 MiB, where the others reach 281 to 405 MiB at 8 MiB.

### HTTPRoute features

What a gateway pays for the HTTPRoute features beyond a path match. Each
feature has a route of its own, and a request first checks that the gateway
really serves it. Then 64 connections at full speed for 40 s. Requests a
second:

| Gateway | Path match only | Query match | Path rewrite | Header changes on a backend | CORS | Mirror | HTTP/2 backend without TLS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **Windgap** | 186,469 | 186,054 | 184,327 | 182,296 | 185,586 | 120,785 | 160,498 |
| Agentgateway | 85,342 | 86,247 | 86,481 | 87,182 | 87,564 | 61,634 | 83,584 |
| Envoy Gateway | 108,041 | 110,555 | 112,199 | 107,256 | 109,695 | 75,250 | 109,328 |
| Istio | 115,075 | 117,687 | 115,759 | 115,558 | 114,646 | 76,442 | 107,714 |
| Kgateway | 142,198 | 143,375 | 135,465 | 133,535 | 130,601 | 81,976 | 132,360 |
| NGINX Gateway Fabric | 163,769 | 130,819 | 164,930 | not served | 161,648 | 123,629 | 143,362 |
| Traefik | 102,508 | 101,895 | 99,546 | 100,949 | not served | not served | 76,373 |

No gateway failed a request. With a mirror, every request is also sent to a
second Deployment: the mirror got every request through Agentgateway, Envoy
Gateway, Istio, Kgateway and Windgap, and 1.1% of them through NGINX Gateway
Fabric, which is first in that column. Windgap's proxy took 26 to 33 MiB in
these runs, 58 MiB with a mirror and 56 MiB with an HTTP/2 backend; the
others took 28 to 102 MiB.

## Control plane at scale

5,000 routes in 50 namespaces, each route with a Service and endpoints of its
own. Then for five minutes a route changes every second and a Service's
endpoints every two, and then everything is deleted.

![Control plane with 5,000 routes: cost a year, time until all routes are served, proxy memory and controller memory of the seven gateways](../docs/images/benchmark-control-plane.svg)

The cost is an estimate for a fleet: the CPU and memory of 3 controllers and
30 proxies at on-demand prices, times 1.5 for unused room.

| Gateway | Controller CPU while routes change | Proxy CPU while routes change | Controller memory after cleanup | Proxy memory after cleanup | Failed checks while routes change |
| --- | --- | --- | --- | --- | --- |
| **Windgap** | 0.004 cores | 0.002 cores | 29 MiB | 23 MiB | 0 of 1,436 |
| Agentgateway | 0.009 cores | 0.002 cores | 294 MiB | 27 MiB | 0 of 1,438 |
| Envoy Gateway | 1.32 cores | 0.38 cores | 769 MiB | 853 MiB | 0 of 1,417 |
| Istio | 0.20 cores | 0.24 cores | 563 MiB | 1,300 MiB | 0 of 1,419 |
| Kgateway | 0.34 cores | 0.17 cores | 150 MiB | 927 MiB | 0 of 1,416 |
| NGINX Gateway Fabric | 0.22 cores | 1.78 cores | 129 MiB | 90 MiB | 0 of 1,412 |
| Traefik | one process with the proxy | 1.12 cores | one process with the proxy | 240 MiB | 0 of 1,400 |

The same test at other sizes:

| Gateway | 100 routes: cost a year | 100 routes with long requests: proxy memory | 50 ListenerSets with 800 routes: all served after | ListenerSets: cost a year |
| --- | --- | --- | --- | --- |
| **Windgap** | $79 | 19 MiB | 0.2 s | $113 |
| Agentgateway | $105 | 36 MiB | 0.8 s | $87 |
| Envoy Gateway | $407 | 116 MiB | 0.7 s | $514 |
| Istio | $364 | 135 MiB | 0.7 s | $370 |
| Kgateway | $274 | 144 MiB | 0.7 s | $260 |
| NGINX Gateway Fabric | $2,764 | 472 MiB | 1.3 s | $6,754 |
| Traefik | $998 | 130 MiB | no support for ListenerSets | - |

With long requests, 10 s requests stay open through every gateway while the
routes change. NGINX Gateway Fabric dropped 1 of 2,850; the others dropped
none. In the ListenerSet test each tenant has a certificate of its own and
requests go over TLS. Agentgateway failed 1 of 1,476 checks there while the
routes changed; the others failed none.

## Reliability under change

| Gateway | Bad route | Route change under traffic | Backend restart | Gateway restart |
| --- | --- | --- | --- | --- |
| **Windgap** | pass | pass, 0 of 194,088 failed | pass, 0 of 361,038 failed | pass, 0 of 263,635 failed |
| Agentgateway | pass | pass, 0 of 186,146 failed | pass, 0 of 344,029 failed | pass, 0 of 315,326 failed |
| Envoy Gateway | FAIL: later routes blocked | pass, 0 of 190,090 failed | pass, 0 of 352,010 failed | pass, 0 of 491,563 failed |
| Istio | FAIL: later routes blocked | pass, 0 of 203,982 failed | pass, 0 of 340,956 failed | pass, 0 of 234,267 failed |
| Kgateway | FAIL: later routes blocked | pass, 0 of 189,128 failed | pass, 0 of 343,489 failed | pass, 0 of 336,042 failed |
| NGINX Gateway Fabric | pass | FAIL: 68 of 216,781 failed | FAIL: 32 of 359,880 failed | pass, 0 of 136,560 failed |
| Traefik | pass | pass, 0 of 352,590 failed | pass, 0 of 344,996 failed | FAIL: 65 of 324,482 failed |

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
| **Windgap** | 9 ms | 18 ms | 22 ms | 56 ms |
| Agentgateway | 19 ms | 27 ms | 35 ms | 73 ms |
| Envoy Gateway | 25 ms | 40 ms | 45 ms | 113 ms |
| Istio | 111 ms | 117 ms | 3,314 ms | 5,804 ms |
| Kgateway | 12 ms | 26 ms | 87 ms | 161 ms |
| NGINX Gateway Fabric | 150 ms | 191 ms | 453 ms | 937 ms |
| Traefik | 1,999 ms | 2,082 ms | 1,473 ms | 2,447 ms |

Windgap goes from 404 to 200 with no other answer in between. Envoy Gateway
answered 503 for some routes first, and NGINX Gateway Fabric broke some
connections.

## How the tests run

One k3d cluster holds all seven gateways at the same time, each with one
Gateway and an address of its own. The benchmark tool runs as a pod, creates
the routes, sends the traffic with fortio, and reads CPU, memory and network
of every controller and proxy from the kubelet. The whole run takes about
three hours:

```sh
task bench:up && task bench:install && task bench:image
task bench:all
```

The setup and every test are described in [README.md](README.md).
