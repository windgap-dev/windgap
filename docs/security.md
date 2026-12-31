# Security

How Windgap protects the configuration it carries, who can change its proxies, and the limits to know when you plan a deployment.

To report a vulnerability, follow [SECURITY.md](../SECURITY.md).

## The config stream

The snapshot a proxy receives holds the private keys of its Gateway's certificates, so the stream is treated as secret.

- **It is encrypted.** TLS 1.3 on port 18000. The controller keeps a CA and a certificate of its own in the Secret `<release>-config-tls`: the certificate lasts 90 days and is renewed 30 days before its end, with no restart. The proxies get the CA from the controller. A new CA, every ten years or after someone deletes the Secret, rolls the proxies.
- **Each proxy proves which Gateway it belongs to.** The proxies of a Gateway run under a ServiceAccount of their own, `windgap-<gateway>`. They send a token of that account made for the audience `windgap-config`, valid for an hour and renewed by the kubelet. The controller checks it with the API server (`TokenReview`) and serves only the snapshot of the Gateway with that name in that namespace. The token must also belong to a pod of that Gateway's proxy Deployment, see below. The token is of no use against the Kubernetes API, the account has no rights there, and no API token is mounted in the pod.
- **The token must belong to a proxy pod.** A service account token from the kubelet names the pod it was made for. The controller reads that pod and follows its owners: it must run under the Gateway's account and be owned by a ReplicaSet that is owned by the Deployment `windgap-<gateway>` the controller created. A pod that someone started under the same account is refused, and so is a token that names no pod, such as one from `kubectl create token`. For this the controller reads Pods and ReplicaSets where it reads Gateways.
- **A stream ends after 30 minutes** (`controller.configStream.maxAgeSeconds`) and the proxy subscribes again with a fresh token. A deleted account loses its stream by then. A proxy that cannot subscribe keeps serving its last snapshot.
- **A NetworkPolicy lets only proxy pods reach the port**, where the cluster's network plugin enforces policies.

| Helm value | Default | Meaning |
|---|---|---|
| `controller.configStream.tls.existingSecret` | empty | A Secret of your own in the release namespace, for example from cert-manager, with `tls.crt`, `tls.key` and `ca.crt`. The certificate must be for `<release>-controller.<namespace>.svc`. The controller then needs no right to write Secrets |
| `controller.configStream.maxAgeSeconds` | 1800 | Keep it under an hour, the life of a token |
| `controller.configStream.insecure` | `false` | `true` turns encryption and the token check off. For local experiments only |
| `networkPolicy.enabled` | `true` | The NetworkPolicy above |

## Who can change the proxies

`image` and `overlays` in a `WindgapParameters` can run any container in a proxy pod, next to the certificates' keys. Whoever may write `WindgapParameters` in a namespace has that power over the Gateways there.

| `controller.allowImageAndOverlays` | Meaning |
|---|---|
| `Everywhere` (default) | Any `WindgapParameters` may set them |
| `ClassOnly` | Only the one a GatewayClass points at, such as the chart's defaults |
| `Never` | None may |

A `WindgapParameters` that sets them where it may not is refused: the Gateway shows `Accepted: False` with reason `InvalidParameters`. Its proxies keep running as they were, so switching the value does not remove a container that is already there. Find such Gateways by their status and fix their parameters.

The chart adds two roles, `<release>-parameters-view` and `<release>-parameters-edit`. By default they are part of the cluster's `view`, `edit` and `admin` roles. Set `rbac.aggregateRoles: false` to hand them out yourself.

## What the controller can reach

By default the controller works in every namespace, and so it can read every Secret in the cluster: it watches only those of type `kubernetes.io/tls`, but Kubernetes cannot limit access by type.

```yaml
watchNamespaces: [team-a, team-b]
```

With this value the controller gets a Role in each listed namespace and in its own, and nothing elsewhere. It ignores Gateways, routes, backends and certificates in other namespaces. Cluster-wide it keeps only reading GatewayClasses and Namespaces, and checking tokens. The namespaces must exist before the install. Delete a namespace's Gateways before you take it off the list: the controller cannot clean up where it has no rights.

## Pods

Controller and proxies run as a non-root user with a read-only root filesystem, no Linux capabilities, no privilege escalation and the runtime's default seccomp profile.

## Dependencies and images

- CI runs [`cargo deny`](https://github.com/EmbarkStudios/cargo-deny) on every change and once a day: known vulnerabilities, licenses, and crates from unknown sources fail the build. The rules are in [`deny.toml`](../deny.toml).
- GitHub Actions are pinned by commit and the Dockerfiles' base images by digest. Renovate proposes the updates: a week after a version comes out, and right away when the version fixes a security alert.
- [Trivy](https://github.com/aquasecurity/trivy) scans every change for vulnerable dependencies, secrets, and risky settings in the Dockerfiles and charts, and scans the built images. The images of the latest release are scanned again every week. The exceptions are in [`.trivyignore.yaml`](../.trivyignore.yaml), each with its reason.
- [CodeQL](https://codeql.github.com) analyses the Rust code and the workflows, and [zizmor](https://github.com/zizmorcore/zizmor) checks the workflows for patterns that leak a token.
- The binaries carry the list of the crates they were built from ([cargo-auditable](https://github.com/rust-secure-code/cargo-auditable)), so an image scanner finds a vulnerable dependency in an image you run.
- A version tag builds the images and charts, attaches an SBOM and build provenance to the images, and signs them with [cosign](https://github.com/sigstore/cosign) ([`release.yml`](../.github/workflows/release.yml)).
- Each image carries Windgap's license and the license texts of everything compiled into it, in `/licenses`.

## Limits to know

- **The pod check narrows who can read a Gateway's snapshot, it does not close the question.** Whoever may create tokens for the account `windgap-<gateway>` (`serviceaccounts/token`) can make one that names a running proxy pod, and the controller accepts it. Whoever may create pods there can still try a pod with made-up owners: Kubernetes deletes such a pod within moments, but it is a race. And as in every cluster, creating pods in a namespace is close to reading its Secrets. Treat a Gateway's namespace as one trust zone, which includes a certificate from another namespace that a `ReferenceGrant` lets the Gateway use.
- **A token that was valid is trusted for up to 60 seconds** before the controller asks the API server again, and an open stream lasts until its maximum age.
- **The proxy shows no client certificate.** Its identity is the token alone.
- **Proxies are not limited in what they can connect to.** They need to reach any backend pod.
- **Request bodies and client connections are not limited until you set a limit.** See [Limits](configuration.md#limits) for the three settings and for what Pingora limits by itself.
