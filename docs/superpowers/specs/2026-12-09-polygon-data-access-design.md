# Polygon market-data access — design

**Status:** awaiting approval · 2026-12-09

## Intent and why

Agents can search the web (Exa) and use git, but they can't touch data — which is most of what
users do (analytics, dashboards). Polygon.io is the first data source: free, and its data is
recognizable time-series (stock prices) that's ideal for "build me a dashboard." It slots into
the gateway pattern we proved with Exa, so it's a fast win that also gives the boss demo a visual
payoff on top of the isolation story. Market data is the same for everyone, so this needs no
per-user identity — that harder pattern comes next, with Google Sheets.

## Goals

- The assistant and coder can pull US market data through a locked-down gateway tool.
- The Polygon API key lives only in the gateway's infrastructure, never in a sandbox.
- A tight allow-list of read-only tools; everything else is refused at the gateway.
- Every call is logged with the tool name and the session, like Exa.
- The isolation story holds: the sandbox has no direct internet, and Polygon is reachable only
  through the gateway. Proven by `lab/isolation.sh`.

## Non-goals

- Real-time or paid data, and websocket streams.
- Per-user identity — one shared key is honest for market data. Per-user identity arrives with
  Google Sheets.
- Publishing dashboards (the managed runtime stays parked).
- App/UI changes beyond the tool appearing as a card.

## Anti-goals (a failure even if it "works")

- The key reachable from inside a sandbox.
- The agent reaching `api.polygon.io` directly, around the gateway.
- A broad tool surface — any account, write, or real-time tool slipping into the allow-list.

## Constraints

- **Free tier:** ~5 requests/minute, 15-minute-delayed / end-of-day data, ~2 years of history.
- **Upstream is experimental** and being renamed (`mcp_polygon` → Massive). Pin a specific
  version and pin the built image by digest (this also settles the review's "pin by digest" nit).
- kagent Harness images must be digest refs; the lab registry is at `172.18.0.250:5000`.
- The Polygon MCP server is a normal cluster service the gateway reaches — not a sandbox — so it
  is not under Substrate egress and can reach `api.polygon.io` the ordinary way.

## Approaches

- **A — self-host as a Streamable-HTTP service, remote target (chosen).** Run `mcp_polygon` with
  `MCP_TRANSPORT=streamable-http` as our own Deployment, key in its env from a Secret, and point
  an `AgentgatewayBackend` at it — the exact shape we proved for Exa. Key stays in our infra, the
  tool allow-list is clean, the image is pinned by digest. Cost: we run and update one container
  of experimental upstream code.
- **B — gateway launches it as a stdio subprocess (`uvx mcp_polygon`).** Rejected: needs
  `uvx`/Python in the gateway image, is the standalone config shape rather than our Kubernetes
  CRDs, and welds experimental code into the gateway process.
- **C — plain HTTP route to Polygon's REST API, injecting the key.** Rejected: the agent must
  know Polygon's REST endpoints, and path-based allow-listing of a broad REST API is messier than
  allow-listing MCP tool names.

## The how (decided)

Mirrors `exa.yaml`, self-hosted:

- **`polygon-mcp` Deployment + Service** (namespace `polygon`): runs the pinned `mcp_polygon` with
  `MCP_TRANSPORT=streamable-http`, `POLYGON_API_KEY` from Secret `polygon-api-key`,
  `imagePullPolicy: Never`, image built into the lab registry and referenced by digest.
- **`AgentgatewayBackend` `polygon`:** `mcp`, `prefixMode: Never`, `FailClosed`, static target →
  the `polygon-mcp` Service over StreamableHTTP. In-cluster, so plaintext — no external TLS/SNI
  (unlike Exa's remote endpoint).
- **`AgentgatewayPolicy` `polygon-tools`:** allow only the chosen tool names (CEL
  `mcp.tool.name in [...]`).
- **`HTTPRoute` `polygon`:** PathPrefix `/polygon/mcp` on the existing `tools` gateway.
- **`RemoteMCPServer` `kagent/polygon`:** url
  `http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp`.
- **Secret `polygon-api-key`** from `lab/out/polygon.env` (bare key), never printed; same
  rotation guidance as Exa.
- **Templates:** add the `polygon` tool to `assistant`, `coder`, and `probe`. (`coder-worker`, the
  subagent, still has no MCP tools — kagent forbids them there.) Update the shared prompt: Polygon
  is US market data, delayed and limited to ~5 calls/minute, so be sparing; name the allowed
  tools.

**Tool allow-list** (the builder confirms the exact names against the pinned version's
`tools/list`): price bars over time (`get_aggs` / `list_aggs`), `get_previous_close`,
`get_ticker_details`, and ticker news. A delayed snapshot tool only if it works on the free tier.

**Isolation proof** (`lab/isolation.sh`, same style as the Exa checks):
- `polygon_tool_list` — the gateway lists only the allowed tools.
- `polygon_tool_call` — an allowed tool returns data (e.g. previous close for AAPL).
- `polygon_other_tool` — a non-allowed tool is refused by the gateway.
- `dns_polygon` — the sandbox can't even resolve `api.polygon.io` (reuses the "no direct
  internet" checks).

## What's left to the builder

- The exact tool names from the pinned `mcp_polygon` version.
- The Dockerfile for the `polygon-mcp` image (Python + the pinned package + the streamable-http
  entrypoint).
- Whether a delayed snapshot tool is worth including on the free tier.
- Confirm the `polygon-mcp` pod's egress to `api.polygon.io` works in the lab.

## Demo

- "Chart AAPL vs MSFT daily closes over the last six months." → the agent calls the bars tool and
  builds a chart.
- `kubectl -n agentgateway-system logs deploy/tools` shows the Polygon tool name and the session.
- The agent can't `curl https://api.polygon.io` directly — only the gateway tool works.
