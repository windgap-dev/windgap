# Releasing Windgap

## One version for everything

The repository is released as a whole. One version number is carried by:

| What | Where it is published |
|---|---|
| The images `windgap-controller` and `windgap-proxy`, for `linux/amd64` and `linux/arm64` | `ghcr.io/windgap-dev/windgap-controller:<version>`, `ghcr.io/windgap-dev/windgap-proxy:<version>` |
| The charts `windgap` and `windgap-crds` | `oci://ghcr.io/windgap-dev/charts/windgap`, `oci://ghcr.io/windgap-dev/charts/windgap-crds` |
| The GitHub release, with its notes and both chart archives | The Releases page |

A chart's `version` and `appVersion` are both that number, so chart `1.4.2` installs the images `1.4.2`. The number is written in `Cargo.toml` and in both `Chart.yaml` files:

```sh
task version               # prints it, and fails when the files disagree
task version:set -- 1.4.2  # writes a new one into all of them
```

## The changelog

[CHANGELOG.md](CHANGELOG.md) says what each release changed, for the people who run Windgap.

- **A pull request that users notice adds a line under `Unreleased`**, below one of these headings: `### Breaking changes`, `### Added`, `### Changed`, `### Fixed` or `### Security`. A dependency update needs no line of its own.
- **A breaking change says what breaks and what to change to upgrade**: the old value and the new one, or the command to run.
- **`task version:set` gives a release its section.** It moves what is under `Unreleased` below a heading with the new version. A release candidate moves nothing: it is described by `Unreleased`.
- **`task version` fails when the changelog says nothing about the version**, so a release without a section does not pass CI.

The notes of a GitHub release start with that section. Below it, GitHub lists every pull request merged since the release before, with its author, and names the people who contributed for the first time.

## Which number to raise

