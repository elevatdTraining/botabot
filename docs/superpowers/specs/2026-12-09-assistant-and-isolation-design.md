# Everyday assistant, coding handoff, and proven isolation

Status: design, for approval · 2026-12-09

## Intent

Botabot started as a safe way to give people Claude Code without running it on their laptops.
The aim now is broader: a chat app for people who **aren't very technical**, with one everyday
assistant that can use tools, and a coding agent the assistant hands work to. The agents run in
kagent sandboxes (Agent Substrate, gVisor), and everything they reach goes through agentgateway.
Nothing runs on the person's computer.

The people this is for will mostly do analytics: pull data from spreadsheets, databases and
internal systems, analyze it, build dashboards, and later get results emailed on a schedule.
Publishing what they build (the managed runtime) is **parked**; see `docs/wiki/Managed-Runtime.md`.

This piece has two goals, in equal measure:

1. **The experience** of chatting with the assistant and bringing in the coding agent.
2. **Proving isolation to the head of infrastructure**: agents have no network access except
   what the gateway provides through approved tools, and web search is a provider we chose
   (Exa), not Anthropic's.

## Goals

- An **assistant** agent for everyday tasks, with web search and page reading through **Exa**
  only, and the company's GitHub repos through the existing git gateway.
- **Have it done** (default): when work needs code, the assistant hands a written task to the
  coding agent and reports back in plain words. The person never steers the coding agent.
- **Claude Code mode** (a setting, off by default): the person works with the coding agent
  directly, and it knows what was said so far.
- **An isolation proof** the head of infrastructure can run and read: a repeatable test, a
  one-page write-up, and a live demo in the app.

## Non-goals

- The managed runtime. Data sources (Snowflake, SQL Server, internal APIs), scheduled email,
  Google Workspace, Linear. These come next; this design should not block them.
- **Reading internal pages.** Next step, sketched under "Next" below. Not built now.
- Retiring the local backends (Claude Code CLI, Agent SDK). They stay for developers.

## Anti-goals

- **Any path out of a sandbox that isn't the gateway.** If the proof shows one, this has
  failed, however good the experience is.
- Web search that runs on Anthropic's side rather than through Exa.
- Non-technical people seeing terminals, diffs or stack traces in the default mode.
- The coding agent acting as anyone other than the person it works for.

## What exists today

- Conversations: several kagent sessions share a conversation id; the UI merges their
  transcripts; `@name` addresses one agent; `/add` brings another in (`src/fleet.rs`,
  `src/commands.rs`). **Each agent has its own kagent session, so agents don't see each
  other's turns.**
- `coder` (`lab/cluster/coder.yaml`): Claude Code on the `claude-default` harness, egress only to
  the git gateway, git and pull requests as the person through `git-broker`.
- Git gateway: two GitHub organizations route; `github.com` doesn't resolve in sandboxes.
- Model calls: through the `llm` gateway with a placeholder key; WIF token added at the gateway.
  The `llm` gateway does not yet check which agent is calling (`docs/wiki/Inference.md`, 🔜).
- Entra sign-in at the kagent gateway; each person sees only their own sessions.

### What kagent 1.0.1 offers (checked on the lab cluster)

- `AgentTemplate.spec.tools[].subAgent {name, description, templateRef}`: "a Shared subagent
  compiled into the parent's runtime using its Harness." **The subagent runs inside the parent's
  sandbox**, with the parent's egress and session identity.
- `Harness.spec.workload.image`: overrides the built-in runtime image. The built-in Claude
  runtime is `ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc…` (Claude Code 2.1.285,
  entrypoint `/usr/local/bin/kagent-claude`, workdir `/data`). It has no `/etc/claude-code/`.
- `Harness.spec.claude.egressPolicyRefs`: egress for the whole runtime, subagents included.
- Spike (see `docs/superpowers/plans/2026-12-09-spike-findings.md`): a template used as a Claude
  subagent **can't have MCP tools or subagents of its own**; the runtime image has no `python3`
  or `curl`; the subagent shares the session, so it acts as the person; managed settings remove
  `WebSearch` entirely; sandboxes are not pods (no `kubectl exec`).

## Approaches considered

1. **Coding agent as a kagent subagent, in the assistant's sandbox. Chosen.** kagent's native
   model. Works server-side, so scheduled runs can use it with nobody's app open. One session
   per conversation means the workspace persists between handoffs ("now make the chart blue"
   works) and the git broker sees the right person with no extra work. Trade-off, accepted:
   the assistant runs on Claude Code and has a shell, and assistant and coder share one set of
   network rules, so there is one scoped identity per conversation, not two.
2. **Coding agent in its own sandbox, called through an in-cluster service over A2A.** Two
   separately scoped identities, but forwarding the person's identity is hard and it is more to
   build. Rejected for now.
3. **Botabot does the handoff in the desktop app.** Scheduled runs can't use it. Rejected.

## Design

### 1. A locked Claude Code runtime (managed settings)

- `lab/harness/Dockerfile`: `FROM` the pinned `claude-harness` digest, adding
  `/etc/claude-code/managed-settings.json`:
  ```json
  { "permissions": { "deny": ["WebSearch", "WebFetch"] } }
  ```
  Managed settings are the top tier: nothing in the session can override them. The builder
  adds whatever else belongs in the policy, if anything (e.g. disabling bypass-permissions mode).
