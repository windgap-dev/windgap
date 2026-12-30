# Security policy

## Reporting a vulnerability

Please do not report a security problem in a public issue, pull request or discussion.

Report it privately with GitHub's private vulnerability reporting: [open a private report](https://github.com/windgap-dev/windgap/security/advisories/new), or open the **Security** tab of this repository and choose **Report a vulnerability**. Only the maintainers can read the report.

A report helps most when it has:

- The version or commit of Windgap, and the versions of Kubernetes and the Gateway API CRDs
- What an attacker needs: which rights in the cluster, or which network access
- The steps or manifests that show the problem
- What the attacker gains

## What to expect

- We aim to answer a report within 7 days.
- We work on a fix in private and agree a publication date with you.
- The fix is released together with a security advisory, which credits you unless you prefer otherwise.

## Supported versions

Security fixes go into the latest release. Windgap is on `0.x` versions: older releases get no fixes.

## Scope

In scope are the controller, the proxy, the Helm charts and the released images.

[docs/security.md](docs/security.md) describes how Windgap protects the configuration it carries, and the limits of that protection. A limit listed there is known and is not a vulnerability, but ideas for closing one are welcome as an issue.

Problems in a dependency, such as Pingora, are best reported to that project. Tell us too if Windgap needs a change to stay safe.
