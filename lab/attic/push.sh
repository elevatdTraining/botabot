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
# The same Nix as Forge's harness (lab/harness-forge/Dockerfile): `nix develop`'s environment
# derivation embeds Nix's own get-env script, so another Nix version makes a different derivation
# that Forge would have to build instead of substituting.
NIX_IMAGE=${NIX_IMAGE:-nixos/nix@sha256:c6d705b3a31501522d4492c4c136d785618a593ea0f30a6be1cbf3e5d8e0fc90}

tar -C "$dir" -czf - --exclude node_modules --exclude result . | ssh "$VM" "rm -rf ~/attic-src/$name && mkdir -p ~/attic-src/$name && tar -C ~/attic-src/$name -xzf -"

ssh "$VM" NAME="$name" NIX_IMAGE="$NIX_IMAGE" bash -s <<'REMOTE'
set -euo pipefail
kubectl -n attic port-forward --address 127.0.0.1 svc/attic 8080:8080 >/tmp/attic-pf.log 2>&1 &
pf=$!; trap 'kill $pf 2>/dev/null' EXIT
for _ in $(seq 1 30); do curl -fsS -o /dev/null http://127.0.0.1:8080/ 2>/dev/null && break; sleep 1; done
docker run --rm --network host --add-host attic.attic.svc.cluster.local:127.0.0.1 \
  -v "$HOME/attic-src/$NAME:/src:ro" -v "$HOME/.attic/builder.token:/run/attic.token:ro" \
  -v attic-builder-nix-2.36.1:/nix "$NIX_IMAGE" sh -euc '
    export NIX_CONFIG="experimental-features = nix-command flakes
accept-flake-config = false"
    cp -r /src /work && cd /work
    [ -d .git ] || { git init -q && git add -A; } 2>/dev/null || true
    attic() { nix run nixpkgs#attic-client -- "$@"; }
    attic login lab http://attic.attic.svc.cluster.local:8080 "$(cat /run/attic.token)" >/dev/null
    attic cache info lab:forge >/dev/null 2>&1 || attic cache create lab:forge
    # Public-read: Forge sandboxes hold no credentials (agents hold no secrets). Who can read it is
    # the network: only Forge'"'"'s sandboxes reach Attic (lab/cluster/forge.yaml, attic.yaml).
    attic cache configure lab:forge --public >/dev/null
    attic cache info lab:forge | grep -i "public key:" || true
    out=$(nix build --no-link --print-out-paths .#packages.x86_64-linux.cache)
    echo "built $out"
    # The dev shell too: `nix develop` builds its environment (the <name>-env derivation, from
    # stdenv) and starts bashInteractive from the flake'"'"'s own locked nixpkgs. Pushing the
    # environment'"'"'s profile and bashInteractive lets Forge substitute both instead of building.
    nix develop .#devShells.x86_64-linux.default --profile /tmp/dev-profile --command true
    dev=$(readlink -f /tmp/dev-profile)
    bash=$(nix build --no-link --print-out-paths --inputs-from . nixpkgs#legacyPackages.x86_64-linux.bashInteractive)
    echo "dev shell $dev, bash $bash"
    # The flake inputs (nixpkgs source) too, so Forge can evaluate the flake offline.
    inputs=$(nix flake archive --json | nix run nixpkgs#jq -- -r ".path, (.inputs[]?.path // empty)")
    # Everything, even what cache.nixos.org also has: Forge can'"'"'t reach any upstream cache (by
    # default attic skips paths its upstream key signs, which would leave holes Forge can'"'"'t fill).
    attic push --ignore-upstream-cache-filter lab:forge $out $dev $bash $inputs
    echo "pushed to lab:forge"
  '
REMOTE
