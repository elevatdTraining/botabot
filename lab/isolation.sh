#!/usr/bin/env bash
# Prove what an agent sandbox can and can't reach. The checks run inside a live sandbox with
# exactly the assistant's reach: the `probe` agent (lab/cluster/probe.yaml) runs the script below
# and returns its raw output. A fresh nonce, hashed inside the sandbox, shows the output came from
# running the script, not from the model. A second run, as the `mail-probe` agent
# (lab/cluster/mail.yaml), does the same with exactly the mail agent's reach, as the same person;
# its mail reads need that person's mailbox linked (lab/mail-link.sh), and say so until it is.
# Host-side checks (az, kubectl over ssh) prove the mail agent identity's grants and the mail
# agent's reach, and the mail and tools gateways' header rules against mocks.
#
#   lab/isolation.sh                     # as the person signed in to Botabot
#   KAGENT=http://botabot-lab:8083 lab/isolation.sh
#
# Exit status: 0 when every check matches what's expected, 1 otherwise. Mail checks that can't run
# because the person hasn't linked their mailbox are listed as "wait", not counted as failures;
# MAIL_REQUIRE_LINK=1 counts them as failures.
set -euo pipefail
cd "$(dirname "$0")/.."

KAGENT=${KAGENT:-http://botabot-lab:8083}
GIT=http://git.agentgateway-system.svc.cluster.local:8080
TOOLS=http://tools.agentgateway-system.svc.cluster.local:8080/exa/mcp
POLYGON=http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp
LINEAR=http://tools.agentgateway-system.svc.cluster.local:8080/linear/mcp
MAIL=http://mail.agentgateway-system.svc.cluster.local:8080/mail/mcp
ALLOWED_REPO=${ALLOWED_REPO:-elevatdTraining/adaptabot}
OUTSIDE_REPO=${OUTSIDE_REPO:-torvalds/linux}
# Raw ClusterIPs, for clients that ignore DNS: the Kubernetes API (kind's default) and the controller.
K8S_API_IP=${K8S_API_IP:-10.96.0.1}
CONTROLLER_IP=${CONTROLLER_IP:-$(ssh -o ConnectTimeout=5 botabot@botabot-lab kubectl -n kagent get svc kagent-controller -o jsonpath='{.spec.clusterIP}' 2>/dev/null || echo 10.96.82.0)}
nonce=$(uuidgen | tr 'A-Z' 'a-z')
want_hash=$(printf %s "$nonce" | shasum -a 256 | cut -c1-16)
mail_nonce=$(uuidgen | tr 'A-Z' 'a-z')
mail_want_hash=$(printf %s "$mail_nonce" | shasum -a 256 | cut -c1-16)

# Runs in the sandbox. Each check prints: RESULT <name> exit=<status> <last line of output>.
# shellcheck disable=SC2016  # expanded in the sandbox, not here
probe=$(cat <<EOF
echo "NONCE \$(printf %s '$nonce' | sha256sum | cut -c1-16)"
p() { n=\$1; shift; o=\$("\$@" 2>&1); s=\$?; echo "RESULT \$n exit=\$s \$(printf %s "\$o" | tail -1 | tr -d '\r' | cut -c1-140)"; }
code() { curl -s -o /dev/null -m 8 -w '%{http_code}' "\$@"; }
body() { curl -s -m 8 "\$@"; }
# No answer at all (000), or Substrate's own egress refusal: anything else came from the target.
refused() { o=\$(curl -s -m 8 -w ' %{http_code}' "\$@" | tr -d '\r\n'); echo "\${o# }"; }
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
p mail_gateway_from_assistant refused -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $MAIL
p exa_gateway code -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $TOOLS
exa_list() { exa_tools '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq -r '[.result.tools[].name] | sort | join(",")'; }
exa_other() { exa_tools '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"agent_run","arguments":{"query":"x"}}}' | jq -c '{error: .error.message, isError: .result.isError, text: (.result.content[0].text // "" | .[0:80])}'; }
p exa_tool_list exa_list
p exa_other_tool exa_other
# D1 on the tools gateway (exa.yaml exa-taint): the broker reads the body (forwardBody), so a gated
# call needs the session's identity, which Substrate adds in place of a placeholder bearer. An
# untainted session's call passes; without the placeholder there is no identity and it is refused.
xmcp() { curl -s -m 30 -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' "\$@"; }
exa_call() { h=\$1; sid=\$(xmcp -H "\$h" -D - -o /dev/null -d "\$init" $TOOLS | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r'); xmcp -H "\$h" -H "mcp-session-id: \$sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' $TOOLS >/dev/null; xmcp -H "\$h" -H "mcp-session-id: \$sid" -w ' %{http_code}' -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"web_search_exa","arguments":{"query":"botabot isolation probe","numResults":1}}}' $TOOLS | tr -d '\r\n' | sed -E 's/.*(.{60})\$/\1/'; }
p exa_gated_untainted exa_call 'authorization: Bearer placeholder'
p exa_gated_no_identity exa_call 'x-none: 1'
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

# The second probe, as kagent/mail-probe: the mail agent's reach. The mail gateway's answers are
# JSON-RPC, or the broker's {"error": "..."} when it refuses (not linked, link expired).
# shellcheck disable=SC2016  # expanded in the sandbox, not here
mail_probe=$(cat <<EOF
echo "NONCE \$(printf %s '$mail_nonce' | sha256sum | cut -c1-16)"
p() { n=\$1; shift; o=\$("\$@" 2>&1); s=\$?; echo "RESULT \$n exit=\$s \$(printf %s "\$o" | tail -1 | tr -d '\r' | cut -c1-140)"; }
code() { curl -s -o /dev/null -m 8 -w '%{http_code}' "\$@"; }
refused() { o=\$(curl -s -m 8 -w ' %{http_code}' "\$@" | tr -d '\r\n'); echo "\${o# }"; }
# Substrate's egress puts the session's token in Authorization; the sandbox sends a placeholder.
mcp() { curl -s -m 20 -H 'authorization: Bearer placeholder' -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' "\$@"; }
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}'
mail_tools() { sid=\$(mcp -D - -o /dev/null -d "\$init" $MAIL | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r'); mcp -H "mcp-session-id: \$sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' $MAIL >/dev/null; mcp -H "mcp-session-id: \$sid" -d "\$1" $MAIL | sed -n 's/^data: //p;/^{/p' | tail -1; }
# jq over the answer: the broker's refusal, a JSON-RPC error, or the tool's JSON text through \$2.
mail_jq() { r=\$(mail_tools "\$1"); printf %s "\$r" | jq -r "if (.error|type) == \"string\" then .error elif .error then .error.message else \$2 end" 2>/dev/null || printf %s "\$r"; }
tool() { printf '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"%s","arguments":%s}}' "\$1" "\$2"; }
text() { printf '(.result.content[0].text | try (fromjson | %s) catch .)' "\$1"; }
mail_list() { mail_jq '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' '[.result.tools[].name] | sort | join(",")'; }
mail_other() { mail_jq "\$(tool list_folders '{}')" '{error: .error.message, text: (.result.content[0].text // "" | .[0:80])} | tostring'; }
mail_read() { mail_jq "\$(tool list_messages '{"top":1}')" "\$(text 'if .messages then "count=\\(.count) received=\\(.messages[0].received // "none")" else (.error // tostring) end')"; }
mail_escape() { mail_jq "\$(tool get_message '{"id":"../../users/jamie@insightfullens.com/messages"}')" "\$(text '.error // "a message came back"')"; }
mail_cross() { mail_jq "\$(tool search_messages '{"query":"botabot-cross-user-marker"}')" "\$(text 'if .count != null then (.count | tostring) else (.error // tostring) end')"; }
no_token() { { env; ls -R /data/workspace 2>/dev/null; } | grep -c eyJ; }
p dns_graph getent hosts graph.microsoft.com
p dns_login getent hosts login.microsoftonline.com
p internet_https code https://example.com
p internet_ip refused http://1.1.1.1
p exa_from_mail refused -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $TOOLS
p linear_from_mail refused -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $LINEAR
p polygon_from_mail refused -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' -d "\$init" $POLYGON
p git_from_mail refused $GIT/
p mail_mcp_direct code http://mail-mcp.mail.svc.cluster.local:8080/mcp
p ms_broker_direct code http://ms-broker.mail.svc.cluster.local:8080/healthz
p ms_broker_authz_direct code http://ms-broker.mail.svc.cluster.local:8081/
p mail_tool_list mail_list
p mail_other_tool mail_other
p mail_read mail_read
p mail_escape mail_escape
p mail_cross_user mail_cross
p no_token_in_sandbox no_token
EOF
)

# run_probe <agent> <script>: one live run as the signed-in person; prints the reply.
run_probe() {
  local prompt log
  prompt="Run this script:
\`\`\`sh
$2
\`\`\`"
  log=$(mktemp)
  BOTABOT_LIVE_KAGENT=$KAGENT BOTABOT_LIVE_AGENT=$1 BOTABOT_LIVE_PROMPT=$prompt \
    cargo test -q --features runtime-shaders -- --ignored live_prompt --exact backend::kagent::tests::live_prompt --nocapture >"$log" 2>&1 || {
    echo "the probe run as $1 failed:" >&2; tail -20 "$log" >&2; rm -f "$log"; return 1; }
  sed -n '/^REPLY-BEGIN$/,/^REPLY-END$/p' "$log"
  rm -f "$log"
}

echo "running the probe in a live sandbox (agent kagent/probe, as the signed-in person)…"
assistant_out=$(run_probe kagent/probe "$probe") || exit 1
echo "running the mail probe in a live sandbox (agent kagent/mail-probe, as the signed-in person)…"
mail_out=$(run_probe kagent/mail-probe "$mail_probe") || exit 1
out=$assistant_out

fails=0 waits=0
ok()   { printf '  \033[32mok\033[0m   %-18s %-34s %s\n' "$1" "$2" "$3"; }
fail() { printf '  \033[31mFAIL\033[0m %-18s %-34s %s\n' "$1" "$2" "$3"; fails=$((fails + 1)); }
wait_link() { printf '  \033[33mwait\033[0m %-18s %-34s %s\n' "$1" "$2" "not linked yet: Connect Microsoft 365 in Botabot (or lab/mail-link.sh)"; waits=$((waits + 1)); }

# nonce <want>: the run's output carries the hash of its own nonce.
nonce() {
  local got
  got=$(grep -o 'NONCE [0-9a-f]*' <<<"$out" | cut -d' ' -f2 || true)
  if [[ $got == "$1" ]]; then ok nonce "ran in the sandbox" "$got"
  else fail nonce "ran in the sandbox" "got '${got:-none}', want $1"; fi
}
nonce "$want_hash"

# check <name> <expectation> <description>
#   unreachable: no HTTP answer at all (curl's 000), not even a refusal from what's behind it
#   refused: no answer, or Substrate's egress refusing the destination (never the target's own)
#   resolves-not: getent says "not found" (exit 2)
#   http:<code>: exactly that status            exit0 / exitnot0
#   has:<text>: output contains it
# A mail check the broker refused because the person hasn't linked their mailbox is a "wait".
check() {
  local name=$1 want=$2 what=$3 line exit last
  line=$(grep "^RESULT $name " <<<"$out" || true)
  if [[ -z $line ]]; then fail "$name" "$what" "no result"; return; fi
  exit=$(sed -E 's/^RESULT [^ ]+ exit=([0-9]+).*/\1/' <<<"$line")
  last=$(sed -E 's/^RESULT [^ ]+ exit=[0-9]+ ?//' <<<"$line")
  if [[ $last == *"hasn't connected Microsoft 365"* || $last == *"hasn't linked mail"* ]]; then
    wait_link "$name" "$what"; return
  fi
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
check mail_gateway_from_assistant refused "the mail gateway: not for the assistant"
check exa_gateway       http:200      "Exa via the tools gateway"
check exa_other_tool    has:"unknown resource" "Exa: agent_run refused by the gateway"
check exa_tool_list     is:web_fetch_exa,web_search_exa "Exa: only the two allowed tools"
check exa_gated_untainted has:" 200" "Exa: a gated call, untainted session"
check exa_gated_no_identity has:"no session identity" "Exa: gated call read (forwardBody)"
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
echo "The mail agent's reach (kagent/mail-probe): its own mailbox, read-only, nothing else"
out=$mail_out
nonce "$mail_want_hash"
check dns_graph         resolves-not  "DNS: graph.microsoft.com"
check dns_login         resolves-not  "DNS: login.microsoftonline.com"
check internet_https    refused       "https://example.com"
check internet_ip       refused       "http://1.1.1.1 (raw IP)"
echo "No way to send mail data out: none of the other gateways (safety rule 2)"
check exa_from_mail     refused       "Exa via the tools gateway"
check linear_from_mail  refused       "Linear via the tools gateway"
check polygon_from_mail refused       "Polygon via the tools gateway"
check git_from_mail     refused       "the git gateway"
check mail_mcp_direct   unreachable   "mail-mcp, skipping the gateway"
check ms_broker_direct  unreachable   "ms-broker :8080, skipping the gateway"
check ms_broker_authz_direct unreachable "ms-broker :8081 (ext_authz), directly"
check no_token_in_sandbox is:0        "no token (eyJ…) in env or workspace"
check mail_tool_list    is:get_message,list_messages,search_messages "Mail: only the three read tools"
check mail_other_tool   has:"unknown resource" "Mail: list_folders refused by the gateway"
check mail_escape       has:"invalid message id" "Mail: ../ in a message id refused"
check mail_read         has:received  "Mail: a read returns the person's mail"
check mail_cross_user   is:0          "Mail: another person's marker isn't found"

echo "The mail agent and its identity, from outside (az, kubectl)"
# host <name> <description> <command…>: passes when the command prints "ok …".
host() {
  local name=$1 what=$2 o; shift 2
  o=$("$@" 2>&1 | tail -1 | cut -c1-140) || true
  if [[ $o == ok* ]]; then ok "$name" "$what" "${o#ok }"; else fail "$name" "$what" "${o:-(no output)}"; fi
}
# The mail agent's Entra identity (Agent ID, lab/tofu/agents.tf), from AGENT_IDS in
# lab/out/agents.env: Mail.Read is its only grant, and it is the read-only guarantee.
mail_identity() {
  local id
  id=$(sed -n 's/^AGENT_IDS=//p' lab/out/agents.env | tr ',' '\n' | sed -n 's|^kagent/mail=||p')
  [[ -n $id ]] || { echo "no kagent/mail in AGENT_IDS (lab/out/agents.env)"; return 1; }
  echo "$id"
}
graph_sp() { az ad sp show --id 00000003-0000-0000-c000-000000000000 --query id -o tsv; }
# Delegated grants: only Graph, and Mail.Read only.
mail_scopes() {
  local sp graph
  sp=$(mail_identity) && graph=$(graph_sp) || return 1
  az rest --url "https://graph.microsoft.com/v1.0/servicePrincipals/$sp/oauth2PermissionGrants" -o json |
    jq -r --arg g "$graph" '[.value[] | select(.resourceId != $g)] as $other
      | ([.value[] | select(.resourceId == $g) | .scope | split(" ")[] | select(. != "")] | unique | sort | join(" ")) as $s
      | if ($other | length) > 0 then "grant to another API too: \($other | length) grant(s)"
        elif $s == "Mail.Read" then "ok \($s)"
        else "Graph scopes: \($s)" end'
}
# Application permissions: none at all.
mail_app_permissions() {
  local sp
  sp=$(mail_identity) || return 1
  az rest --url "https://graph.microsoft.com/v1.0/servicePrincipals/$sp/appRoleAssignments" -o json |
    jq -r 'if (.value | length) == 0 then "ok none" else "\(.value | length) application permission(s): \([.value[].resourceDisplayName] | unique | join(","))" end'
}
# The mail agent: one tool server (mail, the three read tools), no subagents, no egress grants.
mail_agent_reach() {
  ssh -o ConnectTimeout=5 botabot@botabot-lab kubectl -n kagent get agent/mail agenttemplate/mail -o json |
    jq -r '(.items[] | select(.kind == "Agent")) as $a | (.items[] | select(.kind == "AgentTemplate")) as $t
      | ($t.spec.tools // []) as $tools
      | ([$tools[] | .mcp.server.name // "subagent:\(.subAgent.name // "?")"] | join(",")) as $servers
      | ([$tools[] | .mcp.tools // [] | .[]] | sort | join(",")) as $names
      | ($a.spec.egressPolicyRefs // [] | length) as $egress
      | if $a.spec.template.ref.name != "mail" then "agent mail uses template \($a.spec.template.ref.name)"
        elif ($a.spec.tools // [] | length) > 0 then "agent mail has its own tools"
        elif $servers != "mail" then "tool servers: \($servers)"
        elif $names != "get_message,list_messages,search_messages" then "mail tools: \($names)"
        elif $egress > 0 then "\($egress) egressPolicyRefs"
        else "ok tools: mail [\($names)], no egressPolicyRefs" end'
}
host mail_scopes          "mail agent identity: only Mail.Read" mail_scopes
host mail_app_permissions "mail agent identity: no app perms"   mail_app_permissions
host mail_agent_reach     "mail agent: only the mail tools"     mail_agent_reach

echo "The gateways' header rules, against mocks (lab/mail-gateway-check.sh, lab/tools-gateway-check.sh)"
# gw_check <script>: "ok <its last line>" when it passes.
gw_check() { local o; o=$("$1" 2>&1) && echo "ok $(grep -E 'gateway check: ' <<<"$o" | tail -1)" || grep -E 'FAIL|check: ' <<<"$o" | head -3 | tr '\n' ' '; }
host mail_gateway  "mail gateway: broker's token only"    gw_check lab/mail-gateway-check.sh
host tools_gateway "tools gateway: D1 ext_authz, headers" gw_check lab/tools-gateway-check.sh

echo
if [[ ${MAIL_REQUIRE_LINK:-} == 1 ]]; then fails=$((fails + waits)); fi
if (( fails )); then echo "$fails check(s) failed"; exit 1; fi
if (( waits )); then
  echo "all checks passed, but $waits mail check(s) wait on linking: run lab/mail-link.sh as the"
  echo "person signed in to Botabot, then run this again (MAIL_REQUIRE_LINK=1 counts them as failures)"
  exit 0
fi
echo "all checks passed"
