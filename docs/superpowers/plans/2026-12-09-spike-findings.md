# Spike findings (Task 1) · 2026-12-09

Lab: kagent 1.0.1, agentgateway v1.8, Claude runtime `claude-harness@sha256:111d28bc…` (Claude Code
2.1.285). Throwaway resources: `spike-assistant` (Agent + AgentTemplate), `spike-coder` (template).

## 1a. Subagent handoff works

`spike-assistant` (`claude-default`) with `tools: [{subAgent: {name: coder, templateRef: spike-coder}}]`
handed "run a Python one-liner" to the coder, which ran it, and the assistant reported back.

**Constraint:** with `templateRef: coder` the Agent is `Compatible=False`: *"Claude local agent
"coder" cannot contain MCP or nested agent tools yet"*. A template used as a Claude subagent must
have **no MCP tools and no subagents**. (`spike-coder` = `coder` without `tools`.)

**Image:** Alpine; has `git`, `wget`, `apk`; **no `python3`, `curl` or `node`**. Runs as uid 65532,
workdir `/data`.

## 1b. The subagent acts as the person

The coder subagent fetched the git gateway's `/whoami` (with `wget`): `linked: true`, login
`samilton`, the person's name and noreply email, and `session` equal to the conversation's own
kagent session. Same session, same person: the git broker needs no change.

## 1c. What a handoff looks like over A2A

Recorded: `src/backend/testdata/subagent_stream.jsonl` (A2A 1.0 `result` objects, one per line).

- The handoff is a `function_call` data part named **`Agent`**, `args`:
  `{description, prompt, run_in_background, subagent_type: "coder"}`.
- The coder's own tool calls (here `Bash`) stream as ordinary `function_call` / `function_response`
  parts **between** the `Agent` call and its response, **with no marker** of the subagent (no
  parent id). Folding them must go by position: while an `Agent` call is open, calls are its.
- The `Agent` `function_response` is `{"result": [{"type":"text","text": …}]}`. The text is a fixed
  preamble ending `The report follows:\n`, then the report indented two spaces, then trailer lines
  `agentId: …` and `<usage>…</usage>`.
- Then the assistant's own reply streams as text chunks.

## 1d. Managed settings take effect

`docker run` of the runtime image with Claude Code pointed at the `llm` gateway:
without `/etc/claude-code/managed-settings.json`, the model asks for `WebSearch` (denied only by
the `-p` permission prompt); with `{"permissions":{"deny":["WebSearch","WebFetch"]}}` mounted,
**`WebSearch` is not in the tool list at all**.

## 1e. How the guard attaches

`AgentgatewayPolicy.spec.traffic.extAuth` supports `http` (path, headers), `forwardBody
{maxSize}`, and `failureMode` (default **FailClosed**). Use it: `llm-guard` is an HTTP ext-authz
service that receives the body and answers 200 or 403. (Also available but not chosen:
`backend.ai.transformations`, CEL rewrites of body fields, which would silently strip tools
instead of refusing.)

## 1f. Exa's MCP server

- Endpoint `https://mcp.exa.ai/mcp`, streamable HTTP (SSE responses, `mcp-session-id`).
- Key: header **`x-api-key`** (query `exaApiKey` also accepted).
- Tools: **`web_search_exa`** (EXA_SEARCH), **`web_fetch_exa`** (EXA_CONTENTS), plus `agent_run`,
  `agent_run_status` (to be blocked).
- Search works with no key too (free tier). The gateway's key buys quota and attribution, not access.
- `lab/out/exa.env` holds the bare key (no `name=`).

## 1g. Running probes in a sandbox

Sandboxes are gVisor sandboxes inside the `atelet` DaemonSet (ate-system), not pods: no
`kubectl exec`. Use a `probe` agent driven by fixed commands. Consequence for Task 9: sandbox
traffic leaves through Substrate (`atenet-router`, `atenet-egress`), so in-cluster reach is
governed there; Kubernetes NetworkPolicies on sandbox pods don't apply as such.
