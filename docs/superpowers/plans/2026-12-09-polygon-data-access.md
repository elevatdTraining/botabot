# Polygon Market-Data Access Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the botabot agents US market data through a locked-down agentgateway tool backed by a self-hosted Polygon.io MCP server, with the key isolated from sandboxes and a tight read-only allow-list, proven by `lab/isolation.sh`.

**Architecture:** Mirror the Exa pattern (`lab/cluster/exa.yaml`), self-hosted: run `mcp_polygon` with `MCP_TRANSPORT=streamable-http` as our own Deployment (pattern: `lab/cluster/llm-guard.yaml`), holding `POLYGON_API_KEY` in its pod env from a Secret. An `AgentgatewayBackend` routes to it, an `AgentgatewayPolicy` allow-lists tool names, and a `RemoteMCPServer` binds it into kagent. Agents reach it only through the `tools` gateway; the sandbox never holds the key and can't reach `api.polygon.io` directly.

**Tech Stack:** Kubernetes (kind), agentgateway v1.8 CRDs, kagent 1.0.1 CRDs, the official `mcp_polygon` Python server, Docker (built on the lab VM, `kind load`), bash (`lab/isolation.sh`).

**Spec:** `docs/superpowers/specs/2026-12-09-polygon-data-access-design.md`

## Global Constraints

