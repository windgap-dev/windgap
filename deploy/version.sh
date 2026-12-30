#!/usr/bin/env bash
# Windgap has one version: the crates, both charts and both images carry it.
#
#   version.sh get        prints it
#   version.sh check      fails when the crates and the charts disagree, or
#                         when CHANGELOG.md says nothing about the version
#   version.sh check X    also fails when the version is not X
#   version.sh set X      writes X into the crates, the lock file and the charts,
#                         and gives a release its section in CHANGELOG.md
#   version.sh notes [X]  prints what CHANGELOG.md says about a version
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
charts="windgap windgap-crds"
changelog="$root/CHANGELOG.md"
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

# The heading in CHANGELOG.md that describes a version. A release candidate
# has no section of its own: it is described by what is not released yet.
section() {
  case $1 in
    *-rc.*) echo Unreleased ;;
    *) echo "$1" ;;
  esac
}

# The text under a "## NAME" heading of CHANGELOG.md, without the blank lines around it.
section_text() {
  awk -v heading="## $1" '
    $0 == heading { inside = 1; next }
    /^## / { inside = 0 }
    inside && NF { for (; blank > 0; blank--) print ""; print; started = 1; next }
    inside && started { blank++ }
  ' "$changelog"
}

notes() {
  local version=${1:-$(crates_version)} text
  valid "$version"
  text=$(section_text "$(section "$version")")
  [[ -n $text ]] || { echo "version: CHANGELOG.md has nothing under '## $(section "$version")'" >&2; exit 1; }
  echo "$text"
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
  (notes "$want" > /dev/null) || failed=1
  [[ $failed == 0 ]] || exit 1
  echo "$want"
}

# A release takes over what was listed as not released yet.
release_section() {
  local new=$1
  [[ $(section "$new") == "$new" ]] || return 0
  [[ -z $(section_text "$new") ]] || return 0
  replace "$changelog" -e "s/^## Unreleased$/## Unreleased\\
\\
## $new/"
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
  [[ -n $(section_text "$(section "$new")")$(section_text Unreleased) ]] ||
    { echo "version: CHANGELOG.md has nothing under '## Unreleased' to release as $new" >&2; exit 1; }
  replace "$root/Cargo.toml" \
    -e "/^\[workspace\.package\]/,/^\[workspace\.dependencies\]/s/^version = \".*\"$/version = \"$new\"/"
  for chart in $charts; do
    replace "$root/deploy/helm/$chart/Chart.yaml" \
      -e "s/^version: .*$/version: $new/" -e "s/^appVersion: .*$/appVersion: \"$new\"/"
  done
  (cd "$root" && cargo update --workspace --offline --quiet)
  release_section "$new"
  check "$new"
}

case ${1:-get} in
  get) crates_version ;;
  check) check "${2:-}" ;;
  set) set_version "${2:-}" ;;
  notes) notes "${2:-}" ;;
  *) echo "usage: version.sh [get | check [VERSION] | set VERSION | notes [VERSION]]" >&2; exit 2 ;;
esac
