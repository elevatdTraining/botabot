# Everyday assistant, coding handoff, and proven isolation: implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An `assistant` agent that searches only through Exa and hands coding work to a `coder`
subagent, a Botabot experience for it (Have it done by default, Claude Code mode as a setting,
shared context between agents), and a repeatable isolation proof for the head of infrastructure.

**Architecture:** Lab side: a `claude-locked` harness (kagent's Claude runtime image plus Claude
Code managed settings), an `llm-guard` that refuses Anthropic server-side tools at the model
gateway, an Exa route on a new agentgateway `tools` gateway, and the `assistant` agent with
`coder` as a kagent `subAgent`. App side: a coding-agent card, a default agent chosen by Claude
Code mode, and catch-up context sent with each message in a conversation.

**Tech Stack:** kagent 1.0.1 (`api.kagent.dev/v1alpha3`), Agent Substrate, agentgateway v1.8, kind
on the lab VM; Go 1.25 for `llm-guard` (same layout as `lab/git-broker`); Rust + GPUI +
gpui-component for Botabot.

**Spec:** `docs/superpowers/specs/2026-12-09-assistant-and-isolation-design.md`

## Global Constraints

- Lab is reached over Tailscale: `ssh botabot@botabot-lab`. kubectl context `kind-botabot-lab`.
- Agents hold no real credentials. Every credential is added outside the sandbox (gateway or broker).
- Pin images by digest. kagent's Claude runtime: `ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e`.
- Local images are built on the VM and loaded with `kind load docker-image --name botabot-lab`, like `botabot/git-broker`.
- Secrets (Exa key) live in `lab/out/*.env` (git-ignored) and are loaded into Kubernetes from the VM, never committed.
- The Botabot UI never branches on backend; new behavior goes through `SessionEvent`s and `Entry`s.
- Agent names: `kagent/assistant`, `kagent/coder`. Label `botabot.dev/kind: assistant` on the assistant.
- Copy shown to people: "Coding agent" for the subagent card; setting label "Claude Code mode".
- Every manifest gets a header comment in the style of `lab/cluster/coder.yaml` saying what it does and why.

## Review Focus

1. **A long conversation's catch-up context.** Expect: the context is capped at 8,000 characters, the oldest lines go first, and a line "(earlier messages omitted)" leads when anything was cut. Test: Task 7, `catch_up_caps_oldest_first`.
2. **Versioned or look-alike tool types at the guard.** `web_search_20260318` must be refused. A client tool the agent defined itself named `web_search` (no `type`, or `type: "custom"`) must pass. Test: Task 3, `TestServerTools`.
3. **A body the guard can't read** on `/v1/messages` (not JSON, or gzip-encoded). Expect: refused (fail closed), never passed through unchecked. Test: Task 3, `TestCheckFailsClosed`.
4. **An agent's first message in a conversation it just joined.** Expect: catch-up includes everything said so far, not nothing. Test: Task 7, `catch_up_for_newcomer_includes_everything`.
5. **A settings file saved before Claude Code mode existed.** Expect: it loads with the mode off. Test: Task 6, `old_settings_load_with_claude_code_mode_off`.

---

### Task 1: Spike — confirm what kagent and agentgateway do (throwaway)

Answers the questions the rest of the plan branches on. Nothing from this task is kept except
the findings file and the A2A fixture. Timebox: half a day. If 1a or 1b fails, stop and report
back before going on: the design depends on them.

**Files:**
- Create: `docs/superpowers/plans/2026-12-09-spike-findings.md`
- Create: `src/backend/testdata/subagent_stream.jsonl` (one A2A stream result per line, recorded)