Versions follow [Semantic Versioning](https://semver.org): `MAJOR.MINOR.PATCH`. What counts as the public interface:

- The values of both Helm charts
- The `WindgapParameters` resource
- The Gateway API features listed in [docs/gateway-api.md](docs/gateway-api.md), and how they behave
- The flags and environment variables of the controller and the proxy that the documentation names
- The format of the access log

| Raise | When | Examples |
|---|---|---|
| **PATCH** `1.4.2` → `1.4.3` | Nothing a user has to act on | A bug fix, a security fix, a dependency update, a new base image, documentation |
| **MINOR** `1.4.2` → `1.5.0` | Something new, and everything that worked keeps working | A new Gateway API feature or version, a new Helm value or `WindgapParameters` field, a deprecation |
| **MAJOR** `1.4.2` → `2.0.0` | A user has to change something to upgrade | A Helm value or field removed or renamed, a default that changes behaviour, a supported Kubernetes or Gateway API version dropped |

Rules that go with the table:

- **Before `1.0.0`, a breaking change raises MINOR.** `0.4.2` → `0.5.0` may break; `0.4.2` → `0.4.3` never does. The changelog lists every breaking change with the steps to upgrade.
- **The labels of the merged pull requests decide.** A `breaking` label since the last release means MAJOR (MINOR before `1.0.0`), a `feature` label means MINOR, anything else PATCH. The labels come from the titles: `!` gives `breaking` and `feat` gives `feature`, as [CONTRIBUTING.md](CONTRIBUTING.md#pull-requests) describes.
- **A deprecation comes one MINOR before the removal**, and the removal is a MAJOR.
- **A new controller works with the proxies of the release before it.** An upgrade replaces the controller first and rolls the proxies after, so a change to the config stream between them must keep that order working. A change that cannot is a breaking change.
- **A release candidate is `1.5.0-rc.1`.** Use one before a MINOR or MAJOR that deserves a trial. It is published like a release and marked as a pre-release.

## When to release

- **PATCH:** as soon as a fix that users need is on `main`. Always for a security fix, and when the weekly scan of the released images (`Security` workflow, job `released-images`) finds a vulnerability that has a fix.
- **MINOR:** when the features on `main` are ready and documented. There is no calendar.
- **MAJOR:** rarely, and with the breaking changes collected into one release.

Only the latest release gets fixes, as [SECURITY.md](SECURITY.md) says.

## How to release

1. **Check `main`.** The `CI` and `Security` workflows are green on the commit to release.
2. **Set the version** on the branch `release/1.4.2`, and open a pull request named `chore(release): 1.4.2`:

   ```sh
   task version:set -- 1.4.2
   task check
   ```

   Read the new section of `CHANGELOG.md` in that pull request: it becomes the top of the release notes. Compare it with the pull requests merged since the last release, and add what is missing.

3. **Merge it**, then tag the merge commit on `main` and push the tag:

   ```sh
   git switch main && git pull
   git tag -s v1.4.2 -m "Windgap 1.4.2"
   git push origin v1.4.2
   ```

4. **The `Release` workflow does the rest.** It:
   - checks that the tag is on `main`, names the version in the files, and has a section in the changelog
   - runs every job of the `CI` workflow, the cluster tests and the conformance suite included
   - at the same time, builds both images on an amd64 and an arm64 runner, with an SBOM and build provenance, and pushes them without a tag
   - once every check has passed, puts the platforms together under the version tag and signs the images with [cosign](https://github.com/sigstore/cosign)
   - packages both charts, pushes them as OCI artifacts and signs them
   - writes the GitHub release: the section of the changelog, how to install, and the merged pull requests with their authors ([.github/release.yml](.github/release.yml) sorts them by label)
5. **Look at the result.** Read the release notes, check a signature, and install the release in a test cluster.

## Checking a signature

The signatures are in the bundle format of cosign 3, so check them with cosign 3 or later:

```sh
cosign verify ghcr.io/windgap-dev/windgap-proxy:1.4.2 \
  --certificate-identity-regexp '^https://github.com/windgap-dev/windgap/\.github/workflows/release\.yml@refs/tags/v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

An older cosign does not read that format and answers `no signatures found`, although the image is signed. cosign 2.6 reads it with `--new-bundle-format`.

The same command works for `windgap-controller` and for the charts (`ghcr.io/windgap-dev/charts/windgap:1.4.2`). The SBOM and the provenance of an image:

```sh
docker buildx imagetools inspect ghcr.io/windgap-dev/windgap-proxy:1.4.2 --format '{{ json .SBOM }}'
docker buildx imagetools inspect ghcr.io/windgap-dev/windgap-proxy:1.4.2 --format '{{ json .Provenance }}'
```

## When a release goes wrong

- **The workflow failed before the job `manifests`.** Nothing carries the version yet: the images of that run have no tag. When the cause is not in the code, run the failed jobs again. Otherwise fix it on `main` and release the next number: a version tag cannot be deleted or moved, so the failed number stays unused.
- **The workflow failed later.** Run the failed jobs again. They push the same content under the same names.
- **A published release is bad.** Do not delete it and never move its tag: someone may run it already. Release a PATCH with the fix, and say in the notes of the bad release which version replaces it.

## Repository settings, once

Security, under Settings > Advanced Security:

- **Private vulnerability reporting: on.** [SECURITY.md](SECURITY.md) sends reporters there.
- **Dependabot alerts: on.** Dependabot security updates: off. Renovate reads the alerts and opens the pull request that fixes one.
- **Secret scanning and push protection: on.**
- **Code scanning default setup: off.** The `Security` workflow runs CodeQL itself.
- **Code quality: on, with AI findings off.** It is what takes the coverage reports of the `Coverage` workflow. Its own analysis does not cover Rust, and the AI findings are billed.

A ruleset for the default branch:

- Restrict deletions and block force pushes
- Require a pull request before merging, with one approval and conversations resolved. The repository admins are on the bypass list, so that a single maintainer can merge their own pull request
- Require these status checks: `check (ubuntu-24.04)`, `check (ubuntu-24.04-arm)`, `workflows`, `cluster`, `dependencies`, `scan` and `pull request`
- Require linear history and signed commits

A ruleset for the names of branches:

- Restrict creations for every branch except `main`, the types of [CONTRIBUTING.md](CONTRIBUTING.md#pull-requests) (`feat/*`, `fix/*` and the others), `release/*`, and the branches that Dependabot (`dependabot/**/*`) and the Revert button (`revert-*`, `revert-*/**/*`) create
- Nobody on the bypass list

A ruleset for the tags `v*`:

- Restrict creations, with the repository admins on the bypass list, so only they can start a release
- Restrict updates and deletions, with nobody on the bypass list

Pull requests, under Settings > General:

- Allow squash merging only, with the pull request title as the commit message and no description
- Delete head branches automatically

Actions, under Settings > Actions > General:

- Allow the actions of this organization and of GitHub, plus the others the workflows name: `docker/*`, `sigstore/cosign-installer`, `Swatinem/rust-cache`, `EmbarkStudios/cargo-deny-action` and `ossf/scorecard-action`
- Require actions to be pinned to a full-length commit SHA
- Require approval for the workflows of every outside contributor's pull request
- Read-only default permissions for the workflow token, and no right for Actions to approve pull requests

Apps, installed on the organization for this repository only:

- **Renovate**, which opens the pull requests for new versions.
- **CodeRabbit**, the AI review on pull requests. It is free for a public repository. Its settings are in [`.coderabbit.yaml`](.coderabbit.yaml).

After the first release:

- **Packages:** make the four packages public (two images, two charts) and check that each one is linked to this repository.
- **Immutable releases: on**, so the assets and the tag of a published release cannot change.

Labels: `breaking`, `feature`, `security` and `skip-changelog`, next to the `bug` label of GitHub and the `dependencies` label. The `Label` workflow sets them from the title of a pull request. It has no right to label a pull request from a fork: set the labels that its title asks for before you merge it.
