#!/usr/bin/env bash
# Builds a flake's `cache` package for x86_64-linux on the lab VM (the trusted builder: it has the
# internet, agent sandboxes don't) and pushes it, plus the flake's inputs, to the lab's Attic cache
# `forge`. Run from the repo root on your Mac:
#
#   lab/attic/push.sh lab/forge/ts-starter
#
# - The flake directory is copied to the VM (tar over ssh). Nothing from lab/out goes with it.
# - The build runs in a throwaway nixos/nix container with host networking, so it reaches Attic
#   through a `kubectl port-forward` on the VM's 127.0.0.1:8080 (Attic itself accepts no pod
#   traffic). Attic's api-endpoint is its in-cluster name, so the container maps that name to
#   127.0.0.1 (--add-host).
# - The push token stays on the VM (~/.attic/builder.token, 0600); it is read inside the container
#   from a mounted file and never printed.
set -euo pipefail
dir=${1:?usage: lab/attic/push.sh <flake dir>}
[ -f "$dir/flake.nix" ] || { echo "no flake.nix in $dir" >&2; exit 1; }
case "$dir" in lab/out*|*/lab/out*) echo "refusing lab/out" >&2; exit 1;; esac
name=$(basename "$dir")
VM=${VM:-botabot@botabot-lab}
NIX_IMAGE=${NIX_IMAGE:-nixos/nix:latest}

tar -C "$dir" -czf - --exclude node_modules --exclude result . | ssh "$VM" "rm -rf ~/attic-src/$name && mkdir -p ~/attic-src/$name && tar -C ~/attic-src/$name -xzf -"

ssh "$VM" NAME="$name" NIX_IMAGE="$NIX_IMAGE" bash -s <<'REMOTE'
set -euo pipefail
kubectl -n attic port-forward --address 127.0.0.1 svc/attic 8080:8080 >/tmp/attic-pf.log 2>&1 &
pf=$!; trap 'kill $pf 2>/dev/null' EXIT
for _ in $(seq 1 30); do curl -fsS -o /dev/null http://127.0.0.1:8080/ 2>/dev/null && break; sleep 1; done
docker run --rm --network host --add-host attic.attic.svc.cluster.local:127.0.0.1 \
  -v "$HOME/attic-src/$NAME:/src:ro" -v "$HOME/.attic/builder.token:/run/attic.token:ro" \
  -v attic-builder-nix:/nix "$NIX_IMAGE" sh -euc '
    export NIX_CONFIG="experimental-features = nix-command flakes
accept-flake-config = false"
    cp -r /src /work && cd /work
    [ -d .git ] || { git init -q && git add -A; } 2>/dev/null || true
    attic() { nix run nixpkgs#attic-client -- "$@"; }
    attic login lab http://attic.attic.svc.cluster.local:8080 "$(cat /run/attic.token)" >/dev/null
    attic cache info lab:forge >/dev/null 2>&1 || attic cache create lab:forge
    out=$(nix build --no-link --print-out-paths .#packages.x86_64-linux.cache)
    echo "built $out"
    # The flake inputs (nixpkgs source) too, so Forge can evaluate the flake offline.
    inputs=$(nix flake archive --json | nix run nixpkgs#jq -- -r ".path, (.inputs[]?.path // empty)")
    attic push lab:forge $out $inputs
    echo "pushed to lab:forge"
  '
REMOTE
