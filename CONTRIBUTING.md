# Contributing to Windgap

Thank you for helping. Bug reports, ideas, documentation and code are all welcome.

## Issues

The forms for a new issue ask for what is needed:

- **A bug:** say what you did, what you expected and what happened. The manifests of the Gateway and routes, the status of those resources and the logs of the controller and proxy usually show the cause.
- **A feature:** describe the use case first. For a Gateway API feature, link the part of the specification.
- **A security problem:** do not open an issue. Follow [SECURITY.md](SECURITY.md).

## Start with an issue

**A pull request from a fork has to close an issue.** Open one for the change, or pick one that exists, and write `Closes #123` in the description of the pull request. CI fails without it.

- It holds for every change. For a small one, the issue can be a single line.
- It lets the design be agreed before the work is done, and keeps the discussion in one place. For a larger change, wait for a maintainer's answer on the issue before you write the code.
- Maintainers work on branches of this repository and need no issue.

## Changing the code

[docs/development.md](docs/development.md) describes the tools you need, the tests and the layout of the repository. In short:

```sh
task check      # format, clippy and tests
task deny       # dependency licenses, vulnerabilities and sources
task dev:deploy && task dev:smoke   # a local k3d cluster with your change
task conformance                    # the Gateway API conformance suite
```

## Pull requests

**The title** follows [Conventional Commits](https://www.conventionalcommits.org): `type(scope): description`. Pull requests are squashed, so the title becomes the one commit on `main`.

```
feat: support GRPCRoute
fix(proxy): close idle backend connections after a reload
fix(chart)!: remove a deprecated value
docs: explain the access log fields
```

| Type | For | In the release notes |
|---|---|---|
| `feat` | Something new for users | Features |
| `fix` | A bug fix | Fixes |
| `docs`, `test`, `ci`, `build`, `refactor`, `perf`, `chore`, `revert` | Everything else | Other changes |

- **A breaking change has `!` before the colon.** [RELEASING.md](RELEASING.md) says what counts as one.
- **The scope is optional**, in lower case: the part that changes, such as `proxy`, `controller`, `chart` or `bench`. Three scopes have a meaning: `deps` for a dependency update, `security` for a security fix and `release` for a release.
- **The description** says what the change does, in at most 72 characters for the whole title, with no period at the end.
- **The labels come from the title.** The `Label` workflow sets `feature`, `bug`, `breaking`, `dependencies`, `security` and `skip-changelog`: do not set them by hand. It cannot label a pull request from a fork: a maintainer sets those labels in the review. They sort the release notes and decide the next version number.

**The branch** in this repository is named `type/short-description`, with the same types and in lower case: `feat/grpc-route`, `fix/142-idle-connections`. A release uses `release/1.4.2`. GitHub refuses other names. A branch in your fork can have any name.

**The change itself:**

- **One change in one pull request.** A fix and an unrelated cleanup are two.
- **Tests come with the change.** Routing logic is tested in `windgap-core`, translation in `windgap-controller`, and behaviour on the wire in `crates/windgap-proxy/src/e2e.rs`.
- **Documentation comes with the change.** A change in behaviour updates the page in `docs/` that describes it. After a change to the `WindgapParameters` types, run `task crd`.
- **The changelog comes with the change.** A change that users notice adds a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md). A breaking change also says what to change to upgrade.
- **`task check` passes**, and `task deny` after a change to the dependencies.
- **Conformance stays green.** A change to routing, status or the proxies should pass `task conformance`.

**An AI review** by [CodeRabbit](https://www.coderabbit.ai) may comment on your pull request. Its comments are advice: answer the ones that are right and say why for the ones that are not. The review of a maintainer decides.

## License

Windgap is licensed under the [Apache License 2.0](LICENSE). By contributing you agree that your contribution is licensed under the same license, as section 5 of the license says.

- **Contribute only what you have the right to contribute**: your own work, or work whose license allows it.
- **A new dependency needs a license on the list in [`deny.toml`](deny.toml).** A license that is not on it needs a maintainer's decision: say so in the pull request.
- **Code copied from another project keeps its copyright and license notice**, and its license must be compatible with Apache-2.0. Code without a license cannot be used.

More in [docs/development.md](docs/development.md#licensing).
