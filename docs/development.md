# Development

You need Rust (the version in `rust-toolchain.toml`, installed by rustup on first use) and CMake.

```sh
task check        # format check, clippy, tests
task deny         # dependency rules in deny.toml, needs cargo-deny
task licenses     # license texts of the dependencies, as the image build collects them, needs cargo-about
task scan         # vulnerable dependencies, secrets and risky settings, needs trivy
task version      # the version, and that the crates and both charts carry it
task pins         # the files that repeat the Gateway API version or the Rust version agree, and each downloaded tool has its checksums
task crd          # rewrites the WindgapParameters CRD in the CRD chart after a change to its Rust types
cargo test -p windgap-core
```

## Continuous integration

| Workflow | When | What it does |
|---|---|---|
| [`ci.yml`](../.github/workflows/ci.yml) | Every pull request and push to `main`, and once a day | Format, clippy and tests on amd64 and arm64, chart lint, the check of the version and the changelog, a check of the workflows and the shell scripts, the cluster tests with the conformance suite, a scan of the built images, and `cargo deny`. The image build reads the layer with the compiled dependencies from the cache of GitHub Actions, which the runs on `main` write |
| [`security.yml`](../.github/workflows/security.yml) | Every pull request and push to `main`, and once a week | Trivy on the repository, CodeQL, a review of new dependencies, the OpenSSF Scorecard, and a scan of the released images |
| [`coverage.yml`](../.github/workflows/coverage.yml) | Every pull request from a branch of this repository and every push to `main` | The tests of the crates in `crates/` again, built to count the lines they run, and the upload of that report to GitHub. A comment on the pull request compares its line coverage with `main`. See [Coverage](#coverage) |
| [`pull-request.yml`](../.github/workflows/pull-request.yml) | Every pull request, also when its title or description changes | The title, the branch name and, from a fork, the linked issue, as [CONTRIBUTING.md](../CONTRIBUTING.md#pull-requests) asks |
| [`label.yml`](../.github/workflows/label.yml) | Every pull request from a branch of this repository, also when its title changes | The labels that the title asks for |
| [`release.yml`](../.github/workflows/release.yml) | A version tag | Everything in `ci.yml` while the images build, then the version tags, the signatures, the charts and the GitHub release. See [RELEASING.md](../RELEASING.md) |

## Dependency updates

[Renovate](https://docs.renovatebot.com) opens the pull requests for new versions, once a week and a week after a version comes out ([`.github/renovate.json5`](../.github/renovate.json5)). A version that fixes a security alert of GitHub does not wait: its pull request opens right away, with the title `fix(security): ...`.

| What | Pinned in | Pull request |
|---|---|---|
| Crates | `Cargo.toml`, `Cargo.lock` | One for all minor and patch versions, one for each major version |
| Rust | `rust-toolchain.toml`, and the `rust` image in `deploy/Dockerfile` and `bench/Dockerfile` | One for all copies |
| Gateway API | Both modules in `test/conformance/go.mod`, the CRDs in [install.md](install.md), and the tested version in `README.md` and [gateway-api.md](gateway-api.md). `task dev:up` reads it from `go.mod` | One for all copies |
| Actions | The workflows, by commit | One for all |
| Base images | The Dockerfiles, by digest | One for all rebuilt images, one for each new version |
| k3d and Task, with a checksum each | `.github/workflows/ci.yml` | One for each tool |
| `cargo-llvm-cov`, with a checksum | `.github/workflows/coverage.yml` | One |
| Trivy, with a checksum for each platform | `.github/actions/trivy/action.yml` | One |
| `cargo-auditable`, `cargo-chef` and `cargo-about`, with a checksum for each platform | `deploy/Dockerfile` | One for each tool |
| `actionlint` and `zizmor` | `.github/workflows/ci.yml` | One for each tool |

`task pins` fails when the copies of the Rust version or of the Gateway API version disagree, or when a downloaded tool has no checksum. CI runs it.

Two kinds of pull request need a hand:

- **A tool with a checksum.** Renovate raises the version and leaves the checksums, so the download fails. On its branch, run `task pins:checksums` and push the result: it downloads each tool at the version its file names and writes the checksum of the download. Read the difference before you push it: the command trusts what the release serves at that moment.
- **Gateway API.** The `cluster` job prints the conformance report. Compare its numbers of passed tests with `README.md` and [gateway-api.md](gateway-api.md), and correct them in the pull request when they changed.

A new tool that is downloaded gets a `# renovate:` comment above its version, like the others, and a line in `deploy/pins.sh`.

Nothing raises the versions in `bench/versions.env` or the Fortio image in `bench/Dockerfile`: they are the ones the published benchmark ran with, and change when the benchmark runs again.

## Tests

`cargo test --workspace` needs no cluster and no network.

| Where | What it checks |
|---|---|
| `windgap-core` | Route matching and precedence, the listener a request is for where listeners share a port, path expressions, hostnames, backend choice, the wait between tries, and patches: a random run of changes patches to the same snapshot, and a table made from the one before is the table of the new snapshot |
| `windgap-proto` | The snapshot and a patch survive the trip over the wire, and bad input is rejected |
| `windgap-controller` | Translation of Gateway API resources, ListenerSets included; that a pass which keeps results gives what a fresh one gives, and so does a random run of passes over changes only; status and what is still to write; when freed memory goes back to the system; `WindgapParameters`; the generated resources and when they are applied again; the config server, what it sends whole and what as one patch or several, its certificate, and the token and pod check against a fake API server |
| `windgap-controller`, `src/chart.rs` | The chart as Helm renders it: the controller's rights with and without `watchNamespaces`, the NetworkPolicy, the pod's security settings. These tests need `helm`; without it they check nothing, except in CI, where they fail |
| `windgap-proxy`, `src/e2e.rs` | The real proxy inside the test, with backends and clients on loopback: routing, request and response header changes, redirects, rewrites, CORS, mirrors, route and Gateway timeouts, retries, HTTP/2 with and without TLS, WebSockets, the probes, an HTTPS listener, listeners that share a port and the `421` between them, the access log's lines, several runtimes on the same ports, requests larger than the read buffer, and the limits for bodies, heads and connections |
| `windgap-proxy`, `tests/shutdown.rs` | The proxy binary as a process: it gets its config from a fake controller, and on SIGTERM it lets the requests of every runtime finish and exits. On Linux, that it runs without transparent huge pages |

The rest needs a cluster, and CI has one. Its `cluster` job creates a k3d cluster and runs what you can run yourself:

| Task | What it checks |
|---|---|
| `task dev:deploy` | The images build, the charts install, the controllers become ready. CI builds the images itself, to use its cache, and runs the second half as `task dev:install` |
| `task dev:smoke`, `task dev:smoke:https` | A request through a Gateway of the installed chart, over HTTP and HTTPS |
| `task dev:smoke:security` | A pod made by hand under a Gateway's account is refused by the controller, and one without the proxies' labels does not reach it |
| `task conformance` | The upstream suite: the controller's status and the proxies' behaviour |

## Conformance

```sh
task conformance                    # the upstream suite, HTTP profile, as a pod in the dev cluster
task conformance -- -run-test=HTTPRouteWeight
```

The suite runs as a pod because it sends requests to Gateway addresses, which are reachable only inside the cluster network. The task switches the proxy Services to `ClusterIP`; `task dev:deploy` switches them back.

`ListenerSet` is claimed only where the cluster has the kind. The suite skips the tests of the features Windgap does not claim.

## Coverage

The `Coverage` workflow measures which lines the tests run and uploads the report to GitHub. GitHub shows it under the repository's "Security and quality" tab, and a comment on a pull request compares its line coverage with `main`. A pull request from a fork gets no report: it has no right to upload one.

To see the lines yourself, with [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov):

```sh
rustup component add llvm-tools
cargo install cargo-llvm-cov --locked
cargo llvm-cov --workspace --exclude windgap-bench --html    # the report is in target/llvm-cov/html
```

The number is for the crates in `crates/`, and says what `cargo test` runs of them. The tests that need a cluster, the conformance suite among them, are not part of it, and neither is the benchmark tool.

## Benchmark

`bench/` compares Windgap with six other Gateway API implementations in one cluster. How to run it is in [bench/README.md](../bench/README.md), the results in [bench/RESULTS.md](../bench/RESULTS.md).

## Layout

| Path | Contents |
|---|---|
| `proto/` | The config contract between controller and proxy |
| `crates/windgap-core` | Snapshot model, route matching, backend choice. No Pingora or Kubernetes dependency |
| `crates/windgap-proto` | Generated gRPC code and its conversion to the core model |
| `crates/windgap-controller` | Watches, translation, status, the `WindgapParameters` type, the per-Gateway deployer, and the config server with its certificate and token check, and the health endpoints |
| `crates/windgap-proxy` | The Pingora data plane |
| `deploy/` | Dockerfile and two Helm charts: `windgap-crds` and `windgap` |
| `examples/` | Manifests to try |
| `test/conformance` | Runner for the upstream Gateway API conformance suite. Run with `task conformance` |
| `bench/` | The benchmark against other gateways: its tool (`windgap-bench`), install script and results |

Routing decisions live in `windgap-core` so they can be tested without a proxy or a cluster, and so the proxy framework stays replaceable.

## Licensing

Windgap is licensed under the [Apache License 2.0](../LICENSE), and contributions are accepted under the same license.

- **Dependencies need a license on the list in [`deny.toml`](../deny.toml).** `task deny` checks it, and so does CI. The same list is in [`about.toml`](../about.toml), which the image build uses to collect the license texts of everything compiled into the binaries. `task licenses` runs that step on its own.
- **Code from elsewhere needs a compatible license** and keeps its copyright and license notices. Code without a license cannot be used.
- **[`NOTICE`](../NOTICE) travels with the code** and with the images.
