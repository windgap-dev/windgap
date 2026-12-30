# Install

## Try it locally

You need Docker, [k3d](https://k3d.io), `kubectl`, Helm and [Task](https://taskfile.dev). From a checkout of this repository:

```sh
task dev:deploy        # creates a k3d cluster, builds the images, installs the charts
task dev:smoke         # applies examples/quickstart.yaml and sends a request
task dev:smoke:https   # applies examples/https.yaml with a self-signed certificate and sends a request
kubectl apply -f examples/parameters.yaml   # autoscaling for the quickstart Gateway
task dev:down          # deletes the cluster
```

The dev cluster uses its own kubeconfig in `.dev/kubeconfig`. The tasks never read or change `~/.kube/config`. To use `kubectl` against it yourself:

```sh
export KUBECONFIG=$PWD/.dev/kubeconfig
kubectl get gateway,httproute
```

## Install in a cluster

The cluster needs the Gateway API v1.7 CRDs, standard channel:

```sh
kubectl apply --server-side -f https://github.com/kubernetes-sigs/gateway-api/releases/download/v1.7.1/standard-install.yaml
```

Windgap is two Helm charts. Install a [release](../RELEASING.md) from the GitHub Container Registry:

```sh
helm upgrade --install windgap-crds oci://ghcr.io/windgap-dev/charts/windgap-crds \
  --version <version> -n windgap-system --create-namespace
helm upgrade --install windgap oci://ghcr.io/windgap-dev/charts/windgap \
  --version <version> -n windgap-system
```

- **`windgap-crds` holds the `WindgapParameters` CRD.** It is a chart of its own, so that `helm upgrade` updates the CRD. Install and upgrade it before the main chart. Removing it keeps the CRD, so your `WindgapParameters` are not deleted with it.
- **`windgap` installs the controller** and a GatewayClass named `windgap`. The proxies are created by the controller, one Deployment for each Gateway.
- **A chart installs the images of its own version**, for `linux/amd64` and `linux/arm64`: `ghcr.io/windgap-dev/windgap-controller` and `ghcr.io/windgap-dev/windgap-proxy`.

### Check what you install

Images and charts are signed with [cosign](https://github.com/sigstore/cosign), and each image carries an SBOM and build provenance. [RELEASING.md](../RELEASING.md#checking-a-signature) has the commands.

### From a checkout

To run your own build, build the images, push them to a registry your cluster can pull from, and install the charts from the repository:

```sh
task images   # windgap-controller:<version> and windgap-proxy:<version>
helm upgrade --install windgap-crds deploy/helm/windgap-crds -n windgap-system --create-namespace
helm upgrade --install windgap deploy/helm/windgap -n windgap-system \
  --set controller.image.repository=<registry>/windgap-controller \
  --set proxy.image.repository=<registry>/windgap-proxy
```

## Your first Gateway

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

The controller starts two proxies for `edge` and a Service of type `LoadBalancer` in front of them. `kubectl get gateway edge` shows the address once the Gateway is programmed. Complete examples, with a backend, are in [`examples/`](../examples).

Next: [what Windgap supports](gateway-api.md) and [how to configure it](configuration.md).
