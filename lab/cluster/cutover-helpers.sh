# Helpers for the anvil-lab cutover runbook (.superpowers/sdd/2026-12-22-lab-on-eks/cutover-runbook.md)
# and for applying lab/cluster by hand. Source it from the repo root, in bash or zsh:
#
#   . lab/cluster/cutover-helpers.sh
#
# Every apply goes through `step` (a repo manifest, rendered) or `stepf` (a file as it is): the
# manifest is written to a private temp file, refused if empty, diffed (the exit code shown:
# 0 no change, 1 changes, more an error), and applied only after a "y". Nothing here prints a
# secret value. Pipes are avoided where a failure would hide (no reliance on pipefail).

k() { kubectl --context anvil-lab "$@"; }
h() { helm --kube-context anvil-lab "$@"; }
HOST=botabot.snowy-geological.ts.net

# One private scratch directory per shell (mode 700); `rm -rf "$CUTOVER_TMP"` when done.
CUTOVER_TMP=${CUTOVER_TMP:-$(mktemp -d)}
chmod 700 "$CUTOVER_TMP"
_tmp() { [ -d "$CUTOVER_TMP" ] && printf '%s\n' "$CUTOVER_TMP"; }

# A repo manifest as applied: the three templates rendered with an explicit variable list.
render() {
  case "$1" in
    lab/cluster/git-broker.yaml)
      ISSUER=$(jq -r .issuer lab/out/lab.json) JWKS_URI=$(jq -r .jwks_uri lab/out/lab.json) \
      AUDIENCE=$(jq -r .server.client_id lab/out/lab.json) CALLBACK_URL=https://$HOST/github/callback \
      PERSON_CLIENTS="$(jq -r .botabot_client_id lab/out/lab.json),04b07795-8ddb-461a-bbee-02f9e1bf7b46" \
        envsubst '$ISSUER $JWKS_URI $AUDIENCE $CALLBACK_URL $PERSON_CLIENTS' < "$1" ;;
    lab/cluster/kagent-auth.yaml)
      ISSUER=$(jq -r .issuer lab/out/lab.json) JWKS_URI=$(jq -r .jwks_uri lab/out/lab.json) \
      AUDIENCE=$(jq -r .server.client_id lab/out/lab.json) \
        envsubst '$ISSUER $JWKS_URI $AUDIENCE' < "$1" ;;
    lab/cluster/namer.yaml)
      SA_ISSUER=$(jq -r .sa_issuer lab/out/eks.json) SA_JWKS_URI=$(jq -r .sa_jwks_uri lab/out/eks.json) \
        envsubst '$SA_ISSUER $SA_JWKS_URI' < "$1" ;;
    # anthropic-wif.yaml too: its ${pending_ttl} is the refresher's own shell variable.
    *) cat "$1" ;;
  esac
}

# _apply LABEL FILE: refuse empty, diff, ask, apply.
_apply() {
  label=$1 f=$2
  echo "== $label"
  if ! grep -Eq '^kind:|"kind":' "$f" 2>/dev/null; then
    echo "-- $label rendered to nothing (no kind:): not diffing, not applying"; return 1
  fi
  k diff -f "$f"; rc=$?
  echo "-- diff exit $rc (0 no change, 1 changes, more an error)"
  [ "$rc" -gt 1 ] && { echo "-- diff failed for $label: not applying"; return 1; }
  printf 'apply %s? [y/N] ' "$label"; read ok
  if [ "$ok" = y ]; then k apply -f "$f"; else echo "-- skipped $label"; fi
}
step() {
  d=$(_tmp) || return 1
  f="$d/step-$(basename "$1")"
  render "$1" > "$f" || { echo "-- render failed for $1"; return 1; }
  _apply "$1" "$f"
}
stepf() { _apply "$1" "$1"; }

# The Namespace documents the manifests define, with the same pod-security labels, into FILE.
namespaces_file() {
  out=$1; : > "$out"
  for n in charts delegate git-broker llm-guard mail meter polygon; do
    k create namespace "$n" --dry-run=client -o yaml > "$out.one" &&
      k label --local -f "$out.one" pod-security.kubernetes.io/enforce=restricted -o yaml >> "$out" &&
      echo --- >> "$out"
  done
  k create namespace attic --dry-run=client -o yaml >> "$out" && echo --- >> "$out"
  k create namespace attic-push --dry-run=client -o yaml > "$out.one" &&
    k label --local -f "$out.one" pod-security.kubernetes.io/enforce=baseline -o yaml >> "$out"
  rm -f "$out.one"
  grep -c '^kind: Namespace' "$out"
}