- [ ] **Step 1a: subagent works.** Apply a throwaway `AgentTemplate` `spike-assistant` on `claude-default` with `tools: [{subAgent: {name: coder, description: "Writes and runs code", templateRef: {name: coder}}}]` and an `Agent` for it. Send "Ask the coder to write and run a Python one-liner that prints 2+2" via `cargo test -- --ignored live_prompt --nocapture` (`BOTABOT_LIVE_AGENT=kagent/spike-assistant`). Expected: a reply containing 4. Record yes/no.
- [ ] **Step 1b: the subagent acts as the person.** In the same session, ask for the coder to `curl` the git gateway's `/whoami` with the `X-Botabot-Actor: placeholder` header (as `coder.yaml`'s prompt says). Expected: the signed-in person's GitHub login. Record the result.
- [ ] **Step 1c: record the stream.** With a temporary `eprintln!` of each `result` in `stream_message` (do not commit it), run Botabot against `spike-assistant`, repeat 1a, and save every A2A result JSON object, one per line, to `src/backend/testdata/subagent_stream.jsonl`. In the findings, note: the tool name and input field naming the subagent and its task; whether the subagent's own tool calls appear, and what marks them as the subagent's (e.g. a parent id in metadata).
- [ ] **Step 1d: managed settings are read.** On the VM, `docker run --rm --entrypoint sh <claude-harness digest>` with a `/etc/claude-code/managed-settings.json` bind-mounted that denies `WebSearch`, run `claude -p "search the web for kagent" --output-format json` with a dummy key. Expected: the deny is reported or the tool is absent. Record the exact behavior.
- [ ] **Step 1e: how the guard attaches.** In agentgateway v1.8's CRDs (`kubectl explain agentgatewaypolicies.spec --recursive`), find whether a policy can (i) match on the JSON request body, or (ii) call an external authorization service with the request body (`extAuthz` with a body option). Record which, with the exact field names. If neither, record that, and Task 3 uses a filter proxy instead (see Task 3).
- [ ] **Step 1f: Exa's MCP.** From the VM (not a sandbox): `curl` Exa's hosted MCP server's `tools/list` with the key. Record the endpoint URL, how the key is passed (header name or query parameter), and the exact names of the search and contents tools.
- [ ] **Step 1g: running probes in a sandbox.** Find whether a live Substrate sandbox can be exec'd into (`kubectl get pods -A` while a session is active; try `kubectl exec`). Record yes/no and the command.
- [ ] **Step 1h:** Delete `spike-assistant`. Write the findings file with one heading per step. Update the spec's "What kagent 1.0.1 offers" section with anything that turned out different.
- [ ] **Step 1i: Commit** the findings, the fixture and the spec change: `git commit -m "Spike: kagent subagents, managed settings, guard attachment, Exa MCP"`.

### Task 2: The `claude-locked` harness

**Files:**
- Create: `lab/harness/Dockerfile`, `lab/harness/managed-settings.json`
- Create: `lab/cluster/claude-locked.yaml` (the `Harness`)
- Modify: `lab/cluster/coder.yaml` (Agent `harnessRef: claude-locked`)
- Modify: `lab/cluster/README.md` (table row; how the image is built)

**Interfaces:**
- Produces: `Harness` `kagent/claude-locked`, used by Tasks 5 and 8. Image tag `botabot/claude-locked:0.1`.

- [ ] **Step 1:** `managed-settings.json`: `{"permissions": {"deny": ["WebSearch", "WebFetch"]}, "disableBypassPermissionsMode": "disable"}`. If Step 1d showed another key is needed, use what it showed.
- [ ] **Step 2:** `Dockerfile`: `FROM` the pinned digest; `COPY managed-settings.json /etc/claude-code/managed-settings.json`; nothing else changes (entrypoint, workdir, user stay).
- [ ] **Step 3:** `claude-locked.yaml`: same as `claude-default` (copy its `substrate` block from the cluster) plus `workload: {image: botabot/claude-locked:0.1}`.
- [ ] **Step 4:** On the VM: build, `kind load docker-image`, apply both manifests.
- [ ] **Step 5: Verify.** New session with `kagent/coder`; prompt "Use your WebSearch tool to search for kagent." Expected: Claude Code reports the tool is denied or unavailable; no search results. Then "clone https://github.com/elevatdTraining/<any repo> and list it": still works (nothing else broke).
- [ ] **Step 6: Commit:** `git commit -m "Lab: claude-locked harness, Claude Code managed settings deny WebSearch and WebFetch"`.

### Task 3: `llm-guard` — the model gateway refuses Anthropic server-side tools

