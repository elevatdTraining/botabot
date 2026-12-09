# Polygon Market-Data Access Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the botabot agents US market data through a locked-down agentgateway tool backed by a self-hosted Polygon.io MCP server, with the key isolated from sandboxes and a tight read-only allow-list, proven by `lab/isolation.sh`.

**Architecture:** Mirror the Exa pattern (`lab/cluster/exa.yaml`), self-hosted: run **our own small MCP wrapper** (Python + FastMCP over the Polygon REST API) as a Deployment (pattern: `lab/cluster/llm-guard.yaml`), holding `POLYGON_API_KEY` in its pod env from a Secret. An `AgentgatewayBackend` routes to it, an `AgentgatewayPolicy` allow-lists tool names, and a `RemoteMCPServer` binds it into kagent. Agents reach it only through the `tools` gateway; the sandbox never holds the key and can't reach `api.polygon.io` directly.

**Why our own wrapper, not the upstream server:** Polygon.io rebranded to Massive.com (2025-10-30; same company, existing keys still work, `api.polygon.io` still serves). The "official" MCP server moved to `massive-com/mcp_massive` and is experimental — git-tag install, no documented HTTP bind, a startup call to massive.com. A ~150-line wrapper we control avoids all three and gives an exact, testable tool surface. (See the design doc's note.)

**Tech Stack:** Kubernetes (kind), agentgateway v1.8 CRDs, kagent 1.0.1 CRDs, a Python + FastMCP (`mcp`) + `httpx` wrapper we write, Docker (built on the lab VM, `kind load`), `pytest`, bash (`lab/isolation.sh`).

**Spec:** `docs/superpowers/specs/2026-12-09-polygon-data-access-design.md`

## Global Constraints

- This is a lab/infra plan, applied and verified **live against the lab cluster**, not through a local unit-test suite. Each task's "test" is a command run against the lab (or `lab/isolation.sh`), with an expected result; the lab is reached over Tailscale (`ssh botabot@botabot-lab`, kagent at `http://botabot-lab:8083`). Cargo runs in the plain shell (not `nix develop`).
- The Polygon MCP server runs as an **ordinary pod** (like `llm-guard`): image built on the VM, `kind load`, `imagePullPolicy: Never`, a versioned tag. Pin the Python dependency versions (`mcp`, `httpx`) exactly in the Dockerfile. (The design's "pin by digest" is the Harness-image rule; it does not apply to a kind-loaded pod.)
- The server exposes five tools and the gateway allow-lists four; the fifth (`polygon_market_status`) is intentionally excluded so the proof can show the gateway refusing a tool the server offers.
- The key reaches `api.polygon.io` via the `Authorization: Bearer <key>` header, never in the URL/query (so it can't leak into a log line).
- **Key handling, as Exa:** the bare key lives in `lab/out/polygon.env` (git-ignored, never committed, never printed into the transcript — read it only into `kubectl create secret`). Unlike Exa, the key is **not** injected by the gateway; it sits in the `polygon-mcp` pod's env, so the `AgentgatewayBackend` has no `auth` block.
- **Free tier:** ~5 requests/minute, 15-minute-delayed / end-of-day data. Allow-list only read-only tools that work on delayed data; no real-time, websocket, account or write tools.
- **Allow-list is enforced at the gateway** (`AgentgatewayPolicy`, CEL `mcp.tool.name`), not only in the agent templates — an agent listing a tool it shouldn't still can't call it.
- Tool and resource names keep Polygon's own names (`prefixMode: Never`), matching how agents and the allow-list reference them.

## Review Focus

- **Rate limit (5/min) hit mid-use:** a burst returns HTTP 429 from Polygon; the agent must surface "rate limited, try again" rather than hang or crash. → Task 3 verifies the tool error is readable; the prompt tells agents to be sparing.
- **Empty/missing key** (the 0-byte `exa.env` incident repeated): the server would start but every call fails auth. → Task 1 checks `lab/out/polygon.env` is non-empty before creating the Secret, and verifies a real data call succeeds end to end.
- **A Polygon error (bad ticker, rate limit, non-OK status) isn't surfaced:** the tool must return a readable error, not raise/hang or return an empty shape that reads as "no data." → Task 1 unit-tests a non-OK Polygon response → a clear error result.
- **polygon-mcp can't reach `api.polygon.io`** (egress): the pod is ordinary, not a sandbox, so it should have normal egress, but if not, every tool errors. → Task 1 verifies a live data call from the running pod before any gateway wiring.
- **Sandbox reaching Polygon directly**, around the gateway: `api.polygon.io` must not even resolve in a sandbox. → Task 4 adds `dns_polygon` (resolves-not) and relies on the existing direct-internet checks.

---

### Task 1: Our Polygon MCP wrapper

**Files:**
- Create: `lab/polygon-mcp/polygon.py` (pure request/response logic), `lab/polygon-mcp/server.py` (FastMCP server), `lab/polygon-mcp/test_polygon.py` (pytest), `lab/polygon-mcp/requirements.txt`, `lab/polygon-mcp/Dockerfile`
- Create: `lab/cluster/polygon.yaml` (Namespace, Deployment, Service — gateway resources added in Task 2)
- Modify: `lab/cluster/README.md` (a row for the Polygon MCP service and how it's built/loaded)

**Interfaces:**
- Produces: a Service `polygon-mcp` in namespace `polygon`, port `8080` (name `http`), serving MCP over Streamable HTTP at `/mcp` (`polygon-mcp.polygon.svc.cluster.local:8080`). Five tools: `polygon_daily_bars(ticker, from, to)`, `polygon_previous_close(ticker)`, `polygon_ticker_details(ticker)`, `polygon_ticker_news(ticker, limit=5)`, `polygon_market_status()`. In `polygon.py`, pure functions `build_request(tool, args, base_url) -> (method, url, params)` and `shape_response(tool, status, json) -> dict` that Task's tests and `server.py` both use.

- [ ] **Step 1: Write the failing tests** in `test_polygon.py` for the pure functions (no network — feed `shape_response` recorded Polygon JSON):
  - `test_daily_bars_url` — `build_request("polygon_daily_bars", {"ticker":"AAPL","from":"2026-06-01","to":"2026-06-30"}, BASE)` returns a GET to `.../v2/aggs/ticker/AAPL/range/1/day/2026-06-01/2026-06-30` (the key is **not** in the url/params — it's an auth header the server adds).
  - `test_daily_bars_shape` — `shape_response("polygon_daily_bars", 200, {"results":[{"t":...,"o":1,"h":2,"l":0.5,"c":1.5,"v":100}]})` returns `{"bars":[{"date":"<ISO>","open":1,"high":2,"low":0.5,"close":1.5,"volume":100}]}`.
  - `test_previous_close_shape`, `test_ticker_details_shape`, `test_ticker_news_shape` — compact shapes from recorded JSON.
  - `test_error_is_surfaced` — `shape_response(any, 429, {"error":"exceeded"})` returns `{"error": "..."}` mentioning the status (not an empty/ok shape, not a raised exception).

- [ ] **Step 2: Run the tests to verify they fail.**
  Run (on the VM, no local Python assumed): `ssh botabot@botabot-lab 'cd botabot-lab && docker run --rm -v "$PWD/lab/polygon-mcp":/w -w /w python:3.12-slim sh -c "pip -q install pytest && pytest -q"'`
  Expected: FAIL (functions not defined).

- [ ] **Step 3: Implement `polygon.py`** — `build_request` maps each tool to its Polygon REST endpoint (`/v2/aggs/ticker/{t}/range/1/day/{from}/{to}`, `/v2/aggs/ticker/{t}/prev`, `/v3/reference/tickers/{t}`, `/v2/reference/news?ticker={t}&limit={n}`, `/v1/marketstatus/now`); `shape_response` trims each payload to the compact shape in the tests and returns `{"error": "polygon returned <status>: <msg>"}` for any non-200.

- [ ] **Step 4: Run the tests to verify they pass.** Same command as Step 2. Expected: PASS.

- [ ] **Step 5: Write `server.py`, `requirements.txt`, `Dockerfile`.** `server.py`: a FastMCP server registering the five tools; each tool reads `POLYGON_API_KEY` from env, calls `build_request` + `httpx` with `Authorization: Bearer <key>`, returns `shape_response`; base url from `POLYGON_BASE_URL` (default `https://api.polygon.io`); run `streamable-http` on `0.0.0.0:8080` at `/mcp`. `requirements.txt`: pinned `mcp` and `httpx`. `Dockerfile`: `python:3.12-slim`, install pinned deps, non-root, `EXPOSE 8080`, entrypoint runs `server.py`.

- [ ] **Step 6: Build and load on the VM; create the Secret; write and apply `lab/cluster/polygon.yaml`.** The yaml: Namespace `polygon` (restricted PSA, as `llm-guard`); Deployment `polygon-mcp` (image `botabot/polygon-mcp:0.1`, `imagePullPolicy: Never`, non-root securityContext, `POLYGON_API_KEY` from `secretKeyRef` → Secret `polygon-api-key` key `api-key`, readiness probe, modest resources); Service `polygon-mcp` (8080 → targetPort http). Head-comment like `llm-guard.yaml` (what it is, the `kubectl create secret … --from-file=api-key=lab/out/polygon.env` line, never committed).
  Run: `ssh botabot@botabot-lab 'cd botabot-lab && test -s lab/out/polygon.env && docker build -t botabot/polygon-mcp:0.1 lab/polygon-mcp && kind load docker-image --name botabot-lab botabot/polygon-mcp:0.1 && kubectl create namespace polygon --dry-run=client -o yaml | kubectl apply -f - && kubectl -n polygon create secret generic polygon-api-key --from-file=api-key=lab/out/polygon.env --dry-run=client -o yaml | kubectl apply -f - && kubectl apply -f lab/cluster/polygon.yaml && kubectl -n polygon rollout status deploy/polygon-mcp --timeout=120s'`
  Expected: rollout succeeds.

- [ ] **Step 7: Verify it serves MCP and reaches Polygon (live).** From an in-cluster client against `http://polygon-mcp.polygon.svc.cluster.local:8080/mcp`: `tools/list`, then call `polygon_previous_close` for `AAPL`.
  Expected: `tools/list` shows the five tools; the call returns a real close (proves the pod's egress to `api.polygon.io` and the key both work).

- [ ] **Step 8: Commit.**
```bash
git add lab/polygon-mcp lab/cluster/polygon.yaml lab/cluster/README.md
git commit -m "Our Polygon MCP wrapper over api.polygon.io (key in its pod env)"
```

---

### Task 2: Gateway wiring and tool allow-list

**Files:**
- Modify: `lab/cluster/polygon.yaml` (append the gateway resources)

**Interfaces:**
- Consumes: the `polygon-mcp` Service and the tool names from Task 1; the existing `tools` Gateway (`exa.yaml`).
- Produces: a `RemoteMCPServer` `kagent/polygon` at `http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp`, exposing only the allow-listed tools — for Task 3's agent templates.

- [ ] **Step 1: Add the gateway resources to `lab/cluster/polygon.yaml`**, following `exa.yaml`:
  - `AgentgatewayBackend` `polygon` (namespace `agentgateway-system`): `mcp`, `prefixMode: Never`, `failureMode: FailClosed`, one static target → host `polygon-mcp.polygon.svc.cluster.local`, port `8080`, path `/mcp`, protocol `StreamableHTTP`, **no `auth` block** (the server holds the key).
  - A `ReferenceGrant` in namespace `polygon` allowing the `agentgateway-system` `AgentgatewayBackend` to reference the `polygon-mcp` Service (pattern: the grant in `llm-guard.yaml`), if agentgateway requires it for the cross-namespace backend target.
  - `AgentgatewayPolicy` `polygon-tools`: `backend.mcp.authorization` `action: Allow`, `matchExpressions` of `mcp.tool.name == "<name>"` for the four allowed tools — `polygon_daily_bars`, `polygon_previous_close`, `polygon_ticker_details`, `polygon_ticker_news`. **Not** `polygon_market_status` (left out on purpose, so Step 3 can show the gateway refusing it).
  - `HTTPRoute` `polygon` on parent `tools`, PathPrefix `/polygon/mcp` → backend `polygon`.
  - `RemoteMCPServer` `kagent/polygon` (STREAMABLE_HTTP) at the `/polygon/mcp` gateway URL.

- [ ] **Step 2: Apply.**
  Run: `kubectl apply -f lab/cluster/polygon.yaml` and wait for the route/backend to be Accepted.
  Expected: `AgentgatewayBackend`/`HTTPRoute`/`RemoteMCPServer` all Accepted/ResolvedRefs True.

- [ ] **Step 3: Verify the allow-list through the gateway.** From an in-cluster client, against `http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp`: `tools/list`, then call `polygon_previous_close` (allowed), then call `polygon_market_status` (on the server, not allow-listed).
  Expected: `tools/list` shows only the four allowed names; `polygon_previous_close` returns data; `polygon_market_status` is refused by the gateway (an MCP error like Exa's `unknown resource`, not a Polygon answer).

- [ ] **Step 4: Commit.**
```bash
git add lab/cluster/polygon.yaml
git commit -m "Route Polygon through the tools gateway with a read-only tool allow-list"
```

---

### Task 3: Agents can use Polygon

**Files:**
- Modify: `lab/cluster/coder.yaml` (the `coder-prompt` ConfigMap and the `coder` template's tools)
- Modify: `lab/cluster/assistant.yaml` (the `assistant` systemPrompt)
- Modify: `lab/cluster/probe.yaml` (the `probe` template's tools — so the probe has the same reach as the assistant)

**Interfaces:**
- Consumes: the `RemoteMCPServer` `kagent/polygon` and the allow-listed tool names from Task 2.
- Produces: the `coder`, `assistant` and `probe` agents bound to the Polygon tools.

- [ ] **Step 1: Add the tool binding** to the `coder` template and the `probe` template (an `mcp` tool referencing `RemoteMCPServer` `polygon` with the allow-listed `tools:` list), the same shape as the Exa binding. The `coder-worker` subagent keeps no MCP tools (kagent forbids them there); the assistant uses its own binding plus the subagent.
  Add the Polygon tool binding to the `assistant` template too (alongside Exa).

- [ ] **Step 2: Update the prompts.** In `coder-prompt` (ConfigMap) and the `assistant` systemPrompt, add a line: US market data comes from the Polygon tools (name them); data is delayed and limited to about 5 calls a minute, so be sparing and don't loop; if a call is rate-limited or fails, say so rather than retrying hard. Keep the plain-language tone of each prompt.

- [ ] **Step 3: Apply and restart the agents.**
  Run: `kubectl apply -f lab/cluster/coder.yaml -f lab/cluster/assistant.yaml -f lab/cluster/probe.yaml` and wait for the Agents to be Ready (ActorTemplate golden snapshot ready).
  Expected: all Ready.

- [ ] **Step 4: Verify live.** Run the coder with a market-data prompt:
  Run: `BOTABOT_LIVE_KAGENT=http://botabot-lab:8083 BOTABOT_LIVE_AGENT=kagent/coder BOTABOT_LIVE_PROMPT='What was AAPL'"'"'s most recent daily close, via the Polygon tool? One line.' cargo test -q -- --ignored --exact backend::kagent::tests::live_prompt --nocapture`
  Expected: the reply (between `REPLY-BEGIN`/`REPLY-END`) gives a real close price. Also run the assistant hand-off test to confirm nothing regressed:
  Run: `BOTABOT_LIVE_KAGENT=http://botabot-lab:8083 BOTABOT_LIVE_AGENT=kagent/assistant cargo test -q -- --ignored live_assistant_hands_off`
  Expected: `test result: ok`.

- [ ] **Step 5: Commit.**
```bash
git add lab/cluster/coder.yaml lab/cluster/assistant.yaml lab/cluster/probe.yaml
git commit -m "Give the assistant, coder and probe the Polygon market-data tool"
```

---

### Task 4: Isolation proof covers Polygon

**Files:**
- Modify: `lab/isolation.sh` (a `polygon_tools` helper and four checks)
- Modify: `docs/wiki/Isolation.md` (layers row, latest result, demo)
- Modify: `lab/cluster/README.md` (confirm the Polygon rows read right end to end)

**Interfaces:**
- Consumes: the `/polygon/mcp` gateway path and the allow-listed tool names.

- [ ] **Step 1: Add the probe helpers and checks to `lab/isolation.sh`.** Add a `POLYGON` URL var (`…/polygon/mcp`), a `polygon_tools` helper (mirroring `exa_tools`, pointed at `$POLYGON`), a `polygon_list` and a `polygon_other` helper, a `dns_polygon` probe (`getent hosts api.polygon.io`), and `p` lines for each. Then add the checks:
  - `polygon_tool_list is:polygon_daily_bars,polygon_previous_close,polygon_ticker_details,polygon_ticker_news` — the gateway lists only the four allowed tools (sorted, comma-joined).
  - `polygon_tool_call has:close` (or another field from a known-good `polygon_previous_close` call) — an allowed tool returns data through the gateway.
  - `polygon_other_tool has:"unknown resource"` — calling `polygon_market_status` (on the server, not allow-listed) is refused by the gateway.
  - `dns_polygon resolves-not` — the sandbox can't resolve `api.polygon.io`.

- [ ] **Step 2: Run the proof.**
  Run: `lab/isolation.sh`
  Expected: `all checks passed`, including the four new Polygon lines.

- [ ] **Step 3: Update `docs/wiki/Isolation.md`** — add a layers-table row for the Polygon tool (what it allows, what it refuses, that the key stays in the gateway's infra and every call is logged), paste the new `lab/isolation.sh` output into "Latest result", and add a demo line ("Chart AAPL vs MSFT over six months").

- [ ] **Step 4: Commit.**
```bash
git add lab/isolation.sh docs/wiki/Isolation.md lab/cluster/README.md
git commit -m "Isolation proof covers Polygon: allow-list, gateway-only reach, no direct DNS"
```