# egress_part in|out FILE: egress.yaml's policies inside / outside namespace `tailscale`.
egress_part() {
  python3 -c 'import json,sys
want = sys.argv[1] == "in"
for l in open("lab/cluster/egress.yaml"):
    if l.startswith("{") and (json.loads(l)["metadata"]["namespace"] == "tailscale") == want:
        print("---"); print(l, end="")' "$1" > "$2"
  grep -c '"kind": "NetworkPolicy"' "$2"
}

# copy_secret NAMESPACE NAME...: from the VM's cluster to anvil-lab, through a file in a private
# temp dir (never printed), created only if the export has data.
copy_secret() {
  ns=$1; shift
  d=$(_tmp) || return 1
  for s in "$@"; do
    rm -f "$d/copy.json"
    ssh botabot@botabot-lab "kubectl -n $ns get secret $s -o json" > "$d/copy.raw" 2>/dev/null &&
      jq -e '{apiVersion, kind, type, data, metadata: {name: .metadata.name, namespace: .metadata.namespace, labels: (.metadata.labels // {})}} | select(.data != null)' \
        "$d/copy.raw" > "$d/copy.json" 2>/dev/null &&
      k create -f "$d/copy.json" >/dev/null && echo "copied $ns/$s" || echo "NOT copied: $ns/$s"
    rm -f "$d/copy.raw" "$d/copy.json"
  done
}
# copied_check NAMESPACE: the same github-oauth-/github-link-/m365-link- names on both sides.
copied_check() {
  pat='github-oauth-|github-link-|m365-link-'
  ssh botabot@botabot-lab "kubectl -n $1 get secret -o name" | grep -E "$pat" | sort > "$(_tmp)/vm.names"
  k -n "$1" get secret -o name | grep -E "$pat" | sort > "$(_tmp)/eks.names"
  if diff "$(_tmp)/vm.names" "$(_tmp)/eks.names"; then
    echo "$1: all copied ($(wc -l < "$(_tmp)/vm.names" | tr -d ' ') Secrets)"
  else echo "$1: NOT all copied (above: < only on the VM, > only on anvil-lab)"; fi
}

# kagent_upgrade: Botabot's five kagent keys (install/values/kagent.yaml) on top of what is
# installed. Shows the installed values (provider key dropped), the lab file's auth and runtime
# keys, and the controller config a server dry-run would produce (--hide-secret: the rendered
# Secret kagent-anthropic, which holds the key, is left out), then asks.
kagent_upgrade() {
  d=$(_tmp) || return 1
  chart=oci://ghcr.io/kagent-dev/kagent/helm/kagent
  h history kagent -n kagent
  echo "== installed values (providers.anthropic.apiKey left out)"
  h get values kagent -n kagent -o json | jq -S 'del(.providers.anthropic.apiKey)'
  echo "== the lab file's auth and runtime keys"
  grep -E -A8 '^  server:|^  runtimeDefaults:' lab/cluster/install/values/kagent.yaml
  echo "== server dry-run, secrets hidden: the controller's auth and runtime settings"
  h upgrade kagent "$chart" --version 1.0.1 -n kagent --reuse-values -f lab/cluster/install/values/kagent.yaml \
    --dry-run=server --hide-secret > "$d/kagent-dry.yaml" || { echo "-- dry run failed"; return 1; }
  if grep -q 'kind: Secret' "$d/kagent-dry.yaml"; then
    echo "-- the dry run still rendered a Secret: stopping"; rm -f "$d/kagent-dry.yaml"; return 1
  fi
  grep -E '^[[:space:]]*(mode|userIdClaim|authority|controlPlaneUrl|gatewayUrl):' "$d/kagent-dry.yaml"
  rm -f "$d/kagent-dry.yaml"
  printf 'upgrade kagent? [y/N] '; read ok
  [ "$ok" = y ] || { echo "-- skipped the kagent upgrade"; return 0; }
  h upgrade kagent "$chart" --version 1.0.1 -n kagent --reuse-values -f lab/cluster/install/values/kagent.yaml \
    --wait --wait-for-jobs --history-max 2 --timeout 5m
}

# For `sh -c "$JWT_OK" FILE` inside a container: a JWT file's length and prefix, never its content.
JWT_OK='f=$0; if [ -s "$f" ] && [ "$(head -c 3 "$f")" = eyJ ]; then echo "ok: JWT, $(wc -c < "$f") bytes"; else echo "BAD: missing, unreadable or not a JWT"; fi'
