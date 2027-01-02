# Windgap

[Windgap](https://github.com/windgap-dev/windgap) is a Kubernetes [Gateway API](https://gateway-api.sigs.k8s.io/) implementation written in Rust, with a data plane built on [Pingora](https://github.com/cloudflare/pingora).

This chart installs the controller and a GatewayClass named `windgap`. The controller creates the proxies, one Deployment for each Gateway.

## Install

The cluster needs the Gateway API CRDs of the standard channel: [Install](https://github.com/windgap-dev/windgap/blob/main/docs/install.md#install-in-a-cluster) names the version and has the command. It also needs the `windgap-crds` chart, which holds the `WindgapParameters` CRD. Install and upgrade `windgap-crds` before this chart:

```sh
helm upgrade --install windgap-crds oci://ghcr.io/windgap-dev/charts/windgap-crds \
  --version <version> -n windgap-system --create-namespace
helm upgrade --install windgap oci://ghcr.io/windgap-dev/charts/windgap \
  --version <version> -n windgap-system
```

A chart installs the images of its own version, for `linux/amd64` and `linux/arm64`: `ghcr.io/windgap-dev/windgap-controller` and `ghcr.io/windgap-dev/windgap-proxy`.

## Configure

`values.yaml` describes every value. The proxies of a Gateway are set with a `WindgapParameters` resource: replicas or autoscaling, resources, timeouts, limits and Service settings.

- [Install](https://github.com/windgap-dev/windgap/blob/main/docs/install.md): a first Gateway and route
- [Configuration](https://github.com/windgap-dev/windgap/blob/main/docs/configuration.md): the Helm values and `WindgapParameters`
- [Gateway API support](https://github.com/windgap-dev/windgap/blob/main/docs/gateway-api.md): what is supported and the conformance results
- [Changelog](https://github.com/windgap-dev/windgap/blob/main/CHANGELOG.md): what each version changed, and how to upgrade over a breaking change

## Signatures

The charts and the images are signed with cosign. [RELEASING.md](https://github.com/windgap-dev/windgap/blob/main/RELEASING.md#checking-a-signature) has the commands to check a signature.

## License

Windgap is licensed under the Apache License 2.0. It uses Pingora as a library and is not affiliated with Cloudflare.
