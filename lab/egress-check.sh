#!/usr/bin/env bash
# Egress check for lab/cluster/egress.yaml. In each namespace, a throwaway pod with none of the
# labels that grant internet tries the internet, cloud metadata and the API server (by name, so
# DNS too). Expect: internet and metadata blocked everywhere except agentgateway-system and
# tailscale (all their pods get HTTPS out); the API server reachable everywhere; polygon-mcp,
# mail-mcp and ms-broker unreachable (only their gateways may call them).
# Run from your Mac with the VM up. Pass namespaces to check only those.
set -euo pipefail
NAMESPACES=${*:-"default kagent ate-system llm-guard polygon git-broker podcertificate-controller-system local-path-storage mail agentgateway-system tailscale"}
ssh botabot@botabot-lab "NAMESPACES='$NAMESPACES' bash -s" <<'REMOTE'
fail=0
probe='sleep 8   # kindnet starts enforcing on a new pod a few seconds after it starts
c() { curl -s -o /dev/null -m 6 -w "%{http_code}" "$@" || true; }
echo "net=$(c https://example.com) ip=$(c https://1.1.1.1) meta=$(c -H Metadata:true "http://169.254.169.254/metadata/instance?api-version=2021-02-01") api=$(c -k https://kubernetes.default.svc/version) polygon=$(c http://polygon-mcp.polygon.svc.cluster.local:8080/mcp) mail=$(c http://mail-mcp.mail.svc.cluster.local:8080/mcp) broker=$(c http://ms-broker.mail.svc.cluster.local:8080/healthz) authz=$(c http://ms-broker.mail.svc.cluster.local:8081/)"'
for ns in $NAMESPACES; do
  case $ns in agentgateway-system|tailscale) want=open ;; *) want=blocked ;; esac
  name=egress-check-$RANDOM
  jq -n --arg ns "$ns" --arg name "$name" --arg probe "$probe" '{
    apiVersion: "v1", kind: "Pod", metadata: {name: $name, namespace: $ns},
    spec: {restartPolicy: "Never", automountServiceAccountToken: false,
      securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: "RuntimeDefault"}},
      containers: [{name: "probe", image: "curlimages/curl:8.11.1", command: ["sh", "-c", $probe],
        securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: ["ALL"]}}}]}}' |
    kubectl apply -f - >/dev/null
  kubectl -n "$ns" wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$name" --timeout=90s >/dev/null 2>&1 || true
  out=$(kubectl -n "$ns" logs "$name" 2>&1 | tail -1)
  kubectl -n "$ns" delete pod "$name" --wait=false >/dev/null 2>&1 || true
  get() { sed -nE "s/.*$1=([0-9]+).*/\1/p" <<<"$out"; }
  net=$(get net); meta=$(get meta); api=$(get api); polygon=$(get polygon); ok=yes
  mail=$(get mail); broker=$(get broker); authz=$(get authz)
  if [ "$want" = blocked ]; then [ "$net" = 000 ] || ok=no; else [ -n "$net" ] && [ "$net" != 000 ] || ok=no; fi
  [ "$meta" = 000 ] || ok=no
  [ "$polygon" = 000 ] || ok=no   # only the tools gateway may reach polygon-mcp
  [ "$mail" = 000 ] && [ "$broker" = 000 ] && [ "$authz" = 000 ] || ok=no   # only the mail and kagent gateways
  [ -n "$api" ] && [ "$api" != 000 ] || ok=no
  [ $ok = yes ] && tag=ok || { tag=FAIL; fail=1; }
  printf '  %-4s %-34s internet %-7s  %s\n' $tag "$ns" $want "$out"
done
[ $fail = 0 ] && echo "egress: all checks passed" || { echo "egress: FAILED"; exit 1; }
REMOTE
