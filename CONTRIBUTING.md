# Contributing to Windgap

Thank you for helping. Bug reports, ideas, documentation and code are all welcome.

## Issues

- **A bug:** say what you did, what you expected and what happened. The manifests of the Gateway and routes, the status of those resources and the logs of the controller and proxy usually show the cause.
- **A feature:** describe the use case first. For a Gateway API feature, link the part of the specification.
- **A security problem:** do not open an issue. Follow [SECURITY.md](SECURITY.md).

## Changing the code

[docs/development.md](docs/development.md) describes the tools you need, the tests and the layout of the repository. In short:

```sh
task check      # format, clippy and tests
task deny       # dependency licenses, vulnerabilities and sources
task dev:deploy && task dev:smoke   # a local k3d cluster with your change
task conformance                    # the Gateway API conformance suite
```

For a larger change, open an issue before you write it, so the design can be agreed first.

## Pull requests

- **One change in one pull request.** A fix and an unrelated cleanup are two.
- **Tests come with the change.** Routing logic is tested in `windgap-core`, translation in `windgap-controller`, and behaviour on the wire in `crates/windgap-proxy/src/e2e.rs`.
- **Documentation comes with the change.** A change in behaviour updates the page in `docs/` that describes it. After a change to the `WindgapParameters` types, run `task crd`.
- **The changelog comes with the change.** A change that users notice adds a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md). A breaking change also says what to change to upgrade.
- **`task check` passes**, and `task deny` after a change to the dependencies.
- **A label says what kind of change it is:** `breaking`, `feature`, `bug`, `security` or `dependencies`. The labels sort the release notes and decide the next version number, as [RELEASING.md](RELEASING.md) describes.
- **Conformance stays green.** A change to routing, status or the proxies should pass `task conformance`.

## License

Windgap is licensed under the [Apache License 2.0](LICENSE). By contributing you agree that your contribution is licensed under the same license, as section 5 of the license says.

- **Contribute only what you have the right to contribute**: your own work, or work whose license allows it.
- **A new dependency needs a license on the list in [`deny.toml`](deny.toml).** A license that is not on it needs a maintainer's decision: say so in the pull request.
- **Code copied from another project keeps its copyright and license notice**, and its license must be compatible with Apache-2.0. Code without a license cannot be used.

More in [docs/development.md](docs/development.md#licensing).
