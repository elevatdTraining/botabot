#!/bin/sh
# Retired with the Azure VM (its lab/kind.yaml is gone): on anvil-lab, anvil's infra/eks installs
# Substrate and kagent with values/ here. Kept for reference.
# The lab's base: Agent Substrate 1.0.0 and kagent 1.0.1, in order, into the current kube
# context (run on the VM, after `kind create cluster --config kind.yaml`). Rerunning upgrades.
# Exported from `kagent install` and kept here so a rebuilt VM can be recreated.
# values/kagent.yaml puts kagent in trusted-proxy mode with the kagent-runtime gateway: apply the
# three gateways first (kagent-gateway.yaml, kagent-auth.yaml, kagent-runtime.yaml; see its head).
#
#   ANTHROPIC_API_KEY   kagent's default provider key (agents use the keyless llm gateway instead)
#   RUSTFS_ACCESS_KEY, RUSTFS_SECRET_KEY   Substrate's object store (rustfs) credentials
set -eu
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${ANTHROPIC_API_KEY:?Set ANTHROPIC_API_KEY}"
: "${RUSTFS_ACCESS_KEY:?Set RUSTFS_ACCESS_KEY}" "${RUSTFS_SECRET_KEY:?Set RUSTFS_SECRET_KEY}"
umask 077
secret_dir=$(mktemp -d)
trap 'rm -rf "$secret_dir"' EXIT
trap 'exit 1' HUP INT TERM
printf '%s' "$ANTHROPIC_API_KEY" > "$secret_dir/ANTHROPIC_API_KEY"

kubectl create namespace ate-system --dry-run=client -o yaml | kubectl apply -f -
kubectl get secret kagent-rustfs-credentials -n ate-system >/dev/null 2>&1 ||
  kubectl create secret generic kagent-rustfs-credentials -n ate-system \
    --from-literal=AWS_ACCESS_KEY_ID="$RUSTFS_ACCESS_KEY" \
    --from-literal=AWS_SECRET_ACCESS_KEY="$RUSTFS_SECRET_KEY"

h() { name=$1 chart=$2 version=$3 ns=$4; shift 4
  helm upgrade --install "$name" "$chart" --version "$version" --namespace "$ns" --create-namespace \
    --wait --wait-for-jobs --history-max 2 --timeout 5m -f "$script_dir/values/$name.yaml" "$@"; }

K=oci://ghcr.io/kagent-dev/kagent/helm S=oci://ghcr.io/kagent-dev/substrate/helm
h kagent-crds       $K/kagent-crds          1.0.1 kagent
h substrate-crds    $S/substrate-crds       1.0.0 ate-system
h substrate-podcert $S/substrate-podcert    1.0.0 podcertificate-controller-system
h substrate-atelet  $S/substrate-atelet     1.0.0 ate-system
kubectl rollout status daemonset/atelet --namespace ate-system --timeout=5m
h substrate         $S/substrate            1.0.0 ate-system
h kagent            $K/kagent               1.0.1 kagent --set-file providers.anthropic.apiKey="$secret_dir/ANTHROPIC_API_KEY"