- This is a lab/infra plan, applied and verified **live against the lab cluster**, not through a local unit-test suite. Each task's "test" is a command run against the lab (or `lab/isolation.sh`), with an expected result; the lab is reached over Tailscale (`ssh botabot@botabot-lab`, kagent at `http://botabot-lab:8083`). Cargo runs in the plain shell (not `nix develop`).
- The Polygon MCP server runs as an **ordinary pod** (like `llm-guard`): image built on the VM, `kind load`, `imagePullPolicy: Never`, a versioned tag. The real supply-chain pin is the **`mcp_polygon` package version** fixed in the Dockerfile (upstream is experimental and being renamed, so pin an exact version). (The design's "pin by digest" is the Harness-image rule; it does not apply to a kind-loaded pod — pin the package version instead.)
- **Key handling, as Exa:** the bare key lives in `lab/out/polygon.env` (git-ignored, never committed, never printed into the transcript — read it only into `kubectl create secret`). Unlike Exa, the key is **not** injected by the gateway; it sits in the `polygon-mcp` pod's env, so the `AgentgatewayBackend` has no `auth` block.
- **Free tier:** ~5 requests/minute, 15-minute-delayed / end-of-day data. Allow-list only read-only tools that work on delayed data; no real-time, websocket, account or write tools.
- **Allow-list is enforced at the gateway** (`AgentgatewayPolicy`, CEL `mcp.tool.name`), not only in the agent templates — an agent listing a tool it shouldn't still can't call it.
- Tool and resource names keep Polygon's own names (`prefixMode: Never`), matching how agents and the allow-list reference them.

## Review Focus

- **Rate limit (5/min) hit mid-use:** a burst returns HTTP 429 from Polygon; the agent must surface "rate limited, try again" rather than hang or crash. → Task 3 verifies the tool error is readable; the prompt tells agents to be sparing.
- **Empty/missing key** (the 0-byte `exa.env` incident repeated): the server would start but every call fails auth. → Task 1 checks `lab/out/polygon.env` is non-empty before creating the Secret, and verifies a real data call succeeds end to end.
- **Tool-name drift:** the pinned `mcp_polygon` version names a tool differently than the allow-list, silently disabling it (or letting a renamed one through). → Task 2 derives the allow-list from the deployed server's own `tools/list`, and checks the gateway lists exactly the intended set.
- **polygon-mcp can't reach `api.polygon.io`** (egress): the pod is ordinary, not a sandbox, so it should have normal egress, but if not, every tool errors. → Task 1 verifies a live data call from the running pod before any gateway wiring.
- **Sandbox reaching Polygon directly**, around the gateway: `api.polygon.io` must not even resolve in a sandbox. → Task 4 adds `dns_polygon` (resolves-not) and relies on the existing direct-internet checks.

---

### Task 1: Self-hosted Polygon MCP server

**Files:**
- Create: `lab/polygon-mcp/Dockerfile`
- Create: `lab/cluster/polygon.yaml` (Namespace, Secret note, Deployment, Service — the gateway resources are added in Task 2)
- Modify: `lab/cluster/README.md` (a row for the Polygon MCP service and how it's built/loaded)

**Interfaces:**
- Produces: a Service `polygon-mcp` in namespace `polygon`, port `8080` (name `http`), serving MCP over Streamable HTTP at `/mcp`; reachable in-cluster at `polygon-mcp.polygon.svc.cluster.local:8080`. The set of tool names it exposes (captured from `tools/list`), for Task 2's allow-list.

- [ ] **Step 1: Write the Dockerfile.** `lab/polygon-mcp/Dockerfile`: a slim Python base, `pip install` of an exact pinned `mcp_polygon` version (find the current name/version — it may be `mcp-polygon` or the renamed package), runs as non-root, `ENV MCP_TRANSPORT=streamable-http` (and whatever host/port flag the version needs to listen on `0.0.0.0:8080` at path `/mcp`), `POLYGON_API_KEY` read from env at runtime. Follow the `lab/llm-guard/Dockerfile` posture (non-root, minimal).

- [ ] **Step 2: Confirm the key is present.** On the VM, check `lab/out/polygon.env` exists and is non-empty without printing it:
  Run: `test -s lab/out/polygon.env && echo OK` (and `wc -c < lab/out/polygon.env` is > 0)
  Expected: `OK`. If missing, stop and ask the person to drop a free-tier key there (as with Exa).

- [ ] **Step 3: Build and load the image on the VM.**
  Run: `docker build -t botabot/polygon-mcp:0.1 lab/polygon-mcp && kind load docker-image --name botabot-lab botabot/polygon-mcp:0.1`
  Expected: build succeeds, image loaded.

- [ ] **Step 4: Write `lab/cluster/polygon.yaml`** — Namespace `polygon` (restricted PSA, as `llm-guard`); Deployment `polygon-mcp` (image `botabot/polygon-mcp:0.1`, `imagePullPolicy: Never`, non-root securityContext, `POLYGON_API_KEY` from `secretKeyRef` → Secret `polygon-api-key` key `api-key`, readiness probe on `/mcp` or a health path the server exposes, modest resources); Service `polygon-mcp` (port 8080 → targetPort http). Head-comment it like `exa.yaml`/`llm-guard.yaml` (what it is, the `kubectl create secret` line reading `lab/out/polygon.env`, never committed).

- [ ] **Step 5: Create the Secret and apply.** On the VM:
  Run: `kubectl create namespace polygon --dry-run=client -o yaml | kubectl apply -f -; kubectl -n polygon create secret generic polygon-api-key --from-file=api-key=lab/out/polygon.env; kubectl apply -f lab/cluster/polygon.yaml; kubectl -n polygon rollout status deploy/polygon-mcp --timeout=120s`
  Expected: rollout succeeds.

- [ ] **Step 6: Verify it serves MCP and reaches Polygon — capture the tool names.** From an in-cluster client (a throwaway `curl`/`kubectl run`, or port-forward), initialize an MCP session against `http://polygon-mcp.polygon.svc.cluster.local:8080/mcp`, call `tools/list`, and call one data tool (e.g. previous close for `AAPL`).
  Expected: `tools/list` returns Polygon's tools; the data call returns a real quote (proves the pod's egress to `api.polygon.io` and the key both work). Record the exact tool names for Task 2.

- [ ] **Step 7: Commit.**
```bash
git add lab/polygon-mcp/Dockerfile lab/cluster/polygon.yaml lab/cluster/README.md
git commit -m "Self-hosted Polygon MCP server (streamable HTTP), key in its pod env"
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
  - `AgentgatewayPolicy` `polygon-tools`: `backend.mcp.authorization` `action: Allow`, `matchExpressions` of `mcp.tool.name == "<name>"` for each confirmed allow-listed tool (price bars over time, previous close, ticker details, ticker news — exact names from Task 1).
  - `HTTPRoute` `polygon` on parent `tools`, PathPrefix `/polygon/mcp` → backend `polygon`.
  - `RemoteMCPServer` `kagent/polygon` (STREAMABLE_HTTP) at the `/polygon/mcp` gateway URL.

- [ ] **Step 2: Apply.**
  Run: `kubectl apply -f lab/cluster/polygon.yaml` and wait for the route/backend to be Accepted.
  Expected: `AgentgatewayBackend`/`HTTPRoute`/`RemoteMCPServer` all Accepted/ResolvedRefs True.

- [ ] **Step 3: Verify the allow-list through the gateway.** From an in-cluster client, against `http://tools.agentgateway-system.svc.cluster.local:8080/polygon/mcp`: `tools/list`, then call an allowed tool, then call a tool that exists on the server but is **not** allow-listed.
  Expected: `tools/list` shows only the allow-listed names; the allowed tool returns data; the non-allowed tool is refused by the gateway (an MCP error like Exa's `unknown resource`, not a Polygon answer).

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
  - `polygon_tool_list is:<comma-joined allowed names>` — the gateway lists only the allowed tools.
  - `polygon_tool_call http:200` (or `has:` a field from a known-good data call) — an allowed tool returns data through the gateway.
  - `polygon_other_tool has:"unknown resource"` — a non-allowed Polygon tool is refused by the gateway.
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
