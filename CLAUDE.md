# Windgap

A Kubernetes Gateway API controller in Rust with a Pingora data plane. The crates are in `crates/`, the Helm charts in `deploy/helm`, the benchmark in `bench/`, the documentation in `README.md` and `docs/`.

## License: every change has to respect it

Windgap is licensed under Apache-2.0 and is published as source, as two container images and as Helm charts. Check each change against these rules before you finish it.

### Dependencies

- A new or updated crate must have a license on the `allow` list in `deny.toml`. Run `task deny` after every change to `Cargo.toml` or `Cargo.lock`.
- Do not add a license to the list on your own. A license that is not on it is the maintainer's decision: stop and ask, and say which crate needs it and why.
- Never propose a crate under GPL, AGPL, LGPL, SSPL, BUSL, the Elastic License, Commons Clause or "non-commercial" terms for anything that is compiled into the binaries. Weak copyleft such as MPL-2.0 is not on the list either: ask first.
- `about.toml` holds the same list as `deny.toml`. Change both together. Run `task licenses`: it fails when a crate has no accepted license or no license text.
- Crates come from crates.io only. A git or path dependency from outside the workspace needs the maintainer's decision.
- The Go module in `test/conformance` is test code and is not distributed. Keep it that way: nothing in the images or charts may depend on it.

### Code and text from elsewhere

- Do not copy code, configuration, dashboards or documentation from a source without a license. No license means all rights reserved, however public the repository is.
- The `howardjohn/gateway-api-bench` repository on GitHub has no license. The benchmark in `bench/` must never contain that project's code, scripts, manifests or dashboards. The published pages do not mention it: keep it that way.
- Code under Apache-2.0, MIT, BSD or ISC may be copied when it is worth it. Keep its copyright and license notice next to the copied code, say where it comes from, and add an attribution to `NOTICE` when the source has a NOTICE file or asks for one.
- Do not copy code under a copyleft license, also not as a "port" to Rust.
- Do not paste material that belongs to an employer or a customer: code, names, hostnames, internal documents.

### Files that must stay

- `LICENSE` is the unchanged Apache-2.0 text. Do not edit it.
- `NOTICE` names the project and its attributions. Add to it, never remove from it.
- `CONTRIBUTING.md` says that contributions are licensed under Apache-2.0. Keep that section.
- Every crate keeps `license.workspace = true`. A new crate gets it too.
- Both images carry `/licenses/LICENSE`, `/licenses/NOTICE` and `/licenses/THIRD-PARTY-LICENSES.txt`, written by the `licenses` stage of `deploy/Dockerfile`. A new image, or a new binary in an image, must carry them as well.
- An image that packs other software, such as a tool downloaded in a Dockerfile, must carry that software's license text and must only be published if its license allows redistribution.

### Names and claims

- Pingora is Cloudflare's. Windgap uses it as a library and is not affiliated with Cloudflare: keep that sentence in `README.md` and `NOTICE`. Use other projects' names only to say what Windgap works with or is compared to, never as part of Windgap's own name or in a way that suggests their approval. No logos of other projects.
- Documentation states what was measured or tested. Do not write that Windgap is used in production, certified, audited or endorsed unless the maintainer says so.
- Benchmark pages keep every gateway's results, also where Windgap is not first, and keep their disclaimer.

## Checks

```sh
task check      # format, clippy, tests
task deny       # dependency licenses, vulnerabilities and sources
task licenses   # license texts for the images, needs cargo-about
task crd        # after a change to the WindgapParameters types
task scan       # vulnerable dependencies, secrets, risky settings, needs trivy
task version    # the crates and both charts carry the same version, and the changelog describes it
task pins       # the files that repeat the Gateway API version or the Rust version agree, and each downloaded tool has its checksums
helm lint deploy/helm/windgap deploy/helm/windgap-crds
```

The dev cluster and the benchmark cluster use their own kubeconfig files, `.dev/kubeconfig` and `.bench/kubeconfig`. Never read or change `~/.kube/config`.

## Versions and releases

- One version for the crates, both charts and both images. Change it only with `task version:set -- X.Y.Z`, never by hand in one file.
- `RELEASING.md` says which number a change raises. A change that removes or renames a Helm value or a `WindgapParameters` field, or changes a default, is a breaking change: say so, and do not make one without the maintainer's decision.
- Workflows pin every action by commit, with the version in a comment, and tools by version and checksum. Renovate opens the pull requests for new versions of every dependency and tool: `docs/development.md` lists them. It leaves the checksum of a downloaded tool: `task pins:checksums` writes it. After a change to `.github/`, run `actionlint` and `zizmor --offline .github`. `actionlint` checks the scripts inside the workflows only when `shellcheck` is installed: CI has it.
- The Gateway API version and the Rust version are written in more than one file: `docs/development.md` lists them. Raise every copy in one pull request, and add a new copy to `deploy/pins.sh`.
- Never push a tag or publish anything. Releases are the maintainer's to start.

## Pull requests

- The title is `type(scope): description`, with the types and scopes of `CONTRIBUTING.md`. It becomes the commit on `main`. A breaking change has `!` before the colon.
- A branch in this repository is `type/short-description`, a release `release/X.Y.Z`. A ruleset refuses other names.
- Do not set `feature`, `bug`, `breaking`, `dependencies`, `security` or `skip-changelog` by hand: the `Label` workflow sets them from the title. It cannot label a pull request from a fork or one that only Dependabot has touched: there a maintainer sets what the title asks for.
- A pull request from a fork has to close an issue. A branch of this repository needs none.
- `.github/scripts/pull-request.sh` holds these rules. When a rule changes, change the script, `CONTRIBUTING.md` and the branch ruleset together.
- After a change to a shell script, run `shellcheck -x -P SCRIPTDIR .github/scripts/*.sh deploy/*.sh bench/*.sh`.

## Conventions

- Comments say what the code is for, in a line or two. No history in comments.
- A change that users notice adds a line under `Unreleased` in `CHANGELOG.md`. A breaking change goes under `### Breaking changes` there, with what to change to upgrade. `task version:set` moves the lines under the new version: do not move them by hand.
- A change in behaviour updates the page in `docs/` that describes it. `README.md` stays short: detail goes to `docs/`.
- Raw benchmark output in `bench/results/` is not committed. `bench/RESULTS.md` and the charts in `docs/images/` are the published results. The charts come from the numbers in `bench/charts.py`: change those with the tables and run `task bench:charts`.
