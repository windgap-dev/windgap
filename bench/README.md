# Benchmark

Windgap next to six other Gateway API implementations, in one cluster, under
the same tests. The tests look at how a gateway behaves under scale and change
as much as at raw speed: thousands of routes, routes and backends that change
under traffic, restarts, and a route the gateway cannot serve.

| Gateway | Version | Proxy |
| --- | --- | --- |
| Agentgateway | v1.7.0 | Agentgateway (Rust) |
| Envoy Gateway | v1.9.3 | Envoy |
| Istio | 1.31.3 | Envoy |
| Kgateway | v2.5.0 | Envoy |
| NGINX Gateway Fabric | 2.8.0 | NGINX |
| Traefik | chart 42.2.0 | Traefik (one process is controller and proxy) |
| Windgap | this repository | Pingora (Rust) |

Results: [RESULTS.md](RESULTS.md).

## Run it

Needs Docker, `k3d`, `kubectl`, `helm`, `jq` and [Task](https://taskfile.dev).
The benchmark has a cluster of its own (`windgap-bench`) and a kubeconfig of
its own (`.bench/kubeconfig`); it does not touch the dev cluster or
`~/.kube/config`.

```sh
task bench:up        # the k3d cluster
task bench:install   # Gateway API CRDs, MetalLB, the seven gateways, one Gateway each
task bench:image     # the benchmark tool
task bench:all       # every test, about three hours
```

One test, or some gateways only:

```sh
task bench:run -- traffic --connections=64 --seconds=20
task bench:run -- traffic --connections=64 --rate=0 --payload=1048576
GATEWAYS=windgap,agentgateway task bench:run -- probe --routes=1000
task bench:run -- scale --help
```

Each test prints a table and keeps its numbers in `bench/results/<test>.json`,
a folder that stays out of the repository.
`task bench:restart` gives every gateway new pods, which `bench:all` does
before the tests that record memory. `task bench:down` deletes the cluster.

The two charts of [RESULTS.md](RESULTS.md) are drawn by `task bench:charts`
from the numbers at the end of [`charts.py`](charts.py). After a new run,
update the tables of RESULTS.md and those numbers together.

## Setup

- One k3d node (k3s with etcd). Every gateway is installed at the same time,
  with its defaults, except: no resource limits, no autoscaling, one
  controller and one proxy each. Windgap's own default is two of each.
- Gateway API v1.6.3, experimental channel.
- Each implementation has one Gateway on port 80 in a namespace of its own,
  which takes ListenerSets from every namespace. MetalLB gives each an
  address; the tests call those addresses from a pod.
- The tool (`windgap-bench`, this folder) runs as a pod. It is also the
  backend of every route: a small HTTP server that answers 200, with one
  port for HTTP/2 without TLS.
- The load generator is [fortio](https://github.com/fortio/fortio), inside
  the tool's image.
- The scale test makes real Services, with endpoints that point at the
  shared backend.
- The ListenerSet test runs at 5 namespaces with 10 tenants: 50 ListenerSets
  on each gateway and 800 routes.
- CPU, memory and network come from the kubelet's stats, read every two
  seconds: cores are the growth of the CPU time counter, memory is the working
  set, the number that limits and eviction use. Memory "after cleanup" is
  what the pods hold a minute after everything was deleted.

## Tests

| Test | What it does | Passes when |
| --- | --- | --- |
| `traffic` | fortio through one gateway at a time: full speed for several numbers of connections, then a fixed rate for latency. Also the backend alone, as the ceiling. With `--payload=<bytes>` every request uploads a body of that size, and the numbers are kept as `traffic-upload-<KiB>k.json` | - |
| `features` | fortio at full speed through a route that uses one feature of HTTPRoute, for each gateway that serves the feature: a query parameter match, a URL rewrite of host and path, a header filter of a backendRef, CORS, a request mirror, and a backend that speaks HTTP/2 without TLS. A plain route runs first as the number to compare with. Before each run a request shows that the gateway does what the route asks; a gateway that does not is left out for that feature. For the mirror, the share of requests that reached the mirror is counted | - |
| `scale` | Creates namespaces full of routes, each with a Service and endpoints. Then changes a route every second and a Service's endpoints every two. Then deletes everything. Records CPU, memory and network of each controller and proxy, and how long until all routes are served. `--keepalive` holds 30 s requests open meanwhile | - |
| `listenerset` | The same with tenants: each has a Service, a certificate of its own, a ListenerSet on every Gateway with a wildcard host name, and 16 routes on its ListenerSets. Requests go over TLS on port 443 | - |
| `probe` | Creates routes one by one and times each until the gateway answers 200. `--burst` creates them back to back | - |
| `change` | Changes a route that serves traffic: the other backend port, and a new value for a response header the route sets, which shows when the change is served | no request fails, every change is served |
| `rollout` | Restarts the backend (`--target=backend`) or the gateway's proxy (`--target=gateway`) pod by pod under traffic | no request fails |
| `bad-config` | A good route, a route the gateway cannot serve, another good route | both good routes work |
| `attached` | Creates routes back to back and watches `attachedRoutes` in the Gateway's status | - |

The price in the `scale` table is an estimate for a fleet: on-demand prices of
memory ($38.94 a GB a year) and CPU ($354.60 a core a year), 3 controllers and
30 proxies, times 1.5 for unused room, from the most memory and the average
CPU of the test.
