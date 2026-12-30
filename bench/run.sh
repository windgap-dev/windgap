#!/usr/bin/env bash
# Runs one test of the benchmark tool as a pod of the cluster of $KUBECONFIG
# and keeps what it prints under results/.
#
#   run.sh <test> [the test's flags]      GATEWAYS=windgap,istio limits the gateways
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
: "${KUBECONFIG:?set KUBECONFIG to the benchmark cluster}"
image=windgap-bench:${WINDGAP_VERSION:-0.0.1}
[ $# -gt 0 ] || { echo "usage: run.sh <test> [flags]" >&2; exit 2; }

kubectl apply -f "$here/rbac.yaml" >/dev/null
kubectl -n bench delete pod bench --ignore-not-found --wait >/dev/null
kubectl -n bench run bench --image="$image" --image-pull-policy=Never --restart=Never \
  --overrides='{"spec":{"serviceAccountName":"bench"}}' \
  --env="BENCH_IMAGE=$image" --env="GATEWAYS=${GATEWAYS:-}" -- "$@" >/dev/null

phase() { kubectl -n bench get pod bench -o jsonpath='{.status.phase}'; }
until [ "$(phase)" != Pending ]; do sleep 1; done
# The stream can end before a long test does.
until [ "$(phase)" != Running ]; do
  kubectl -n bench logs -f pod/bench --since=1s 2>/dev/null | grep --line-buffered -v '^RESULT ' || true
done

mkdir -p "$here/results"
log=$(mktemp)
kubectl -n bench logs pod/bench > "$log"
ended=$(phase)
if result=$(grep -m1 '^RESULT ' "$log"); then
  name=$(echo "${result#RESULT }" | jq -r .test)
  echo "${result#RESULT }" | jq . > "$here/results/$name.json"
  grep -v '^RESULT ' "$log" > "$here/results/$name.log"
  echo "kept: bench/results/$name.json and $name.log"
fi
if [ "$ended" != Succeeded ]; then
  tail -20 "$log" >&2
  rm -f "$log"
  echo "the test ended as $ended" >&2
  exit 1
fi
rm -f "$log"
