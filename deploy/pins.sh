#!/usr/bin/env bash
# Some versions are written in more than one file. An update that raises one
# copy has to raise the others.
#
#   pins.sh check         fails when the copies of a version disagree
#   pins.sh gateway-api   prints the Gateway API version
#   pins.sh rust          prints the Rust version
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
failed=0

problem() {
  echo "pins: $1" >&2
  failed=1
}

# The version of a module that the conformance suite's go.mod requires.
module_version() {
  awk -v module="$1" '
    $1 == "require" { name = $2; version = $3 }
    $1 != "require" { name = $1; version = $2 }
    name == module { print version }
  ' "$root/test/conformance/go.mod"
}

# The conformance suite decides it: the suite is what Windgap is tested with.
gateway_api_version() {
  module_version sigs.k8s.io/gateway-api/conformance
}

rust_version() {
  sed -n 's/^channel = "\(.*\)"$/\1/p' "$root/rust-toolchain.toml"
}

check() {
  local gateway_api rust file found images
  gateway_api=$(gateway_api_version)
  [[ -n $gateway_api ]] || problem "test/conformance/go.mod requires no conformance suite"
  found=$(module_version sigs.k8s.io/gateway-api)
  [[ $found == "$gateway_api" ]] ||
    problem "test/conformance/go.mod has sigs.k8s.io/gateway-api '$found' and the conformance suite $gateway_api: raise both"
  grep -qF "releases/download/$gateway_api/standard-install.yaml" "$root/docs/install.md" ||
    problem "docs/install.md does not install the CRDs of Gateway API $gateway_api"
  for file in README.md docs/gateway-api.md; do
    grep -qE "Gateway API ${gateway_api//./\\.}([^0-9]|\$)" "$root/$file" ||
      problem "$file does not name Gateway API $gateway_api as the tested version"
  done

  rust=$(rust_version)
  [[ -n $rust ]] || problem "rust-toolchain.toml names no channel"
  for file in deploy/Dockerfile bench/Dockerfile; do
    images=$(sed -n 's/^FROM .*rust:\([0-9.]*\)-.*/\1/p' "$root/$file" | sort -u)
    [[ -n $images ]] || problem "$file has no rust image"
    for found in $images; do
      [[ $found == "$rust" ]] ||
        problem "$file builds with the rust image $found, and rust-toolchain.toml names $rust"
    done
  done

  [[ $failed == 0 ]] || exit 1
  echo "Gateway API $gateway_api and Rust $rust: every copy agrees."
}

case ${1:-} in
  check) check ;;
  gateway-api) gateway_api_version ;;
  rust) rust_version ;;
  *) echo "usage: pins.sh check | gateway-api | rust" >&2; exit 2 ;;
esac
