#!/usr/bin/env bash
# Installs the Gateway API CRDs, LoadBalancer addresses and the gateways under
# test into the cluster of $KUBECONFIG. Every gateway keeps its defaults,
# except that resource limits and autoscaling are off and each runs one
# controller and one proxy.
#
#   install.sh base      CRDs and LoadBalancer addresses
#   install.sh <name>    one gateway: agentgateway envoy-gateway istio kgateway nginx traefik windgap
#   install.sh gateways  the Gateway of each installed implementation
#   install.sh restart   new pods for every controller and proxy, so a test starts from idle memory
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
: "${KUBECONFIG:?set KUBECONFIG to the benchmark cluster}"
: "${CLUSTER:=windgap-bench}"
set -a
# shellcheck source=versions.env
. "$here/versions.env"
set +a

base() {
  kubectl apply --server-side -f \
    "https://github.com/kubernetes-sigs/gateway-api/releases/download/${GATEWAY_API_VERSION}/experimental-install.yaml"

  # k3d's own load balancer serves one Service per port, and every Gateway
  # here listens on 80. MetalLB gives each its own address from the cluster's
  # Docker network.
  kubectl apply -f "https://raw.githubusercontent.com/metallb/metallb/${METALLB_VERSION}/config/manifests/metallb-native.yaml"
  kubectl -n metallb-system rollout status deployment/controller --timeout=180s
  local subnet prefix
  subnet=$(docker network inspect "k3d-${CLUSTER}" -f '{{range .IPAM.Config}}{{.Subnet}} {{end}}' | tr ' ' '\n' | awk '/\./ && !found { print; found = 1 }')
  prefix=$(echo "$subnet" | cut -d. -f1-2)
  until kubectl apply -f - <<YAML
apiVersion: metallb.io/v1beta1
kind: IPAddressPool
metadata:
  name: bench
  namespace: metallb-system
spec:
  addresses: ["${prefix}.200.1-${prefix}.200.250"]
---
apiVersion: metallb.io/v1beta1
kind: L2Advertisement
metadata:
  name: bench
  namespace: metallb-system
YAML
  do sleep 3; done
}

agentgateway() {
  helm upgrade -i --create-namespace -n agentgateway-system agentgateway-crds \
    --version "$AGENTGATEWAY_VERSION" oci://cr.agentgateway.dev/charts/agentgateway-crds --wait
  helm upgrade -i -n agentgateway-system agentgateway \
    --version "$AGENTGATEWAY_VERSION" oci://cr.agentgateway.dev/charts/agentgateway --wait
}

envoy-gateway() {
  # Only Envoy Gateway's own CRDs: its chart carries a Gateway API version too.
  helm template eg-crds oci://docker.io/envoyproxy/gateway-crds-helm --version "$ENVOY_GATEWAY_VERSION" \
    --set crds.gatewayAPI.enabled=false --set crds.envoyGateway.enabled=true | kubectl apply --server-side -f -
  # The proxy runs in the Gateway's namespace, as with the other gateways.
  helm upgrade -i --create-namespace -n envoy-gateway-system eg \
    --version "$ENVOY_GATEWAY_VERSION" oci://docker.io/envoyproxy/gateway-helm --skip-crds --wait \
    --set config.envoyGateway.provider.kubernetes.deploy.type=GatewayNamespace \
    --set deployment.envoyGateway.resources.limits.memory=null
}

istio() {
  helm upgrade -i --create-namespace -n istio-system istiod \
    --version "$ISTIO_VERSION" oci://ghcr.io/istio/release/charts/istiod --wait -f - <<YAML
global:
  proxy:
    resources:
      limits: null
autoscaleEnabled: false
YAML
}

kgateway() {
  helm upgrade -i --create-namespace -n kgateway-system kgateway-crds \
    --version "$KGATEWAY_VERSION" oci://cr.kgateway.dev/kgateway-dev/charts/kgateway-crds --wait
  helm upgrade -i -n kgateway-system kgateway \
    --version "$KGATEWAY_VERSION" oci://cr.kgateway.dev/kgateway-dev/charts/kgateway --wait
}

