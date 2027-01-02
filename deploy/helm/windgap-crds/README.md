# Windgap CRDs

The custom resource definitions of [Windgap](https://github.com/windgap-dev/windgap), a Kubernetes Gateway API implementation written in Rust: the `WindgapParameters` CRD, which sets the proxies of a Gateway.

The CRD is a chart of its own so that `helm upgrade` updates it. Install and upgrade this chart before the `windgap` chart:

```sh
helm upgrade --install windgap-crds oci://ghcr.io/windgap-dev/charts/windgap-crds \
  --version <version> -n windgap-system --create-namespace
```

Removing the chart keeps the CRD, so your `WindgapParameters` are not deleted with it.

[Configuration](https://github.com/windgap-dev/windgap/blob/main/docs/configuration.md) describes the fields of `WindgapParameters`. Windgap is licensed under the Apache License 2.0.