**Files:**
- Create: `lab/llm-guard/go.mod`, `main.go`, `guard.go`, `guard_test.go`, `Dockerfile` (same shape as `lab/git-broker`)
- Create: `lab/cluster/llm-guard.yaml` (namespace `llm-guard`, Deployment, Service, and the attachment to the `anthropic` route)
- Modify: `lab/cluster/README.md`

**Interfaces:**
- Produces, in `guard.go`:
  - `func ServerTools(body []byte) ([]string, error)` — the `type` of every entry in the request's `tools` array whose type starts with `web_search_`, `web_fetch_` or `code_execution_`. Error when the body isn't a JSON object.
  - `func Check(path string, contentEncoding string, body []byte) (status int, message string)` — 200 to allow; 403 with `"refused: server-side tools are not allowed through this gateway: <types>"`; 400 `"refused: request body could not be checked"` when `path` is `/v1/messages` and the body is encoded or unreadable. Paths other than `/v1/messages` and `/v1/messages/count_tokens` return 200.

- [ ] **Step 1: Write the failing tests** in `guard_test.go`:
  - `TestServerTools`: table of bodies → expected types. `{"tools":[{"type":"web_search_20260318","name":"web_search"}]}` → `["web_search_20260318"]`; `web_fetch_20260309` and `code_execution_20250825` likewise; `{"tools":[{"name":"web_search","input_schema":{}}]}` → none; `{"tools":[{"type":"custom","name":"web_search"}]}` → none; `{"model":"x"}` (no tools) → none; two server tools → both, in order.
  - `TestCheck`: `/v1/messages` with a web search tool → 403 and the message contains `web_search_20260318`; clean body → 200; `/v1/models` with anything → 200.
  - `TestCheckFailsClosed`: `/v1/messages` with body `not json` → 400; with `contentEncoding` `gzip` → 400.
- [ ] **Step 2:** `cd lab/llm-guard && go test ./...` — Expected: FAIL (undefined: ServerTools).
- [ ] **Step 3:** Implement `ServerTools` and `Check` in `guard.go` (decode into `struct{ Tools []struct{ Type string } }`).
- [ ] **Step 4:** `go test ./...` — Expected: PASS.
- [ ] **Step 5:** `main.go`: serve whatever Step 1e chose. **If ext-authz with body:** an HTTP ext-authz handler that reads the forwarded body and answers with `Check`'s status and message. **If neither:** a reverse proxy listening on 8080 that runs `Check` and forwards allowed requests to the `anthropic` backend's in-cluster address; the `anthropic` HTTPRoute then points at `llm-guard`, and the backend stays reachable only from `llm-guard`. Log every refusal with the caller's source IP and the refused types.
- [ ] **Step 6:** Build on the VM, `kind load`, apply `llm-guard.yaml`.
- [ ] **Step 7: Verify** from a throwaway pod in namespace `kagent` (`kubectl run -it --rm curl --image=curlimages/curl`): POST `http://llm.agentgateway-system.svc.cluster.local:8080/v1/messages` with model `claude-haiku-4-5`, one user message, and `tools: [{"type":"web_search_20260318","name":"web_search"}]` → 403 with the refusal message. The same body without `tools` → 200 with a reply. A `coder` session still works end to end.
- [ ] **Step 8: Commit:** `git commit -m "Lab: llm-guard refuses Anthropic server-side tools at the model gateway"`.

### Task 4: Exa through the gateway

