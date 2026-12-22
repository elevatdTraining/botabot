#!/usr/bin/env bash
# Builds a flake's `cache` package for x86_64-linux on anvil-lab and pushes it, with its dev shell
# and the flake's inputs, to the lab's Attic cache `forge`. The build runs in a Kubernetes Job
# (lab/attic/push-job.yaml, namespace attic-push): the trusted builder, outside every agent sandbox,
# with the internet on 443 for the build and Attic on 8080, nothing else. Run from the repo root on
# your Mac:
#
#   lab/attic/push.sh lab/forge/ts-starter
#
# - The flake directory goes to the cluster as a tarball in the ConfigMap attic-push-src
#   (node_modules and result left out; nothing from lab/out goes with it).
# - The push token is the Secret attic-push-token, made once by hand (below); the Job reads it
#   from a mounted file, and nothing here prints it.
#
# Once per cluster (Attic's signing key, then the builder's token). Nothing is printed and no value
# is on a command line:
#
#   d=$(mktemp -d) && chmod 700 "$d"
#   openssl genrsa -traditional 4096 2>/dev/null | base64 | tr -d '\n' > "$d/rs256"   # PKCS#1 PEM (the dev shell's OpenSSL 3)
#   kubectl --context anvil-lab -n attic create secret generic attic-token-key --from-file=rs256="$d/rs256"
#   rm -rf "$d"
#   # After attic.yaml is applied and Attic is Ready:
#   t=$(mktemp -d) && chmod 700 "$t"
#   kubectl --context anvil-lab -n attic exec deploy/attic -- atticadm -f /config/server.toml \
#       make-token --sub builder --validity 1y --pull forge --push forge --create-cache forge \
#       --configure-cache forge --configure-cache-retention forge > "$t/token"
#   [ -s "$t/token" ] && kubectl --context anvil-lab -n attic-push create secret generic \
#       attic-push-token --from-file=token="$t/token"
#   rm -rf "$t"
#   (A failed make-token leaves the file empty and makes no Secret. To redo it, delete the Secret first.)
#   (the attic-push namespace must exist first: kubectl apply -f lab/attic/push-job.yaml creates it,
#    or kubectl create namespace attic-push)
set -euo pipefail
dir=${1:?usage: lab/attic/push.sh <flake dir>}
[ -f "$dir/flake.nix" ] || { echo "no flake.nix in $dir" >&2; exit 1; }
case "$dir" in lab/out*|*/lab/out*) echo "refusing lab/out" >&2; exit 1;; esac
CTX=${CTX:-anvil-lab}
k() { kubectl --context "$CTX" "$@"; }
here=$(cd "$(dirname "$0")" && pwd)

# The token must be there and non-empty (its length is checked, never its value).
len=$({ k -n attic-push get secret attic-push-token -o jsonpath='{.data.token}' 2>/dev/null || true; } | wc -c | tr -d ' ')
[ "${len:-0}" -gt 8 ] || {
  echo "no usable Secret attic-push/attic-push-token (missing or empty): see this script's head comment;" \
       "delete an empty one before making it again" >&2; exit 1; }

tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
tar -C "$dir" -czf "$tmp/src.tgz" --exclude node_modules --exclude result --exclude .direnv .
k -n attic-push create configmap attic-push-src --from-file=src.tgz="$tmp/src.tgz" \
  --dry-run=client -o yaml | k apply -f - >/dev/null

# A Job's pod template can't change, and a finished Job would not run again: start afresh.
k -n attic-push delete job attic-push --ignore-not-found --wait=true >/dev/null
k apply -f "$here/push-job.yaml" >/dev/null
echo "Job attic-push/attic-push started for $(basename "$dir")"
k -n attic-push wait --for=condition=Ready pod -l app=attic-push --timeout=10m >/dev/null 2>&1 || true
k -n attic-push logs -f job/attic-push || true
if k -n attic-push wait --for=condition=Complete job/attic-push --timeout=60s >/dev/null 2>&1; then
  echo "pushed: lab:forge"
else
  echo "the Job did not complete: kubectl --context $CTX -n attic-push describe job attic-push" >&2
  exit 1
fi