nginx() {
  helm upgrade -i --create-namespace -n nginx-system nginx \
    --version "$NGINX_GATEWAY_FABRIC_VERSION" oci://ghcr.io/nginx/charts/nginx-gateway-fabric --wait
}

traefik() {
  # Traefik's own Gateway is off: the benchmark makes one, like for the others.
  helm upgrade -i --create-namespace -n traefik-system traefik \
    --version "$TRAEFIK_CHART_VERSION" --repo https://traefik.github.io/charts traefik --wait -f - <<YAML
providers:
  kubernetesGateway:
    enabled: true
gateway:
  enabled: false
ports:
  web:
    port: 80
podSecurityContext:
  sysctls:
    - name: net.ipv4.ip_unprivileged_port_start
      value: "0"
YAML
}

windgap() {
  local version=${WINDGAP_VERSION:-0.0.1}
  (cd "$root" \
    && docker build -q -f deploy/Dockerfile --target controller -t "windgap-controller:$version" . \
    && docker build -q -f deploy/Dockerfile --target proxy -t "windgap-proxy:$version" .)
  k3d image import -c "$CLUSTER" "windgap-controller:$version" "windgap-proxy:$version"
  helm upgrade -i --create-namespace -n windgap-system windgap-crds "$root/deploy/helm/windgap-crds" --wait
  helm upgrade -i -n windgap-system windgap "$root/deploy/helm/windgap" --reset-values --wait \
    --set controller.replicas=1 --set controller.resources.limits=null --set proxy.replicas=1 \
    --set controller.image.repository=windgap-controller --set proxy.image.repository=windgap-proxy
  kubectl -n windgap-system rollout restart deployment/windgap-controller
  kubectl -n windgap-system rollout status deployment/windgap-controller --timeout=120s
}

gateways() {
  # One Gateway per implementation, in a namespace of its own, for the ones
  # whose GatewayClass exists.
  local name class namespace
  while read -r name class namespace; do
    if [ "$name" = envoy-gateway ]; then
      kubectl apply -f - <<YAML
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata:
  name: envoy-gateway
spec:
  controllerName: gateway.envoyproxy.io/gatewayclass-controller
YAML
    fi
    kubectl get gatewayclass "$class" >/dev/null 2>&1 || { echo "no GatewayClass $class, skipping $name"; continue; }
    kubectl create namespace "$namespace" --dry-run=client -o yaml | kubectl apply -f -
    kubectl apply -f - <<YAML
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata:
  name: ${name}
  namespace: ${namespace}
spec:
  gatewayClassName: ${class}
  # For the ListenerSet test: tenants add listeners from their own namespaces.
  allowedListeners:
    namespaces:
      from: All
  listeners:
    - name: http
      port: 80
      protocol: HTTP
      allowedRoutes:
        namespaces:
          from: All
YAML
  done <<LIST
agentgateway agentgateway agentgateway
envoy-gateway envoy-gateway envoy
istio istio istio
kgateway kgateway kgateway
nginx nginx nginx
traefik traefik traefik
windgap windgap windgap
LIST
  kubectl get gateway --all-namespaces
}

restart() {
  local namespace
  for namespace in agentgateway-system envoy-gateway-system istio-system kgateway-system nginx-system windgap-system \
    agentgateway envoy istio kgateway nginx windgap traefik-system; do
    kubectl get namespace "$namespace" >/dev/null 2>&1 || continue
    kubectl -n "$namespace" rollout restart deployment >/dev/null
    kubectl -n "$namespace" rollout status deployment --timeout=300s >/dev/null
  done
  kubectl wait gateway --all --all-namespaces --for=condition=Programmed --timeout=300s
  # Leader elections and first syncs.
  sleep 45
}

for step in "$@"; do
  case "$step" in
    base | agentgateway | envoy-gateway | istio | kgateway | nginx | traefik | windgap | gateways | restart) "$step" ;;
    all) base; agentgateway; envoy-gateway; istio; kgateway; nginx; traefik; windgap; gateways ;;
    *) echo "unknown step: $step" >&2; exit 2 ;;
  esac
done
