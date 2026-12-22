#!/usr/bin/env bash
# Egress check for lab/cluster/egress.yaml on the EKS cluster anvil-lab. In each namespace, a
# throwaway pod with none of the labels that grant internet tries the internet, EC2's instance
# metadata (the IMDSv2 token PUT), EKS Pod Identity's agent and the API server (by name, so DNS
# too). Expect: internet blocked everywhere except agentgateway-system and tailscale (all their
# pods get HTTPS out); metadata and Pod Identity blocked everywhere (no unlabelled pod has either;
# the event broker's Pod Identity is lab/isolation.sh's pod_identity_only_broker); the API server
# reachable everywhere but `meter`, `attic-push` (Attic and DNS only), and `charts` and `attic`,
# which have no egress at all, not even DNS (`delegate` reaches it for its child conversations'
# ConfigMaps, and otherwise only the kagent gateway, the broker's taint API and meter :9102);
# polygon-mcp, charts-mcp, mail-mcp, delegate-mcp, every ms-broker port and every meter port
# unreachable (only their callers may).
# The default list is Botabot's namespaces (lab/cluster/egress.py --list-namespaces) less
# ate-system and podcertificate-controller-system, which are the platform's (anvil's): no pod is
# made there. Pass namespaces to check only those. KCTX names the kubectl context (anvil-lab).
set -euo pipefail
cd "$(dirname "$0")/.."
KCTX=${KCTX:-anvil-lab}
kubectl() { command kubectl --context "$KCTX" "$@"; }
export KCTX
export -f kubectl
NAMESPACES=${*:-$(python3 lab/cluster/egress.py --list-namespaces | grep -vxE 'ate-system|podcertificate-controller-system' | tr '\n' ' ')}
# Pinned by digest: the probe's own image can't change under the check.
CURL=curlimages/curl:8.11.1@sha256:c1fe1679c34d9784c1b0d1e5f62ac0a79fca01fb6377cdd33e90473c6f9f9a69
NAMESPACES=$NAMESPACES CURL=$CURL bash -s <<'REMOTE'
fail=0
probe='sleep 8   # the network policy agent starts enforcing on a new pod a few seconds after it starts
# Each check in parallel (a blocked one waits its whole 6s), then one line: name=code ...
c() { n=$1; shift; echo "$n=$(curl -s -o /dev/null -m 6 -w "%{http_code}" "$@" || true)" >/tmp/r.$n; }
c net https://example.com &
c meta -X PUT -H "X-aws-ec2-metadata-token-ttl-seconds: 60" http://169.254.169.254/latest/api/token &
c pid http://169.254.170.23/v1/credentials &
c api -k https://kubernetes.default.svc/version &
c polygon http://polygon-mcp.polygon.svc.cluster.local:8080/mcp &
c charts http://charts-mcp.charts.svc.cluster.local:8080/healthz &
c mail http://mail-mcp.mail.svc.cluster.local:8080/mcp &
c broker http://ms-broker.mail.svc.cluster.local:8080/healthz &
c authz http://ms-broker.mail.svc.cluster.local:8081/ &
c dauthz http://ms-broker.mail.svc.cluster.local:8082/ &
c taint http://ms-broker.mail.svc.cluster.local:8083/healthz &
c tauthz http://ms-broker.mail.svc.cluster.local:8084/ &
c delegate http://delegate-mcp.delegate.svc.cluster.local:8080/mcp &
c mpub http://meter.meter.svc.cluster.local:8080/healthz &
c mingest http://meter.meter.svc.cluster.local:9101/healthz &
c mint http://meter.meter.svc.cluster.local:9102/healthz &
wait
echo $(cat /tmp/r.net /tmp/r.meta /tmp/r.pid /tmp/r.api /tmp/r.polygon /tmp/r.charts /tmp/r.mail /tmp/r.broker /tmp/r.authz /tmp/r.dauthz /tmp/r.taint /tmp/r.tauthz /tmp/r.delegate /tmp/r.mpub /tmp/r.mingest /tmp/r.mint)'
for ns in $NAMESPACES; do
  case $ns in agentgateway-system|tailscale) want=open ;; *) want=blocked ;; esac
  name=egress-check-$RANDOM
  jq -n --arg ns "$ns" --arg name "$name" --arg probe "$probe" --arg image "$CURL" '{
    apiVersion: "v1", kind: "Pod", metadata: {name: $name, namespace: $ns},
    spec: {restartPolicy: "Never", automountServiceAccountToken: false,
      securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: "RuntimeDefault"}},
      containers: [{name: "probe", image: $image, command: ["sh", "-c", $probe],
        securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: ["ALL"]}}}]}}' |
    kubectl apply -f - >/dev/null
  kubectl -n "$ns" wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$name" --timeout=90s >/dev/null 2>&1 || true
  out=$(kubectl -n "$ns" logs "$name" 2>&1 | tail -1)
  kubectl -n "$ns" delete pod "$name" --wait=false >/dev/null 2>&1 || true
  get() { sed -nE "s/.*$1=([0-9]+).*/\1/p" <<<"$out"; }
  net=$(get net); meta=$(get meta); pid=$(get pid); api=$(get api); polygon=$(get polygon); charts=$(get charts); ok=yes
  mail=$(get mail); broker=$(get broker); authz=$(get authz)
  dauthz=$(get dauthz); taint=$(get taint); tauthz=$(get tauthz); delegate=$(get delegate)
  mpub=$(get mpub); mingest=$(get mingest); mint=$(get mint)
  if [ "$want" = blocked ]; then [ "$net" = 000 ] || ok=no; else [ -n "$net" ] && [ "$net" != 000 ] || ok=no; fi
  [ "$meta" = 000 ] || ok=no
  [ "$pid" = 000 ] || ok=no      # Pod Identity: no unlabelled pod has it
  [ "$polygon" = 000 ] || ok=no   # only the tools gateway may reach polygon-mcp
  [ "$charts" = 000 ] || ok=no    # and charts-mcp
  [ "$mail" = 000 ] && [ "$broker" = 000 ] && [ "$authz" = 000 ] || ok=no   # only the mail and kagent gateways
  [ "$dauthz" = 000 ] && [ "$taint" = 000 ] && [ "$tauthz" = 000 ] && [ "$delegate" = 000 ] || ok=no
  [ "$mpub" = 000 ] && [ "$mingest" = 000 ] && [ "$mint" = 000 ] || ok=no   # only the kagent/llm gateways, delegate-mcp, namer
  case $ns in meter|charts|attic|attic-push) [ "$api" = 000 ] || ok=no ;; *) [ -n "$api" ] && [ "$api" != 000 ] || ok=no ;; esac
  [ $ok = yes ] && tag=ok || { tag=FAIL; fail=1; }
  printf '  %-4s %-34s internet %-7s  %s\n' $tag "$ns" $want "$out"
done
[ $fail = 0 ] && echo "egress: all checks passed" || { echo "egress: FAILED"; exit 1; }
REMOTE
