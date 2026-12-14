#!/usr/bin/env bash
# Installs the Tailscale Kubernetes operator in the lab cluster (pinned chart), then puts the
# kagent UI on the tailnet for admins (lab/cluster/tailscale-ui.yaml). Run from your Mac with
# the VM up; kubectl and helm run on the VM over ssh.
#
# Needs lab/out/tailscale.env (git-ignored, mode 0600), written by `tofu apply` in infra/tailnet:
#   TS_OAUTH_CLIENT_ID=...
#   TS_OAUTH_CLIENT_SECRET=tskey-client-...
# The OAuth client needs Devices: Core, Auth Keys and Services (write), tagged tag:k8s-operator;
# the tailnet policy must have the tagOwners in lab/cluster/README.md.
#
# The secret goes to the VM on ssh's stdin and into the `operator-oauth` Secret; it is never on a
# command line, in helm values, or in the helm release.
#
#   lab/tailscale-operator.sh            # install or upgrade the operator only
#   lab/tailscale-operator.sh ui         # also put the kagent UI on the tailnet. Only after the
#                                        # tailnet policy's catch-all rules are gone (see
#                                        # infra/tailnet/README.md); until then everyone on the
#                                        # tailnet could reach it.
#   lab/tailscale-operator.sh status     # operator pod, proxies, Ingress
set -euo pipefail
cd "$(dirname "$0")/.."

CHART_VERSION=${CHART_VERSION:-1.106.5}               # pkgs.tailscale.com/helmcharts
OPERATOR_HOSTNAME=${OPERATOR_HOSTNAME:-botabot-lab-operator}  # tailscale-operator* is another cluster's
SSH_TARGET=${SSH_TARGET:-botabot@botabot-lab}
ENV_FILE=lab/out/tailscale.env

vm() { ssh -o StrictHostKeyChecking=accept-new "$SSH_TARGET" "$@"; }
say() { printf '\n\033[1;33m==> %s\033[0m\n' "$*"; }

status() {
  vm 'kubectl -n tailscale get pods,secrets -o wide; kubectl get ingressclass tailscale;
      kubectl -n kagent get ingress kagent-ui-tailnet' || true
}

if [[ ${1:-} == status ]]; then status; exit; fi

[[ -f $ENV_FILE ]] || { echo "missing $ENV_FILE (run tofu apply in infra/tailnet)" >&2; exit 1; }
# shellcheck disable=SC1090
( set -a; . "$ENV_FILE"; [[ -n ${TS_OAUTH_CLIENT_ID:-} && -n ${TS_OAUTH_CLIENT_SECRET:-} ]] ) ||
  { echo "$ENV_FILE needs TS_OAUTH_CLIENT_ID and TS_OAUTH_CLIENT_SECRET" >&2; exit 1; }

say "operator-oauth Secret (from $ENV_FILE, over ssh stdin)"
vm 'set -euo pipefail; set -a; . /dev/stdin; set +a
    kubectl create namespace tailscale --dry-run=client -o yaml | kubectl apply -f -
    kubectl -n tailscale create secret generic operator-oauth \
      --from-literal=client_id="$TS_OAUTH_CLIENT_ID" --from-literal=client_secret="$TS_OAUTH_CLIENT_SECRET" \
      --dry-run=client -o yaml | kubectl apply -f -' < "$ENV_FILE"

say "tailscale-operator $CHART_VERSION as $OPERATOR_HOSTNAME"
vm "set -euo pipefail
    helm repo add tailscale https://pkgs.tailscale.com/helmcharts >/dev/null 2>&1 || true
    helm repo update tailscale >/dev/null
    helm upgrade --install tailscale-operator tailscale/tailscale-operator --version $CHART_VERSION \
      -n tailscale --set operatorConfig.hostname=$OPERATOR_HOSTNAME \
      --set-string 'operatorConfig.defaultTags[0]=tag:k8s-operator' \
      --set-string proxyConfig.defaultTags=tag:botabot-lab --wait --timeout 5m
    kubectl -n tailscale rollout status deploy/operator --timeout=3m"

if [[ ${1:-} == ui ]]; then
  say "kagent UI on the tailnet (admin-only)"
  vm 'kubectl apply -f -' < lab/cluster/tailscale-ui.yaml
else
  say "skipping the kagent UI (run with 'ui' once the tailnet policy is tightened)"
fi

status
