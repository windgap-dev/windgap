# Governance

Windgap is an open-source project under the Apache License 2.0. This page says who decides, how someone becomes a maintainer, and what happens when the maintainers stop.

## Maintainers

The maintainers are listed in [MAINTAINERS.md](MAINTAINERS.md). They review and merge pull requests, make the releases, answer security reports and decide the roadmap.

## How decisions are made

- A change is a pull request, as [CONTRIBUTING.md](CONTRIBUTING.md) describes. A maintainer merges it once the checks pass.
- A larger change starts as an issue, so that the design is agreed before the work is done.
- Where the Gateway API specification says how something behaves, Windgap follows the specification and its conformance tests.
- The maintainers decide by agreement. When they cannot agree, the majority decides.
- A change to this page is a pull request that every maintainer approves.

## Becoming a maintainer

The maintainers invite a contributor who has had pull requests merged over several months and who reviews the work of others. A new maintainer gets write access to the repository and a line in [MAINTAINERS.md](MAINTAINERS.md).

A maintainer who has not taken part for six months is moved to the emeritus list and can come back by asking.

## Continuity

Windgap has one maintainer today. Take that into account before you put it in the path of your traffic.

What limits the risk:

- **The repository holds everything.** The code, the tests, the conformance suite, the benchmark and the release workflow are in it. A release is built by the [`Release` workflow](.github/workflows/release.yml) from a tag, with no secret from outside GitHub, and [RELEASING.md](RELEASING.md) describes every step and every setting of the repository.
- **The license lets anyone continue.** Under Apache-2.0 a fork can carry the project on. The release workflow publishes to the registry of the organization that runs it, so a fork changes the two image repositories in [`values.yaml`](deploy/helm/windgap/values.yaml) and the organization name in the documentation to its own.
- **A maintainer who stops says so.** They open an issue and add a notice to the README, and hand the project to active contributors or archive the repository.
- **Ninety days without an answer means unmaintained.** When no maintainer has answered issues, pull requests and security reports for 90 days, anyone may open an issue that asks to take the project over. A maintainer who still has access hands it to contributors with merged pull requests.

Until a second maintainer joins, nobody else has access to the organization. If the one maintainer cannot be reached at all, the project continues as a fork.
