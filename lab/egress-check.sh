#!/usr/bin/env bash
# Egress check for lab/cluster/egress.yaml. In each namespace, a throwaway pod with none of the
# labels that grant internet tries the internet, cloud metadata and the API server (by name, so
# DNS too). Expect: internet and metadata blocked everywhere except agentgateway-system and
# tailscale (all their pods get HTTPS out); the API server reachable everywhere but `delegate`
# (delegate-mcp reaches only the kagent gateway and the broker's taint API); polygon-mcp,
# mail-mcp, delegate-mcp and every ms-broker port unreachable (only their callers may).
# Then the one exception to "metadata blocked": ms-broker itself reaches IMDS (its managed
# identity), tested from an ephemeral container in its own pod (same network namespace).
# Run from your Mac with the VM up. Pass namespaces to check only those.
set -euo pipefail
NAMESPACES=${*:-"default kagent ate-system llm-guard polygon git-broker podcertificate-controller-system local-path-storage mail delegate agentgateway-system tailscale"}
ssh botabot@botabot-lab "NAMESPACES='$NAMESPACES' bash -s" <<'REMOTE'
fail=0
probe='sleep 8   # kindnet starts enforcing on a new pod a few seconds after it starts
# Each check in parallel (a blocked one waits its whole 6s), then one line: name=code ...
c() { n=$1; shift; echo "$n=$(curl -s -o /dev/null -m 6 -w "%{http_code}" "$@" || true)" >/tmp/r.$n; }
c net https://example.com &
c meta -H Metadata:true "http://169.254.169.254/metadata/instance?api-version=2021-02-01" &
c api -k https://kubernetes.default.svc/version &
c polygon http://polygon-mcp.polygon.svc.cluster.local:8080/mcp &
c mail http://mail-mcp.mail.svc.cluster.local:8080/mcp &
c broker http://ms-broker.mail.svc.cluster.local:8080/healthz &
c authz http://ms-broker.mail.svc.cluster.local:8081/ &
c dauthz http://ms-broker.mail.svc.cluster.local:8082/ &
c taint http://ms-broker.mail.svc.cluster.local:8083/healthz &
c tauthz http://ms-broker.mail.svc.cluster.local:8084/ &
c delegate http://delegate-mcp.delegate.svc.cluster.local:8080/mcp &
wait
echo $(cat /tmp/r.net /tmp/r.meta /tmp/r.api /tmp/r.polygon /tmp/r.mail /tmp/r.broker /tmp/r.authz /tmp/r.dauthz /tmp/r.taint /tmp/r.tauthz /tmp/r.delegate)'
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
  dauthz=$(get dauthz); taint=$(get taint); tauthz=$(get tauthz); delegate=$(get delegate)
  if [ "$want" = blocked ]; then [ "$net" = 000 ] || ok=no; else [ -n "$net" ] && [ "$net" != 000 ] || ok=no; fi
  [ "$meta" = 000 ] || ok=no
  [ "$polygon" = 000 ] || ok=no   # only the tools gateway may reach polygon-mcp
  [ "$mail" = 000 ] && [ "$broker" = 000 ] && [ "$authz" = 000 ] || ok=no   # only the mail and kagent gateways
  [ "$dauthz" = 000 ] && [ "$taint" = 000 ] && [ "$tauthz" = 000 ] && [ "$delegate" = 000 ] || ok=no
  if [ "$ns" = delegate ]; then [ "$api" = 000 ] || ok=no; else [ -n "$api" ] && [ "$api" != 000 ] || ok=no; fi
  [ $ok = yes ] && tag=ok || { tag=FAIL; fail=1; }
  printf '  %-4s %-34s internet %-7s  %s\n' $tag "$ns" $want "$out"
done
# ms-broker, and only ms-broker, reaches IMDS: an ephemeral container shares the pod's network.
case " $NAMESPACES " in *" mail "*)
  pod=$(kubectl -n mail get pod -l app=ms-broker -o jsonpath='{.items[0].metadata.name}')
  dbg=imds-check-$RANDOM
  kubectl -n mail debug "$pod" -c "$dbg" --profile=restricted --image=curlimages/curl:8.11.1 -- \
    curl -s -o /dev/null -m 6 -w 'imds=%{http_code}\n' -H Metadata:true \
    'http://169.254.169.254/metadata/instance?api-version=2021-02-01' >/dev/null
  for _ in $(seq 30); do
    out=$(kubectl -n mail logs "$pod" -c "$dbg" 2>/dev/null | tail -1); [ -n "$out" ] && break; sleep 1
  done
  if [ "$out" = imds=200 ]; then tag=ok; else tag=FAIL; fail=1; fi
  printf '  %-4s %-34s %s\n' $tag "mail/ms-broker (own pod)" "IMDS ${out:-no answer} (want 200)"
  ;;
esac
[ $fail = 0 ] && echo "egress: all checks passed" || { echo "egress: FAILED"; exit 1; }
REMOTE