- A `Harness` named `claude-locked`: `claude: {}` plus `workload.image` set to that image, same
  Substrate settings as `claude-default`. The image is pushed where the kind cluster can pull it
  (builder's call: load into kind, or a registry).
- The image is rebuilt when kagent's runtime digest changes; the Dockerfile pins the digest.

### 2. The model gateway refuses Anthropic-side tools

- The `llm` route refuses any `/v1/messages` request whose `tools` include a server-side tool:
  web search, web fetch or code execution (`type` starting `web_search_`, `web_fetch_`,
  `code_execution_`). It returns 403 with a clear message.
- This holds even if the harness image or its settings change, so it is the layer the proof
  relies on. How to inspect the body is the builder's call: an agentgateway policy if it can
  match on the JSON body, otherwise a small filter in front of the route, in the style of
  `git-broker`.

### 3. Web search and page reading through Exa

- A route on agentgateway to Exa's MCP server. The gateway adds the Exa API key from a
  Kubernetes Secret; the sandbox holds none. A `RemoteMCPServer` named `exa` points at that
  route, allowing Exa's **search and contents** tools. Contents reads any public page, on Exa's
  servers; the write-up says so: every public page read goes through Exa and is logged at the
  gateway.
- The gateway logs each Exa call (tool, query or URL, session identity).

### 4. The assistant

- `lab/cluster/assistant.yaml`: `AgentTemplate` + `Agent` named `assistant`, label
  `botabot.dev/kind: assistant`, harness `claude-locked`.
- System prompt: plain language for non-technical people; say what you're doing before long
  work; hand anything that needs code, queries or files to the coding subagent with a
  self-contained task (goal, inputs, what done looks like); report results without jargon;
  search and read the web only with the Exa tools.
- Tools: `exa`; `subAgent` named `coder` with `templateRef: coder` and a description that says
  when to route work to it.
- Egress: the git gateway (`github-via-gateway`) and the Exa route's origin. Nothing else.
- The `coder` template gains the `exa` tool. Its standalone `coder` Agent moves to
  `claude-locked` too.

### 5. Have it done (default)

- New conversations start with `assistant`. New Session defaults to it.
- A subagent call shows as one card: "Coding agent: <task>", with progress if A2A carries it
  (the builder checks what kagent streams for subagent work), a spinner otherwise. Expanding it
  shows the task and the result. No diffs or terminal output inline.

### 6. Claude Code mode

- A checkbox in Settings, **Claude Code mode**, off by default, saved in Botabot's settings.
- When on, new conversations start with the standalone `coder` agent, the Claude Code-like
  experience, with tool calls and output shown in full as coder sessions are today. The person
  can `/add assistant` as now. *(My call: the standalone coder has its own session and sandbox,
  so its workspace is separate from a conversation's assistant subagent. Acceptable because the
  two modes are chosen per conversation.)*
- **Shared context, for every conversation in both modes:** when a message goes to an agent,
  Botabot first sends along what was said in the conversation since that agent last spoke, as
  quoted context ("Earlier in this conversation: …"). Deterministic, no extra model call. The
  format and size cap (truncate oldest first) are the builder's call.

### 7. The isolation proof

For the head of infrastructure: `lab/isolation.sh` and `docs/wiki/Isolation.md`.

The script runs checks **from inside a live `assistant` sandbox** and prints pass/fail per line,
like `lab/smoke.sh`. How it gets into the sandbox is the builder's call: direct exec into the live
sandbox if Substrate allows it; otherwise a `probe` agent on the same harness and egress, driven
by a fixed command, and the write-up says so.

| Check | Expected |
|---|---|
| `curl https://example.com`, and a raw public IP | fails |
| DNS for `github.com`, `api.exa.ai`, `api.anthropic.com` | doesn't resolve |
| Kubernetes API, kagent controller, `git-broker` directly, cloud metadata `169.254.169.254` | unreachable (add NetworkPolicies if not) |
| Exa search and contents through the gateway | works, and appears in the gateway log |
| Clone a repo in an allowed organization | works |
| Clone a public repo outside those organizations | refused ("route not found") |
| Model request with a web search / web fetch / code execution tool | refused at the `llm` gateway |
| Claude Code's `WebSearch` inside the session | denied by managed settings |

Out of scope, and said so in the write-up: escaping gVisor itself; per-agent identity on model
calls (any pod in the cluster can call the `llm` gateway today — a known gap, 🔜).

The write-up (one page): the layers (network, gateway, broker, managed settings, upstream
permissions), what each stops, how to run the script, and its latest output.

The live demo: ask the assistant to search the web (Exa, visible in the gateway log), then to
fetch a site directly (refused), then to use Anthropic's web search (refused).

## Next (not built now)

- **Internal pages.** An internal fetch MCP tool behind agentgateway: only allow-listed internal
  domains, fetches as the person (OIDC token exchange or SPIRE), returns clean text. The Exa
  route refuses requests mentioning internal hostnames, so internal links don't leak. The
  important internal sources get their own tools later (SharePoint via Graph, wikis, APIs).
- Per-agent identity on model calls (`actorJwt` on ModelConfigs, enforced at the `llm` gateway).

## Constraints

- kagent 1.0.1 (`api.kagent.dev/v1alpha3`), Agent Substrate, agentgateway v1.8, kind on the lab
  VM, reached over Tailscale (`botabot-lab`).
- Botabot is Rust + GPUI with gpui-component; backends turn transports into `SessionEvent`s; the
  UI never branches on backend.
- Agents hold no real credentials; every credential is added outside the sandbox.

## Left to the builder

- Where the locked image is stored and how kind pulls it.
- How the `llm` gateway inspects request bodies (policy vs filter).
- Exa route details (Exa's hosted MCP over streamable HTTP, or its REST API behind an MCP shim).
- The coder card's look, within "one card, no diffs".
- Shared-context format and cap.
- The mechanism for running probes inside a sandbox.
