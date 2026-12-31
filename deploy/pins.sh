#!/usr/bin/env bash
# Some versions are written in more than one file. An update that raises one
# copy has to raise the others. And a tool that is downloaded as a released
# file is pinned by its version and by the checksum of the download.
#
#   pins.sh check         fails when the copies of a version disagree, or a
#                         downloaded tool has no version or no checksum
#   pins.sh gateway-api   prints the Gateway API version
#   pins.sh rust          prints the Rust version
#   pins.sh checksums     downloads each tool at the version its file names
#                         and writes the checksum of the download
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

# The tools that a workflow or a Dockerfile downloads as a released file. Each
# line: the NAME of its NAME_VERSION and NAME_SHA256 lines, the file with
# those lines, what follows NAME_SHA256_ in the name of the checksum (- for
# nothing), and the address, with VERSION where the version goes.
tools() {
  local github=https://github.com
  printf '%s\n' \
    "K3D .github/workflows/ci.yml - $github/k3d-io/k3d/releases/download/VERSION/k3d-linux-amd64" \
    "TASK .github/workflows/ci.yml - $github/go-task/task/releases/download/VERSION/task_linux_amd64.tar.gz" \
    "CARGO_LLVM_COV .github/workflows/coverage.yml - $github/taiki-e/cargo-llvm-cov/releases/download/VERSION/cargo-llvm-cov-x86_64-unknown-linux-musl.tar.gz" \
    "TRIVY .github/actions/trivy/action.yml X64 $github/aquasecurity/trivy/releases/download/vVERSION/trivy_VERSION_Linux-64bit.tar.gz" \
    "TRIVY .github/actions/trivy/action.yml ARM64 $github/aquasecurity/trivy/releases/download/vVERSION/trivy_VERSION_Linux-ARM64.tar.gz" \
    "CARGO_AUDITABLE deploy/Dockerfile AMD64 $github/rust-secure-code/cargo-auditable/releases/download/VERSION/cargo-auditable-x86_64-unknown-linux-musl.tar.xz" \
    "CARGO_AUDITABLE deploy/Dockerfile ARM64 $github/rust-secure-code/cargo-auditable/releases/download/VERSION/cargo-auditable-aarch64-unknown-linux-musl.tar.xz" \
    "CARGO_CHEF deploy/Dockerfile AMD64 $github/LukeMathWalker/cargo-chef/releases/download/VERSION/cargo-chef-x86_64-unknown-linux-musl.tar.xz" \
    "CARGO_CHEF deploy/Dockerfile ARM64 $github/LukeMathWalker/cargo-chef/releases/download/VERSION/cargo-chef-aarch64-unknown-linux-musl.tar.xz" \
    "CARGO_ABOUT deploy/Dockerfile AMD64 $github/EmbarkStudios/cargo-about/releases/download/VERSION/cargo-about-VERSION-x86_64-unknown-linux-musl.tar.gz" \
    "CARGO_ABOUT deploy/Dockerfile ARM64 $github/EmbarkStudios/cargo-about/releases/download/VERSION/cargo-about-VERSION-aarch64-unknown-linux-musl.tar.gz"
}

# The value of KEY in a file: "KEY: value" in a workflow, "ARG KEY=value" in
# a Dockerfile.
pinned() {
  awk -v key="$2" '
    $1 == key ":" { print $2 }
    $1 == "ARG" && index($2, key "=") == 1 { print substr($2, length(key) + 2) }
  ' "$root/$1"
}

checksum_key() {
  if [[ $2 == - ]]; then echo "$1_SHA256"; else echo "$1_SHA256_$2"; fi
}

sha256() {
  if command -v sha256sum > /dev/null; then sha256sum; else shasum -a 256; fi | cut -d' ' -f1
}

checksums() {
  local name file suffix url version key old new text
  while read -r name file suffix url; do
    version=$(pinned "$file" "${name}_VERSION")
    key=$(checksum_key "$name" "$suffix")
    old=$(pinned "$file" "$key")
    [[ -n $version && -n $old ]] || { echo "pins: $file has no ${name}_VERSION or no $key" >&2; exit 1; }
    new=$(curl -fsSL "${url//VERSION/$version}" | sha256)
    if [[ $new == "$old" ]]; then
      echo "$key: unchanged for $version"
    else
      # The old checksum stands in one place only: after its key.
      text=$(sed "s/$old/$new/" "$root/$file")
      printf '%s\n' "$text" > "$root/$file"
      echo "$key: $old -> $new for $version"
    fi
  done < <(tools)
}

check() {
  local gateway_api rust file found images name suffix url key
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

  while read -r name file suffix url; do
    key=$(checksum_key "$name" "$suffix")
    [[ -n $(pinned "$file" "${name}_VERSION") ]] || problem "$file has no ${name}_VERSION"
    [[ $(pinned "$file" "$key") =~ ^[0-9a-f]{64}$ ]] || problem "$file has no SHA-256 checksum in $key"
  done < <(tools)

  [[ $failed == 0 ]] || exit 1
  echo "Gateway API $gateway_api and Rust $rust: every copy agrees, and every downloaded tool has its checksums."
}

case ${1:-} in
  check) check ;;
  gateway-api) gateway_api_version ;;
  rust) rust_version ;;
  checksums) checksums ;;
  *) echo "usage: pins.sh check | gateway-api | rust | checksums" >&2; exit 2 ;;
esac
