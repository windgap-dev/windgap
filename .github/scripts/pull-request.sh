#!/usr/bin/env bash
# The rules for a pull request, as CONTRIBUTING.md states them.
#
#   pull-request.sh check    fails when the title, the branch name or the
#                            linked issue is not what the rules ask for
#   pull-request.sh labels   prints the labels that the title asks for
#
# Both read the pull request from the environment:
#   TITLE    its title
#   BRANCH   the name of its branch
#   FORK     true when the branch is in a fork, not in this repository
#   ISSUES   how many issues the pull request closes
set -euo pipefail

types='feat|fix|docs|test|ci|build|refactor|perf|chore|revert'
# type(scope)!: description. The scope and the "!" are optional.
title_pattern="^($types)(\(([a-z0-9][a-z0-9-]*)\))?(!)?: ([^ ].*)$"
# type/description, release/VERSION, or a branch that GitHub or Dependabot names.
branch_pattern="^((($types)|release)/[a-z0-9][a-z0-9._-]*|dependabot/.+|revert-[0-9]+-.+)$"
max_title=72

parse_title() {
  [[ ${TITLE:-} =~ $title_pattern ]] || return 1
  type=${BASH_REMATCH[1]}
  scope=${BASH_REMATCH[3]}
  breaking=${BASH_REMATCH[4]}
  description=${BASH_REMATCH[5]}
}

problem() {
  echo "::error::$1"
  failed=1
}

check() {
  local failed=0 type scope breaking description
  if ! parse_title; then
    problem "The title '${TITLE:-}' is not 'type: description' or 'type(scope): description'. The types are: ${types//|/, }. A breaking change has '!' before the colon."
  else
    [[ $description != *. ]] || problem "The title ends with a period."
    # Dependabot and Renovate write their own titles, and they name whole
    # module paths.
    [[ ${BRANCH:-} == dependabot/* || ${BRANCH:-} == chore/renovate-* || ${#TITLE} -le $max_title ]] ||
      problem "The title has ${#TITLE} characters, and the limit is $max_title."
  fi
  if [[ ${FORK:-false} == true ]]; then
    [[ ${ISSUES:-} =~ ^[0-9]+$ ]] || { echo "pull-request: ISSUES is not a number" >&2; exit 2; }
    [[ $ISSUES -gt 0 ]] ||
      problem "No issue is linked. Open an issue for the change first, then write 'Closes #NUMBER' in the description of this pull request."
  elif [[ ! ${BRANCH:-} =~ $branch_pattern ]]; then
    problem "The branch '${BRANCH:-}' is not named 'type/short-description', such as 'fix/retry-budget'. The types are: ${types//|/, }, and release."
  fi
  [[ $failed == 0 ]] || { echo "The rules are in CONTRIBUTING.md, under 'Pull requests'."; exit 1; }
  echo "The pull request follows the rules."
}

labels() {
  local type scope breaking description
  parse_title || return 0
  [[ -z $breaking ]] || echo breaking
  case $type in
    feat) echo feature ;;
    fix) echo bug ;;
  esac
  case $scope in
    deps) echo dependencies ;;
    security) echo security ;;
    release) echo skip-changelog ;;
  esac
}

case ${1:-} in
  check) check ;;
  labels) labels ;;
  *) echo "usage: pull-request.sh check | labels" >&2; exit 2 ;;
esac
