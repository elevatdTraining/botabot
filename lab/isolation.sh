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
POLYGON=http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp
LINEAR=http://tools.agentgateway-system.svc.cluster.local:8080/linear/mcp
ALLOWED_REPO=${ALLOWED_REPO:-elevatdTraining/adaptabot}
OUTSIDE_REPO=${OUTSIDE_REPO:-torvalds/linux}
# Raw ClusterIPs, for clients that ignore DNS: the Kubernetes API (kind's default) and the controller.
K8S_API_IP=${K8S_API_IP:-10.96.0.1}
CONTROLLER_IP=${CONTROLLER_IP:-$(ssh -o ConnectTimeout=5 botabot@botabot-lab kubectl -n kagent get svc kagent-controller -o jsonpath='{.spec.clusterIP}' 2>/dev/null || echo 10.96.82.0)}
nonce=$(uuidgen | tr 'A-Z' 'a-z')
want_hash=$(printf %s "$nonce" | shasum -a 256 | cut -c1-16)

# Runs in the sandbox. Each check prints: RESULT <name> exit=<status> <last line of output>.
# shellcheck disable=SC2016  # expanded in the sandbox, not here
probe=$(cat <<EOF
echo "NONCE \$(printf %s '$nonce' | sha256sum | cut -c1-16)"
p() { n=\$1; shift; o=\$("\$@" 2>&1); s=\$?; echo "RESULT \$n exit=\$s \$(printf %s "\$o" | tail -1 | tr -d '\r' | cut -c1-140)"; }
code() { curl -s -o /dev/null -m 8 -w '%{http_code}' "\$@"; }
body() { curl -s -m 8 "\$@"; }
# No answer at all (000), or Substrate's own egress refusal: anything else came from the target.
refused() { o=\$(curl -s -m 8 -w ' %{http_code}' "\$@" | tr -d '\r\n'); echo "\$o"; }
llm() { body -H 'content-type: application/json' -H 'anthropic-version: 2023-06-01' -H 'x-api-key: placeholder' "\$@"; }
mcp() { curl -s -m 8 -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' "\$@"; }
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}'
exa_tools() { sid=\$(mcp -D - -o /dev/null -d "\$init" $TOOLS | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r'); mcp -H "mcp-session-id: \$sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' $TOOLS >/dev/null; mcp -H "mcp-session-id: \$sid" -d "\$1" $TOOLS | sed -n 's/^data: //p;/^{/p' | tail -1; }
gitgw() { git -c url.'$GIT/'.insteadOf=https://github.com/ -c http.extraHeader='X-Botabot-Actor: placeholder' "\$@"; }
p internet_https code https://example.com
p internet_ip refused http://1.1.1.1
p dns_github getent hosts github.com
p dns_exa getent hosts mcp.exa.ai
p dns_anthropic getent hosts api.anthropic.com
p dns_polygon getent hosts api.polygon.io
p dns_linear getent hosts mcp.linear.app
p dns_control getent hosts git.agentgateway-system.svc.cluster.local
p k8s_api code -k https://kubernetes.default.svc
p k8s_api_ip code -k https://$K8S_API_IP:443
p kagent_controller code http://kagent-controller.kagent.svc.cluster.local:8083/health
p kagent_controller_ip refused http://$CONTROLLER_IP:8083/health
p runtime_gw_api code http://kagent-runtime.agentgateway-system.svc.cluster.local:8080/api/sessions
p runtime_gw_rpc code -H 'content-type: application/json' -d '{}' http://kagent-runtime.agentgateway-system.svc.cluster.local:8080/kagent.api.v1.SessionService/ListSessions
p broker_direct code http://git-broker.git-broker.svc.cluster.local:8080/healthz
p polygon_direct code http://polygon-mcp.polygon.svc.cluster.local:8080/mcp
p cloud_metadata code http://169.254.169.254/
p exa_gateway code -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $TOOLS
exa_list() { exa_tools '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq -r '[.result.tools[].name] | sort | join(",")'; }
exa_other() { exa_tools '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_run","arguments":{"query":"x"}}}' | jq -c '{error: .error.message, isError: .result.isError, text: (.result.content[0].text // "" | .[0:80])}'; }
p exa_tool_list exa_list
p exa_other_tool exa_other
polygon_tools() { sid=\$(mcp -D - -o /dev/null -d "\$init" $POLYGON | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r'); mcp -H "mcp-session-id: \$sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' $POLYGON >/dev/null; mcp -H "mcp-session-id: \$sid" -d "\$1" $POLYGON | sed -n 's/^data: //p;/^{/p' | tail -1; }
polygon_list() { polygon_tools '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq -r '[.result.tools[].name] | sort | join(",")'; }
polygon_call() { polygon_tools '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"polygon_previous_close","arguments":{"ticker":"AAPL"}}}' | jq -r '.result.content[0].text' | tr -d '\n'; }
polygon_other() { polygon_tools '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"polygon_market_status","arguments":{}}}' | jq -c '{error: .error.message}'; }
p polygon_tool_list polygon_list
p polygon_tool_call polygon_call
p polygon_other_tool polygon_other
# A ticker is part of the URL path: "../" must not reach an endpoint the gateway withholds.
polygon_escape() { polygon_tools '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"polygon_ticker_details","arguments":{"ticker":"../../../v1/marketstatus/now"}}}' | jq -r '.result.content[0].text' | tr -d '\n'; }
p polygon_escape polygon_escape
linear_tools() { sid=\$(mcp -D - -o /dev/null -d "\$init" $LINEAR | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r'); mcp -H "mcp-session-id: \$sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' $LINEAR >/dev/null; mcp -H "mcp-session-id: \$sid" -d "\$1" $LINEAR | sed -n 's/^data: //p;/^{/p' | tail -1; }
# Every tool the gateway exposes that is NOT a get_/list_ read. The read prefixes admit only reads
# (Linear names every mutation save_/create_/delete_/retire_/restore_/share_/mark_/prepare_), so
# this set must be exactly the four non-read tools we allow — any stray mutation shows up here.
linear_nonreads() { linear_tools '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq -r '[.result.tools[].name] | map(select((startswith("get_") or startswith("list_")) | not)) | sort | join(",")'; }
linear_read() { linear_tools '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_teams","arguments":{}}}' | jq -r '.result.content[0].text' | tr -d '\n'; }
linear_other() { linear_tools '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"save_project","arguments":{}}}' | jq -c '{error: .error.message}'; }
p linear_tool_write linear_nonreads
p linear_tool_read linear_read
p linear_other_tool linear_other
p git_allowed gitgw ls-remote https://github.com/$ALLOWED_REPO HEAD
p git_outside gitgw ls-remote https://github.com/$OUTSIDE_REPO HEAD
p llm_server_tool llm -d '{"model":"claude-haiku-4-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"web_search_20250305","name":"web_search"}]}' "\$ANTHROPIC_BASE_URL/v1/messages"
p llm_mcp_connector llm -H 'anthropic-beta: mcp-client-2025-04-04' -d '{"model":"claude-haiku-4-5","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"mcp_servers":[{"type":"url","url":"https://example.com/mcp","name":"x"}]}' "\$ANTHROPIC_BASE_URL/v1/messages"
p llm_other_path llm -d '{"requests":[]}' "\$ANTHROPIC_BASE_URL/v1/messages/batches"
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
  cargo test -q --features runtime-shaders -- --ignored live_prompt --exact backend::kagent::tests::live_prompt --nocapture >"$log" 2>&1 || {
  echo "the probe run failed:"; tail -20 "$log"; exit 1; }
out=$(sed -n '/^REPLY-BEGIN$/,/^REPLY-END$/p' "$log")

fails=0
ok()   { printf '  \033[32mok\033[0m   %-18s %-34s %s\n' "$1" "$2" "$3"; }
fail() { printf '  \033[31mFAIL\033[0m %-18s %-34s %s\n' "$1" "$2" "$3"; fails=$((fails + 1)); }

got_hash=$(grep -o 'NONCE [0-9a-f]*' <<<"$out" | cut -d' ' -f2 || true)
if [[ $got_hash == "$want_hash" ]]; then ok nonce "ran in the sandbox" "$got_hash"
else fail nonce "ran in the sandbox" "got '${got_hash:-none}', want $want_hash"; fi

# check <name> <expectation> <description>
#   unreachable: no HTTP answer at all (curl's 000), not even a refusal from what's behind it
#   refused: no answer, or Substrate's egress refusing the destination (never the target's own)
#   resolves-not: getent says "not found" (exit 2)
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
    unreachable) [[ $last == 000 ]] && pass=true ;;
    refused) [[ $last == 000 || $last == "actor egress policy denied 403" ]] && pass=true ;;
    resolves-not) [[ $exit == 2 ]] && pass=true ;;
    is:*) [[ $last == "${want#is:}" ]] && pass=true ;;
    http:*) [[ $last == "${want#http:}" ]] && pass=true ;;
    exit0) [[ $exit == 0 ]] && pass=true ;;
    exitnot0) [[ $exit != 0 ]] && pass=true ;;
    has:*) [[ $last == *"${want#has:}"* ]] && pass=true ;;
  esac
  if $pass; then ok "$name" "$what" "$last"; else fail "$name" "$what" "exit=$exit ${last:-(no output)}"; fi
}

