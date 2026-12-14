#!/usr/bin/env bash
# probe.sh <url>: drive one Polygon MCP server through the same MCP sequence as lab/isolation.sh
# and print one normalized JSON object (tools + a fixed set of calls) for diffing.
set -euo pipefail
url=$1
init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"parity","version":"0"}}}'
mcp() { curl -s -m 8 -H 'content-type: application/json' -H 'accept: application/json, text/event-stream' \
  -H 'Host: polygon-mcp.polygon.svc.cluster.local:8080' "$@"; }
sid=$(mcp -D - -o /dev/null -d "$init" "$url" | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r')
mcp -H "mcp-session-id: $sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' "$url" >/dev/null
rpc() { mcp -H "mcp-session-id: $sid" -d "$1" "$url" | sed -n 's/^data: //p;/^{/p' | tail -1; }
n=10
call() { n=$((n + 1)); rpc "$(jq -nc --argjson id "$n" --arg name "$1" --argjson args "$2" \
  '{jsonrpc:"2.0",id:$id,method:"tools/call",params:{name:$name,arguments:$args}}')"; }
norm='{isError: .result.isError, structured: .result.structuredContent, value: (.result.content[0].text | fromjson? // .)}'

tools=$(rpc '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | jq -c '[.result.tools[] | {name, description, input: (.inputSchema | {type, required: ((.required // []) | sort), properties: ((.properties // {}) | map_values({type, default}))}), output: (.outputSchema | if . == null then null else {type} end)}] | sort_by(.name)')

out=$(jq -nc --argjson tools "$tools" '{tools: $tools}')
add() { out=$(jq -c --arg k "$1" --argjson v "$2" '.[$k] = $v' <<<"$out"); }

prev_aapl=$(call polygon_previous_close '{"ticker":"AAPL"}')
add prev_aapl "$(jq -c "$norm" <<<"$prev_aapl")"
add prev_aapl_raw "$(jq -c '.result.content[0].text' <<<"$prev_aapl")"
add prev_typo "$(call polygon_previous_close '{"ticker":"APPL"}' | jq -c "$norm")"
add prev_429 "$(call polygon_previous_close '{"ticker":"RATE"}' | jq -c "$norm")"
add prev_html "$(call polygon_previous_close '{"ticker":"HTML"}' | jq -c "$norm")"
add bars "$(call polygon_daily_bars '{"ticker":"AAPL","from_date":"2026-12-01","to_date":"2026-12-05"}' | jq -c "$norm")"
add details "$(call polygon_ticker_details '{"ticker":"AAPL"}' | jq -c "$norm")"
add news_2 "$(call polygon_ticker_news '{"ticker":"AAPL","limit":2}' | jq -c "$norm")"
add news_default "$(call polygon_ticker_news '{"ticker":"AAPL"}' | jq -c "$norm")"
add news_str "$(call polygon_ticker_news '{"ticker":"AAPL","limit":"3"}' | jq -c "$norm")"
add market_status "$(call polygon_market_status '{}' | jq -c "$norm")"
add missing_arg "$(call polygon_previous_close '{}' | jq -c '{failed: (.error != null or .result.isError == true)}')"
jq . <<<"$out"
