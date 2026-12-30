#!/usr/bin/env bash
# Windgap has one version: the crates, both charts and both images carry it.
#
#   version.sh get        prints it
#   version.sh check      fails when the crates and the charts disagree
#   version.sh check X    also fails when the version is not X
#   version.sh set X      writes X into the crates, the lock file and the charts
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
charts="windgap windgap-crds"
# MAJOR.MINOR.PATCH, or a release candidate of one: 1.2.3-rc.1
pattern='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-rc\.[1-9][0-9]*)?$'

crates_version() {
  sed -n '/^\[workspace\.package\]/,/^\[workspace\.dependencies\]/s/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml"
}

chart_field() {
  sed -n "s/^$2: \"\{0,1\}\([^\"]*\)\"\{0,1\}$/\1/p" "$root/deploy/helm/$1/Chart.yaml"
}

valid() {
  [[ $1 =~ $pattern ]] || { echo "version: '$1' is not MAJOR.MINOR.PATCH or MAJOR.MINOR.PATCH-rc.N" >&2; exit 1; }
}

check() {
  local want=${1:-$(crates_version)} failed=0 found
  valid "$want"
  found=$(crates_version)
  [[ $found == "$want" ]] || { echo "version: Cargo.toml has $found, expected $want" >&2; failed=1; }
  for chart in $charts; do
    for field in version appVersion; do
      found=$(chart_field "$chart" "$field")
      [[ $found == "$want" ]] || { echo "version: $chart/Chart.yaml has $field $found, expected $want" >&2; failed=1; }
    done
  done
  [[ $failed == 0 ]] || exit 1
  echo "$want"
}

replace() {
  local file=$1 tmp
  shift
  tmp=$(mktemp)
  sed "$@" "$file" > "$tmp"
  cat "$tmp" > "$file"
  rm -f "$tmp"
}

set_version() {
  local new=${1:?usage: version.sh set MAJOR.MINOR.PATCH}
  new=${new#v}
  valid "$new"
  replace "$root/Cargo.toml" \
    -e "/^\[workspace\.package\]/,/^\[workspace\.dependencies\]/s/^version = \".*\"$/version = \"$new\"/"
  for chart in $charts; do
    replace "$root/deploy/helm/$chart/Chart.yaml" \
      -e "s/^version: .*$/version: $new/" -e "s/^appVersion: .*$/appVersion: \"$new\"/"
  done
  (cd "$root" && cargo update --workspace --offline --quiet)
  check "$new"
}

case ${1:-get} in
  get) crates_version ;;
  check) check "${2:-}" ;;
  set) set_version "${2:-}" ;;
  *) echo "usage: version.sh [get | check [VERSION] | set VERSION]" >&2; exit 2 ;;
esac
