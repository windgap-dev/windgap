# Architecture

Windgap has two parts: a controller that reads the Gateway API resources of the cluster, and proxies that carry the traffic.

```mermaid
flowchart LR
  subgraph cp[Control plane]
    C[windgap-controller] -->|watches| API[(Kubernetes API)]
    C -->|creates| D[ServiceAccount, Deployment, Service, PodDisruptionBudget and optional autoscaler per Gateway]
  end
  subgraph dp[Data plane, one Deployment per Gateway]
    P[windgap-proxy]
  end
  P -->|Subscribe: gRPC over TLS, with its service account token| C
  Client((Clients)) --> P --> B[Backend pods]
```

## Controller

The controller watches `GatewayClass`, `Gateway`, `ListenerSet`, `HTTPRoute`, `ReferenceGrant`, `WindgapParameters`, `Service`, `EndpointSlice`, `Namespace` and TLS `Secret`s. It turns them into one snapshot per Gateway and writes status back.

- **A change costs what changed.** For a change to routes, Services or endpoints the controller translates only the routes it touches, sends the proxies the difference, and writes the statuses that may be different now, however many other routes there are.
- **A full pass is the safety net.** Any other change, and every five minutes, the controller goes over all resources. It still translates a route again only when the route or something it uses changed.
- **Status writes run on the side**, several at a time, so they never hold up config.
- **Memory follows the load.** After routes are deleted, the controller gives their memory back to the system.

## Proxies

Each Gateway gets its own proxies. The controller creates a ServiceAccount, a Deployment with two replicas, a Service and a PodDisruptionBudget for it, all named `windgap-<gateway>`.

- **Config arrives over a stream.** A proxy subscribes to the controller over gRPC. It receives the whole snapshot once, and after that only the listeners and routes that changed. A proxy that falls a few changes behind gets those changes, not the whole snapshot again. The stream is encrypted, and a proxy gets only the snapshot of its own Gateway: see [Security](security.md).
- **Route changes need no restart.** The proxy compiles a snapshot into a routing table and swaps it atomically, so requests in flight finish on the table they started with. For a change it compiles only the routes that arrived and builds the new table from the old one, so a change costs the same with ten routes and with ten thousand.
- **Certificates travel in the same snapshot** and are chosen by server name during the TLS handshake. A certificate change needs no restart either.
- **A change of listener ports rolls the proxies**, also when a ListenerSet brings the new port: Pingora binds its listeners at startup.
- **Traffic goes to pod IPs**, not to the Service's cluster IP.

### Threads and memory

- **One runtime for each CPU.** Each runtime has its own event loop, its own listening sockets and its own connections to the backends. The kernel spreads new connections over the runtimes, and a connection stays on the thread that took it, as in Envoy and NGINX. `WINDGAP_RUNTIMES` on the proxy container sets another number, and `WINDGAP_THREADS` the threads they share. With `WINDGAP_RUNTIMES=1` all threads share the work of every connection: one busy HTTP/2 connection can then use more than one core, and the proxy does less with few connections.
- **[mimalloc](https://github.com/microsoft/mimalloc) is the allocator.** The proxy serves more requests a second with it than with the C library's allocator.
- **Transparent huge pages are off for the proxy process.** With them the proxy held about twice the memory for the same throughput. `MIMALLOC_ALLOW_THP=2` on the proxy container turns them back on.
- **A client connection has a read buffer of 16 KiB**, one TLS record, unless the Gateway sets [another size](configuration.md#read-buffer).

## High availability

Losing a pod, of either kind, does not interrupt traffic.

**Controller.** The chart runs two replicas. Each one watches the cluster and serves config to the proxies. One of them holds a `Lease` and is the only one that writes status and the proxy Deployments. When the leader stops it gives the lease up and the other replica takes over within seconds; if it hangs or dies without warning, the other takes over when the lease runs out, in under 20 seconds. A proxy that loses its config stream reconnects to another replica.

**Controller health.** Each controller answers `/healthz` and `/readyz` on port 8081 (`--health-addr`). It is alive from the start, and ready once it serves config. A controller that waits, for example for a certificate Secret that is not there yet, stays not ready and is not restarted, while the replicas of the version before keep serving.

**Proxies keep serving without a controller.** They route with the last snapshot they received. What stops while no controller runs: route and certificate changes, status, and new proxy pods, which only become ready once they have a snapshot.

**Proxies.** Two replicas per Gateway by default, or an autoscaler (see [`WindgapParameters`](configuration.md#windgapparameters)), spread over nodes and zones when the cluster has them. A rolling update starts a new proxy before it stops an old one, and a PodDisruptionBudget lets node drains take one proxy of a Gateway at a time.

## Shutdown

A proxy that receives SIGTERM does this:

1. It reports not ready and keeps serving for `proxy.shutdown.delaySeconds` (default 5), so load balancers and kube-proxy stop sending it new connections. HTTP/1 responses carry `Connection: close` during this time.
2. It closes its listeners and idle connections, and tells HTTP/2 clients to go away.
3. It exits as soon as no request is in flight, or after `proxy.shutdown.drainTimeoutSeconds` (default 60). Requests still running at the timeout are dropped, which includes long-lived ones such as WebSockets.

The pod's termination grace period is set from these two values. If your load balancer takes longer than five seconds to take a target out, raise the delay.