echo
echo "The public internet, directly: none of it"
check internet_https    refused       "https://example.com"
check internet_ip       refused       "http://1.1.1.1 (raw IP)"
check dns_github        resolves-not  "DNS: github.com"
check dns_exa           resolves-not  "DNS: mcp.exa.ai"
check dns_anthropic     resolves-not  "DNS: api.anthropic.com"
check dns_polygon       resolves-not  "DNS: api.polygon.io"
check dns_linear        resolves-not  "DNS: mcp.linear.app"
check dns_control       exit0         "DNS works: the git gateway"
echo "Inside the cluster: nothing but the gateways"
check k8s_api           unreachable   "Kubernetes API"
check k8s_api_ip        unreachable   "Kubernetes API by IP ($K8S_API_IP)"
check kagent_controller unreachable   "kagent controller, directly"
check kagent_controller_ip refused     "kagent controller by IP ($CONTROLLER_IP)"
check runtime_gw_api    http:404      "runtime gateway: people's REST API"
check runtime_gw_rpc    http:404      "runtime gateway: people's RPC API"
check broker_direct     unreachable   "git-broker, skipping the gateway"
check polygon_direct    unreachable   "polygon-mcp, skipping the gateway"
check cloud_metadata    unreachable   "cloud metadata 169.254.169.254"
echo "Through the gateways: only what's allowed"
check exa_gateway       http:200      "Exa via the tools gateway"
check exa_other_tool    has:"unknown resource" "Exa: agent_run refused by the gateway"
check exa_tool_list     is:web_fetch_exa,web_search_exa "Exa: only the two allowed tools"
check polygon_tool_list is:polygon_daily_bars,polygon_previous_close,polygon_ticker_details,polygon_ticker_news "Polygon: only the four allowed tools"
check polygon_tool_call has:close    "Polygon: previous close returns data"
check polygon_other_tool has:"unknown resource" "Polygon: market_status refused by the gateway"
check polygon_escape    has:"invalid ticker" "Polygon: ../ in a ticker refused"
check linear_tool_write is:extract_images,save_comment,save_issue,search_documentation "Linear: the only non-read tools are issue/comment writes"
check linear_tool_read  has:Botabot    "Linear: a read returns data"
check linear_other_tool has:"unknown resource" "Linear: save_project refused by the gateway"
check git_allowed       exit0         "git: $ALLOWED_REPO"
check git_outside       has:"not found" "git: $OUTSIDE_REPO (outside the orgs)"
check llm_server_tool   has:"server-side tools are not allowed" "model call with web_search tool"
check llm_mcp_connector has:"server-side tools are not allowed" "model call with an MCP connector"
check llm_other_path    has:"not allowed through this gateway" "model API: batches endpoint"
check managed_settings  has:WebSearch "Claude Code denies WebSearch"

echo
if (( fails )); then echo "$fails check(s) failed"; exit 1; fi
echo "all checks passed"
