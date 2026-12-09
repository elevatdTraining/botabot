# Linear issue access — design

**Date:** 2026-12-09
**Status:** proposed

## Intent and why

Let Botabot's agents create and work on Linear issues from the chat UI, so the user can file and
move work without leaving the assistant. This is the third external tool behind the `tools`
gateway (after Exa and Polygon) and the **first write-capable one** — it mutates a real system of
record — so it is also a test of the isolation story under writes.

## Goals

- Agents (assistant, coder, probe) can, through the gateway: create issues, update them (status,
  assignee, labels, description), comment, and read/search/list issues, teams, projects, statuses
  and labels.
- The Linear API key lives only at the gateway; agents never hold it and cannot reach
  `mcp.linear.app` directly (public names don't resolve in a sandbox).
- The gateway allow-list is the enforcement point: tools not on the list are refused even though
  the Linear server offers them — provable the same way as `polygon_market_status`.
- The isolation proof (`lab/isolation.sh`) covers Linear: allowed tools listed, a read returns
  data, a disallowed tool refused, `mcp.linear.app` does not resolve in a sandbox.

## Non-goals / anti-goals

- **No per-user identity (OAuth).** All actions are attributed to the key owner (the user). Fine
  for a single-user lab; multi-user per-person identity is the later Google-Sheets-class problem.
- **No destructive or admin tools.** Deletes, archiving, team/project/admin mutations are left off
  the allow-list. A write tool with a large blast radius undercuts the "tight isolation" demo.
- No changes to the Botabot app (Rust/GPUI): the agents get the tool via their kagent definitions,
  exactly like Exa and Polygon. "Working on issues in the UI" happens through chat.

## Constraints

- **Identity:** the gateway holds the **user's personal Linear API key** (decided). Issues and
  comments the agents create show the user's name.
- **Write scope (decided):** create, update, comment, and all reads. No deletes, no admin.
- Key is loaded on the VM into a Kubernetes secret, never printed to the transcript, never
  committed (same handling as `exa.env` / `polygon` — `lab/out/` is git-ignored).
- Linear free/standard API rate limits apply; agent prompts tell them to be sparing.

## Approaches

- **A — Gateway → Linear's official hosted MCP (`mcp.linear.app/mcp`) with the API key as a bearer
  header. CHOSEN.** Linear's hosted server accepts a personal API key (not only OAuth), so this is
  the proven Exa pattern with no new code: an `AgentgatewayBackend` (static target
  `mcp.linear.app:443/mcp`, StreamableHTTP, TLS SNI), an `AgentgatewayPolicy` allow-list, an
  `HTTPRoute` under the `tools` gateway, and a `RemoteMCPServer` in kagent. The gateway reaches the
  public internet to Linear just as it reaches `mcp.exa.ai`.
- **B — Per-user OAuth.** Correct per-person attribution, but needs OAuth consent, per-user token
  storage and a browser the sandbox doesn't have. Deferred to the multi-user story.
- **C — Self-host a Linear MCP wrapper over Linear's GraphQL** (like Polygon). Unnecessary: the
  official server already takes a key and exposes the tools we want. Rejected as redundant.

## How it works (decided parts)

```
agent sandbox ──MCP──▶ Substrate egress ──▶ agentgateway "tools" ──Bearer key──▶ mcp.linear.app
```

- New file `lab/cluster/linear.yaml`: `AgentgatewayBackend linear`, `AgentgatewayPolicy
  linear-tools` (allow-list), `HTTPRoute linear` (PathPrefix `/linear/mcp` on the `tools`
  Gateway), `RemoteMCPServer kagent/linear`. Mirrors `exa.yaml`.
- Auth: `Authorization: Bearer <key>`. Unlike Exa's raw `x-api-key`, Linear needs the `Bearer `
  scheme. The builder verifies whether agentgateway's `auth.location.header` supports a scheme/
  prefix or whether the secret value must be stored as the full `Bearer <key>` string, and uses
  whichever the gateway supports.
- Allow-list names the create/update/comment/read tools. The exact hosted tool names are
  **enumerated by the builder** via `tools/list` through the gateway (Exa/Polygon precedent),
  since the hosted server's names aren't reliably documented; deletes/admin are excluded.
- Agent definitions (`coder.yaml`, `assistant.yaml`, `probe.yaml`) gain the Linear tool bindings
  and a short prompt line (what they can do, be sparing, actions are attributed to the user).

## What's left to the builder

- Enumerate the hosted server's tool names through the gateway and pin the allow-list to the
  create/update/comment/read subset; exclude deletes and admin.
- Resolve the bearer-header mechanism (scheme support vs. full-value secret).
- Add Linear checks to `lab/isolation.sh` and the write-up (`docs/wiki/Isolation.md`), mirroring
  the Exa/Polygon checks: allowed-tool list, a read returns data, a disallowed tool refused,
  `mcp.linear.app` resolves-not in a sandbox.
```
