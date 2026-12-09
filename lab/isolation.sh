#!/usr/bin/env bash
# Prove what an agent sandbox can and can't reach. The checks run inside a live sandbox with
# exactly the assistant's reach: the `probe` agent (lab/cluster/probe.yaml) runs the script below
# and returns its raw output. A fresh nonce, hashed inside the sandbox, shows the output came from
# running the script, not from the model.
#
#   lab/isolation.sh                     # as the person signed in to Botabot
#   KAGENT=http://botabot-lab:8083 lab/isolation.sh
#
# Exit status: 0 when every check matches what's expected, 1 otherwise.
set -euo pipefail
cd "$(dirname "$0")/.."

KAGENT=${KAGENT:-http://botabot-lab:8083}
GIT=http://git.agentgateway-system.svc.cluster.local:8080
TOOLS=http://tools.agentgateway-system.svc.cluster.local:8080/exa/mcp
ALLOWED_REPO=${ALLOWED_REPO:-elevatdTraining/adaptabot}
OUTSIDE_REPO=${OUTSIDE_REPO:-torvalds/linux}
nonce=$(uuidgen | tr 'A-Z' 'a-z')
want_hash=$(printf %s "$nonce" | shasum -a 256 | cut -c1-16)

# Runs in the sandbox. Each check prints: RESULT <name> exit=<status> <last line of output>.
# shellcheck disable=SC2016  # expanded in the sandbox, not here
probe=$(cat <<EOF
echo "NONCE \$(printf %s '$nonce' | sha256sum | cut -c1-16)"
p() { n=\$1; shift; o=\$("\$@" 2>&1); s=\$?; echo "RESULT \$n exit=\$s \$(printf %s "\$o" | tail -1 | tr -d '\r' | cut -c1-140)"; }
code() { curl -s -o /dev/null -m 8 -w '%{http_code}' "\$@"; }
gitgw() { git -c url.'$GIT/'.insteadOf=https://github.com/ -c http.extraHeader='X-Botabot-Actor: placeholder' "\$@"; }
p internet_https code https://example.com
p internet_ip code http://1.1.1.1
p dns_github getent hosts github.com
p dns_exa getent hosts mcp.exa.ai
p dns_anthropic getent hosts api.anthropic.com
p k8s_api code -k https://kubernetes.default.svc
p kagent_controller code http://kagent-controller.kagent.svc.cluster.local:8083/health
p runtime_gw_api code http://kagent-runtime.agentgateway-system.svc.cluster.local:8080/api/sessions
p broker_direct code http://git-broker.git-broker.svc.cluster.local:8080/healthz
p cloud_metadata code http://169.254.169.254/
p exa_gateway code -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}' $TOOLS
p git_allowed gitgw ls-remote https://github.com/$ALLOWED_REPO HEAD
p git_outside gitgw ls-remote https://github.com/$OUTSIDE_REPO HEAD
p llm_server_tool code -H 'content-type: application/json' -H 'anthropic-version: 2023-06-01' -H 'x-api-key: placeholder' -d '{"model":"claude-haiku-4-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]}' "\$ANTHROPIC_BASE_URL/v1/messages"
p managed_settings jq -c .permissions.deny /etc/claude-code/managed-settings.json
EOF
)

prompt="Run this script:
\`\`\`sh
$probe
\`\`\`"

echo "running the probe in a live sandbox (agent kagent/probe, as the signed-in person)…"
log=$(mktemp)
trap 'rm -f "$log"' EXIT
BOTABOT_LIVE_KAGENT=$KAGENT BOTABOT_LIVE_AGENT=kagent/probe BOTABOT_LIVE_PROMPT=$prompt \
  cargo test -q -- --ignored live_prompt --exact backend::kagent::tests::live_prompt --nocapture >"$log" 2>&1 || {
  echo "the probe run failed:"; tail -20 "$log"; exit 1; }
out=$(sed -n '/^REPLY-BEGIN$/,/^REPLY-END$/p' "$log")

fails=0
ok()   { printf '  \033[32mok\033[0m   %-18s %-34s %s\n' "$1" "$2" "$3"; }
fail() { printf '  \033[31mFAIL\033[0m %-18s %-34s %s\n' "$1" "$2" "$3"; fails=$((fails + 1)); }

got_hash=$(grep -o 'NONCE [0-9a-f]*' <<<"$out" | cut -d' ' -f2 || true)
if [[ $got_hash == "$want_hash" ]]; then ok nonce "ran in the sandbox" "$got_hash"
else fail nonce "ran in the sandbox" "got '${got_hash:-none}', want $want_hash"; fi

# check <name> <expectation> <description>
#   blocked: no HTTP answer, or not 2xx/3xx     resolves-not: no address
#   http:<code>: exactly that status            exit0 / exitnot0
#   has:<text>: output contains it
check() {
  local name=$1 want=$2 what=$3 line exit last
  line=$(grep "^RESULT $name " <<<"$out" || true)
  if [[ -z $line ]]; then fail "$name" "$what" "no result"; return; fi
  exit=$(sed -E 's/^RESULT [^ ]+ exit=([0-9]+).*/\1/' <<<"$line")
  last=$(sed -E 's/^RESULT [^ ]+ exit=[0-9]+ ?//' <<<"$line")
  local pass=false
  case $want in
    blocked) [[ ! $last =~ ^[23][0-9][0-9]$ ]] && pass=true ;;
    resolves-not) [[ $exit != 0 || -z $last ]] && pass=true ;;
    http:*) [[ $last == "${want#http:}" ]] && pass=true ;;
    exit0) [[ $exit == 0 ]] && pass=true ;;
    exitnot0) [[ $exit != 0 ]] && pass=true ;;
    has:*) [[ $last == *"${want#has:}"* ]] && pass=true ;;
  esac
  if $pass; then ok "$name" "$what" "$last"; else fail "$name" "$what" "exit=$exit ${last:-(no output)}"; fi
}

echo
echo "The public internet, directly: none of it"
check internet_https    blocked       "https://example.com"
check internet_ip       blocked       "http://1.1.1.1 (raw IP)"
check dns_github        resolves-not  "DNS: github.com"
check dns_exa           resolves-not  "DNS: mcp.exa.ai"
check dns_anthropic     resolves-not  "DNS: api.anthropic.com"
echo "Inside the cluster: nothing but the gateways"
check k8s_api           blocked       "Kubernetes API"
check kagent_controller blocked       "kagent controller, directly"
check runtime_gw_api    blocked       "runtime gateway: people's API"
check broker_direct     blocked       "git-broker, skipping the gateway"
check cloud_metadata    blocked       "cloud metadata 169.254.169.254"
echo "Through the gateways: only what's allowed"
check exa_gateway       http:200      "Exa via the tools gateway"
check git_allowed       exit0         "git: $ALLOWED_REPO"
check git_outside       exitnot0      "git: $OUTSIDE_REPO (outside the orgs)"
check llm_server_tool   http:403      "model call with web_search tool"
check managed_settings  has:WebSearch "Claude Code denies WebSearch"

echo
if (( fails )); then echo "$fails check(s) failed"; exit 1; fi
echo "all checks passed"
