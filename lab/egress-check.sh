#!/usr/bin/env bash
# Egress check for lab/cluster/egress.yaml. In each namespace, a throwaway pod with none of the
# labels that grant internet tries the internet, cloud metadata and the API server (by name, so
# DNS too). Expect: internet and metadata blocked everywhere except agentgateway-system and
# tailscale (all their pods get HTTPS out); the API server reachable everywhere but `meter` and
# `charts`, which has no egress at all, not even DNS (`delegate` reaches it for its child
# conversations' ConfigMaps, and otherwise only the kagent gateway, the broker's taint API and
# meter :9102); polygon-mcp, charts-mcp,
# mail-mcp, delegate-mcp, every ms-broker port and every meter port unreachable (only their callers
# may).
# Then the one exception to "metadata blocked": a pod with ms-broker's label reaches IMDS (its
# managed identity); it never becomes Ready, so it never takes ms-broker's traffic.
# Run from your Mac with the VM up. Pass namespaces to check only those.
set -euo pipefail
NAMESPACES=${*:-"default kube-system kube-public kube-node-lease kagent ate-system llm-guard polygon git-broker podcertificate-controller-system local-path-storage mail delegate meter charts agentgateway-system tailscale"}
# Pinned by digest: the probe's own image can't change under the check.
CURL=curlimages/curl:8.11.1@sha256:c1fe1679c34d9784c1b0d1e5f62ac0a79fca01fb6377cdd33e90473c6f9f9a69
ssh botabot@botabot-lab "NAMESPACES='$NAMESPACES' CURL='$CURL' bash -s" <<'REMOTE'
fail=0
probe='sleep 8   # kindnet starts enforcing on a new pod a few seconds after it starts
# Each check in parallel (a blocked one waits its whole 6s), then one line: name=code ...
c() { n=$1; shift; echo "$n=$(curl -s -o /dev/null -m 6 -w "%{http_code}" "$@" || true)" >/tmp/r.$n; }
c net https://example.com &
c meta -H Metadata:true "http://169.254.169.254/metadata/instance?api-version=2021-02-01" &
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
echo $(cat /tmp/r.net /tmp/r.meta /tmp/r.api /tmp/r.polygon /tmp/r.charts /tmp/r.mail /tmp/r.broker /tmp/r.authz /tmp/r.dauthz /tmp/r.taint /tmp/r.tauthz /tmp/r.delegate /tmp/r.mpub /tmp/r.mingest /tmp/r.mint)'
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
  net=$(get net); meta=$(get meta); api=$(get api); polygon=$(get polygon); charts=$(get charts); ok=yes
  mail=$(get mail); broker=$(get broker); authz=$(get authz)
  dauthz=$(get dauthz); taint=$(get taint); tauthz=$(get tauthz); delegate=$(get delegate)
  mpub=$(get mpub); mingest=$(get mingest); mint=$(get mint)
  if [ "$want" = blocked ]; then [ "$net" = 000 ] || ok=no; else [ -n "$net" ] && [ "$net" != 000 ] || ok=no; fi
  [ "$meta" = 000 ] || ok=no
  [ "$polygon" = 000 ] || ok=no   # only the tools gateway may reach polygon-mcp
  [ "$charts" = 000 ] || ok=no    # and charts-mcp
  [ "$mail" = 000 ] && [ "$broker" = 000 ] && [ "$authz" = 000 ] || ok=no   # only the mail and kagent gateways
  [ "$dauthz" = 000 ] && [ "$taint" = 000 ] && [ "$tauthz" = 000 ] && [ "$delegate" = 000 ] || ok=no
  [ "$mpub" = 000 ] && [ "$mingest" = 000 ] && [ "$mint" = 000 ] || ok=no   # only the kagent/llm gateways, delegate-mcp, namer
  if [ "$ns" = meter ] || [ "$ns" = charts ]; then [ "$api" = 000 ] || ok=no; else [ -n "$api" ] && [ "$api" != 000 ] || ok=no; fi
  [ $ok = yes ] && tag=ok || { tag=FAIL; fail=1; }
  printf '  %-4s %-34s internet %-7s  %s\n' $tag "$ns" $want "$out"
done
# ms-broker, and only ms-broker, reaches IMDS. A throwaway pod with ms-broker's label gets its
# egress policies; its readiness probe always fails, so it never joins the ms-broker Service.
case " $NAMESPACES " in *" mail "*)
  name=imds-check-$RANDOM
  jq -n --arg name "$name" --arg image "$CURL" '{
    apiVersion: "v1", kind: "Pod", metadata: {name: $name, namespace: "mail", labels: {app: "ms-broker"}},
    spec: {restartPolicy: "Never", automountServiceAccountToken: false,
      securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: "RuntimeDefault"}},
      containers: [{name: "probe", image: $image,
        command: ["sh", "-c", "sleep 8; echo imds=$(curl -s -o /dev/null -m 6 -w %{http_code} -H Metadata:true http://169.254.169.254/metadata/instance?api-version=2021-02-01 || true)"],
        readinessProbe: {exec: {command: ["false"]}},
        securityContext: {allowPrivilegeEscalation: false, capabilities: {drop: ["ALL"]}}}]}}' |
    kubectl apply -f - >/dev/null
  kubectl -n mail wait --for=jsonpath='{.status.phase}'=Succeeded "pod/$name" --timeout=60s >/dev/null 2>&1 || true
  out=$(kubectl -n mail logs "$name" 2>&1 | tail -1)
  kubectl -n mail delete pod "$name" --wait=false >/dev/null 2>&1 || true
  if [ "$out" = imds=200 ]; then tag=ok; else tag=FAIL; fail=1; fi
  printf '  %-4s %-34s %s\n' $tag "mail, labelled app=ms-broker" "IMDS ${out:-no answer} (want 200)"
  ;;
esac
[ $fail = 0 ] && echo "egress: all checks passed" || { echo "egress: FAILED"; exit 1; }
REMOTE