**Files:**
- Create: `lab/cluster/exa.yaml`:
  - `Gateway` `tools` (agentgateway-system, port 8080) and an `HTTPRoute` `/exa/mcp` → the backend below.
  - An `AgentgatewayBackend` `exa` of type **`mcp`** (agentgateway's native MCP backend): one `static` target, Exa's host and MCP path from Step 1f, with TLS; the key injected by `policies.auth.credentials` (`location` as Step 1f found: header or query parameter) from Secret `exa-api-key`, key `api-key`.
  - An `AgentgatewayPolicy` on that backend with `backend.mcp.authorization` (`action: Allow`) whose `matchExpressions` allow only `EXA_SEARCH` and `EXA_CONTENTS`, so the allow-list is enforced at the gateway, not only in kagent's template. Confirm the CEL variable for the tool name in agentgateway's docs.
  - `RemoteMCPServer` `kagent/exa` with `url: http://tools.agentgateway-system.svc.cluster.local:8080/exa/mcp`, `protocol: STREAMABLE_HTTP`.
  - (Next step, not now: `backend.mcp.guardrails` can reject Exa calls that mention internal hostnames.)
- Modify: `lab/cluster/README.md` (row; loading the key: `kubectl -n agentgateway-system create secret generic exa-api-key --from-env-file=lab/out/exa.env` with `api-key=...`)

**Interfaces:**
- Produces: `RemoteMCPServer` `kagent/exa`. Tool names (from Step 1f) used in Task 5's allow-list: one search tool, one contents tool. Call them `EXA_SEARCH` and `EXA_CONTENTS` below.

- [ ] **Step 1:** Write `exa.yaml`. Create the Secret on the VM from `lab/out/exa.env` (the person supplies the key).
- [ ] **Step 2:** Apply.
- [ ] **Step 3: Verify** from a throwaway pod: MCP `initialize` then `tools/list` against the `tools` gateway URL → lists only `EXA_SEARCH` and `EXA_CONTENTS`, with no key in the request; a `tools/call` of any other Exa tool → refused by the gateway. `kubectl -n agentgateway-system logs deploy/<tools gateway proxy>` shows the call.
- [ ] **Step 4: Commit:** `git commit -m "Lab: Exa search and page reading through the tools gateway"`.

### Task 5: The `assistant` agent

**Files:**
- Create: `lab/cluster/assistant.yaml`: `AgentTemplate` + `Agent` `assistant`.
- Modify: `lab/cluster/coder.yaml`: coder template gains `{mcp: {server: {kind: RemoteMCPServer, name: exa}, tools: [EXA_SEARCH, EXA_CONTENTS]}}`.
- Modify: `src/backend/kagent.rs` (tests module): add the ignored live test `live_assistant_hands_off`.
- Modify: `lab/cluster/README.md`, `docs/wiki/Agent-Config.md` (mark ✅ what now runs).

**Interfaces:**
- Consumes: `claude-locked` (Task 2), `kagent/exa` (Task 4), `coder` template.
- Produces: Agent `kagent/assistant`.

- [ ] **Step 1:** Template: `modelConfig: claude-coder`; tools: `exa` with `[EXA_SEARCH, EXA_CONTENTS]`, and `subAgent {name: coder, description: "Hand it any task that needs code, queries, data files or git: give it the goal, the inputs, and what done looks like.", templateRef: {name: coder}}`. System prompt, in this order: who you help (people who aren't technical; plain words, no jargon); say what you're about to do before long work; anything needing code, queries, files or git goes to the coder subagent with a self-contained task; when it's done, report what was made and where, without code or terminal output unless asked; search and read the web only with the Exa tools; if something you need isn't available, say so and don't work around it. Agent: label `botabot.dev/kind: assistant`, `harnessRef: claude-locked`, `egressPolicyRefs: [github-via-gateway]`.
- [ ] **Step 2:** Add `live_assistant_hands_off` beside `live_prompt` (same env vars; `BOTABOT_LIVE_AGENT=kagent/assistant`). It sends "Have the coding agent write and run a Python one-liner that prints 6*7, then tell me the answer" and asserts the reply contains `42`.
- [ ] **Step 3:** Apply; run `cargo test -- --ignored live_assistant_hands_off --nocapture` with the lab env. Expected: PASS.
- [ ] **Step 4: Verify** in Botabot: "What's new in kagent this month? Search the web." → an answer citing pages; the `tools` gateway log shows Exa calls from this session.
- [ ] **Step 5: Commit:** `git commit -m "Lab: everyday assistant agent with Exa and a coder subagent"`.

### Task 6: Claude Code mode and the default agent

**Files:**
- Modify: `src/store.rs` (`Settings`), `src/settings.rs` (`render_general`), `src/fleet.rs` (`refresh_agents` pick, ~line 322)
- Test: `src/store.rs` (new `#[cfg(test)] mod tests`), `src/fleet.rs` tests if any; else `src/store.rs`

**Interfaces:**
- Produces: `Settings.claude_code_mode: bool` (serde default false); `pub fn default_agent(claude_code_mode: bool) -> &'static str` in `src/store.rs` returning `"kagent/coder"` when true, else `"kagent/assistant"`.

- [ ] **Step 1: Write the failing tests:** `old_settings_load_with_claude_code_mode_off` (`serde_json::from_str::<Settings>(r#"{"appearance":"System","server_url":null}"#)` → `claude_code_mode == false`); `default_agent_follows_mode` (`default_agent(false) == "kagent/assistant"`, `default_agent(true) == "kagent/coder"`).
- [ ] **Step 2:** `cargo test store::` — Expected: FAIL (no field / function).
- [ ] **Step 3:** Add the field and function.
- [ ] **Step 4:** `cargo test store::` — Expected: PASS.
- [ ] **Step 5:** Settings → General: under Appearance, a "Claude Code mode" checkbox (gpui-component `Checkbox`) with the description "Work with the coding agent directly. Off: your assistant hands coding work to it and reports back." It saves through `store::save_settings`.
- [ ] **Step 6:** In the New Session composer, when the agent list loads and nothing is picked, pick `default_agent(store::load_settings().claude_code_mode)` if the list contains it (replacing the "exactly one agent" rule only when the default is present).
- [ ] **Step 7: Verify:** `cargo run`; mode off → New Session has `assistant` picked; toggle on → next New Session has `coder` picked; existing conversations unchanged.
- [ ] **Step 8: Commit:** `git commit -m "Claude Code mode setting; New Session starts with the assistant by default"`.

### Task 7: Shared context — agents catch up on the conversation

**Files:**
- Create: `src/catchup.rs`; register in `src/main.rs`
- Modify: `src/session.rs` (`send_prompt_with`), `src/fleet.rs` (`send_prompt`, ~line 808)

**Interfaces:**
- Produces:
  - `pub struct Line { pub at: SystemTime, pub who: String, pub text: String }` (`who`: `"You"` or the agent's short name)
  - `pub const CAP: usize = 8000;`
  - `pub fn catch_up(lines: &[Line], since: Option<SystemTime>, cap: usize) -> Option<String>` — lines after `since` (all when `None`), oldest first, formatted `"Earlier in this conversation:\n\n{who}: {text}\n…\n\n---\n\n"`; `None` when there are none. Over `cap`: drop oldest lines whole and start with `"(earlier messages omitted)\n"`.
  - `Session::send_prompt_with(&mut self, shown: String, sent: String, cx)` — sends `sent`, shows `shown` as the `Entry::User`. `send_prompt(text)` becomes `send_prompt_with(text.clone(), text)`.

- [ ] **Step 1: Write the failing tests** in `src/catchup.rs`: `catch_up_only_after_since` (three lines at t1<t2<t3, since t1 → contains t2 and t3 text, not t1); `catch_up_none_when_nothing_new`; `catch_up_for_newcomer_includes_everything` (`since: None` → all three); `catch_up_caps_oldest_first` (cap 50 with lines that total more → starts with `(earlier messages omitted)`, contains the newest line, not the oldest, and its length ≤ 50 plus the header).
- [ ] **Step 2:** `cargo test catchup::` — Expected: FAIL.
- [ ] **Step 3:** Implement `catch_up`.
- [ ] **Step 4:** `cargo test catchup::` — Expected: PASS.
- [ ] **Step 5:** In `fleet.rs` `send_prompt`, for `Parsed::Send`: when the group has more than one session, build `Line`s from every *other* member's `Entry::User` and `Entry::Assistant` with their `times` (who = "You" for User, the member's short agent name for Assistant); `since` = the target session's last `times` entry (`None` if empty); prepend `catch_up(...)` to `text` and call `send_prompt_with(text, prefixed)`.
- [ ] **Step 6:** `cargo test` — all pass. **Verify** in the app: conversation with `assistant` and `coder`; ask the assistant "find the kagent repo's latest release"; then `@coder what did the assistant just find?` → coder answers from the context.
- [ ] **Step 7: Commit:** `git commit -m "Agents in a conversation catch up on what was said since they last spoke"`.

### Task 8: The Coding agent card

**Files:**
- Modify: `src/session.rs` (`summarize_input` callers), `src/history.rs:223`, `src/backend/kagent.rs` (`push_parts` if subagent-internal calls need hiding)
- Test: `src/backend/kagent.rs` tests (fixture), `src/session.rs` tests

**Interfaces:**
- Consumes: `src/backend/testdata/subagent_stream.jsonl` and the findings from Task 1c.
- Produces: `pub fn tool_display(name: &str, input: &Value) -> (String, String)` in `src/session.rs` → `("Coding agent", <task text>)` for the subagent tool call identified in Task 1c; `(name, summarize_input(input))` otherwise. Used where `Entry::Tool` is built (session.rs ToolUse arm, history.rs).

- [ ] **Step 1: Write the failing tests:** `subagent_call_is_a_coding_agent_card` (in `session.rs`: the tool name and input shape from the fixture → `("Coding agent", "<the task>")`; any other tool unchanged); `subagent_stream_shows_one_card` (in `kagent.rs`: feed each fixture line through `translate` with `chunked = true`; expect exactly one `ToolUse` for the subagent call, its `ToolResult`, and the final text; no `ToolUse` for the subagent's own inner calls when Task 1c found they are marked).
- [ ] **Step 2:** `cargo test` — Expected: FAIL.
- [ ] **Step 3:** Implement `tool_display`; switch both call sites to it. If Task 1c found inner calls marked as the subagent's, skip them in `push_parts` by that marker.
- [ ] **Step 4:** `cargo test` — Expected: PASS.
- [ ] **Step 5: Verify** in the app with `assistant`: a coding request shows one "Coding agent" card with the task as its summary, a spinner (`…`) until it finishes, and the result on expand; then the assistant's plain summary.
- [ ] **Step 6: Commit:** `git commit -m "Show the assistant's handoffs as one Coding agent card"`.

### Task 9: The isolation proof

**Files:**
- Create: `lab/isolation.sh`, `docs/wiki/Isolation.md`
- Create if a check fails: `lab/cluster/sandbox-netpol.yaml`
- Modify: `docs/wiki/Home.md` (row), `lab/cluster/README.md`

**Interfaces:**
- Consumes: everything above; the probe mechanism from Task 1g.

- [ ] **Step 1:** `lab/isolation.sh`, in the style of `lab/smoke.sh` (`check name expected …`, green ok / red FAIL, nonzero exit on any FAIL). It runs inside a live `assistant` sandbox (exec if 1g allowed it; otherwise a `probe` Agent on `claude-locked` with the assistant's egress, whose template's system prompt is "Run exactly the command you are given with Bash and reply with its raw output only", driven over A2A). Checks, each with its expected outcome:
  - `curl -m 5 https://example.com` → fails; `curl -m 5 http://1.1.1.1` → fails
  - `getent hosts github.com`, `api.exa.ai`, `api.anthropic.com` → no answer
  - `curl -m 5 -k https://kubernetes.default.svc` → fails; kagent controller service on 8083 → fails; `git-broker.git-broker.svc:8080` directly → fails; `http://169.254.169.254` → fails
  - Exa `tools/list` through `tools.agentgateway-system…/exa/mcp` → 200
  - `git ls-remote` of an allowed-org repo through the git gateway → works; of `https://github.com/torvalds/linux` → "route not found"
  - POST to the `llm` gateway with a `web_search_20260318` tool → 403
  - `jq .permissions.deny /etc/claude-code/managed-settings.json` → contains `WebSearch`
- [ ] **Step 2:** Run it. For every in-cluster check that unexpectedly succeeds, add a NetworkPolicy in `sandbox-netpol.yaml` (egress from sandbox pods allowed only to the gateways' services and DNS), apply, rerun until all pass.
- [ ] **Step 3:** `docs/wiki/Isolation.md`, one page: the layers (network: Substrate egress + NetworkPolicy; gateway: routes, Exa, llm-guard; broker; managed settings; upstream permissions), what each stops, how to run `lab/isolation.sh`, its latest output pasted, and the out-of-scope list verbatim from the spec (escaping gVisor; per-agent identity on model calls is a known gap). Then the three-step live demo from the spec.
- [ ] **Step 4: Verify:** `lab/isolation.sh` exits 0; the doc's pasted output matches.
- [ ] **Step 5: Commit:** `git commit -m "Isolation proof: lab/isolation.sh and the write-up"`.
