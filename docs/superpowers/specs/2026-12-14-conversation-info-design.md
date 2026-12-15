# Conversation names, Info pane, gateway metering, shortcuts

Status: draft for review. Date: 2026-12-14.

## Why

Botabot is about to be shown to the person's manager, and later used by people who are not developers. Today the main view looks like a developer tool: `kagent/...` labels, "stopped" on every row, a `$0.0000` line that is always zero, test agents in pickers, and conversation names like "new" and "tester". The person wants:

1. conversations named for what they are about, automatically;
2. the technical detail moved out of the main view into an **Info pane**, like Get Info in macOS Finder or Properties in Windows Explorer: on demand, plain language, for anyone who cares;
3. model usage and cost that are true, measured at the gateway;
4. fast keyboard access to conversations, on macOS and Windows.

## Goals

- Every conversation gets a short descriptive name (3–6 words) after its first message, refined once after its second, by a small model (Haiku).
- The main view shows only what a non-developer needs: the name, a status only when it matters (running, needs you, error), and nothing about agents, backends or money.
- An Info pane per conversation, opened with ⌘I / Ctrl+I or an ⓘ button in the conversation header, showing:
  - **General:** name (editable), created, last activity, number of turns.
  - **Usage:** models used, input and output tokens, estimated cost, all **measured at the `llm` gateway**, including delegated agents' work, with a note that cost is an estimate from list prices.
  - **Activity:** agents and tools used, with counts, in the same human labels as the steps ("Reading your email ×3", "Searching the web ×2"), plus how many calls were held for the person's OK and what they decided.
  - **Protection:** a short plain-language summary of how this conversation was isolated (runs in a sandbox, no passwords held by agents, mail read-only, outbound calls held after mail), with a link to the "How Botabot keeps this safe" page.
  - **Accounts:** which connections were used (Microsoft 365, GitHub, Linear).
- Keyboard: ⌘1–⌘8 / Ctrl+1–Ctrl+8 jump to the Nth conversation in sidebar order; ⌘9 / Ctrl+9 to the last; ⌘I / Ctrl+I toggles Info. Holding ⌘ / Ctrl shows the numbers beside the first nine rows. All appear in the shortcuts sheet (⌘/).

## Non-goals

- Billing, budgets, limits or alerts. The numbers are informational.
- Usage for the local Claude Code / Agent SDK backends (they are being retired, BOT-17).
- Renaming the existing test conversations by hand; the namer may be run on them once (see Names).

## Anti-goals

- A name or Info pane that leaks content to somewhere the conversation could not already reach. The namer sees the same text the assistant already saw and runs through the same gateway.
- Usage numbers an agent can inflate, hide or forge. They come from the gateway, never from agent output.
- Hiding information people relied on: everything removed from the main view is still in the Info pane.

## Decisions

### Usage from the gateway (the person chose this)

Approaches considered:
1. kagent's per-turn usage field: cheapest, but reported by the agent itself, possibly empty for the Claude runtime, and may not include delegated work.
2. **Measure at the `llm` gateway (chosen):** every model call already passes through it with token counts; it is the source of truth and cannot be misreported by a compromised agent.
3. Both, switching later: rejected as two code paths for one number.

Design:
- The `llm` gateway's access log (or OTLP export) already carries per-request token usage. Each request also carries the sandbox's session identity (the same actor token the brokers map to a person and session).
- A small Rust service, **`meter`** (namespace `meter`, no egress), receives those records, maps session → conversation (kagent context id), and keeps per-conversation totals per model: requests, input tokens, output tokens, cache tokens where reported.
- Delegated work counts toward the parent conversation: `delegate-mcp` already logs one audit line per `ask_agent` with caller session and child context; `meter` uses that mapping (or delegate-mcp reports it to `meter` directly) so a child conversation's usage rolls up into its parent and is also shown as its own line ("mail agent: …").
- Cost = tokens × a price table in `meter`'s config (per model, per million input/output/cache tokens), labelled "estimate".
- The app reads `GET /usage/<context id>` through the Entra-checked `kagent` gateway; `meter` returns data only for conversations owned by the signed-in person (same ownership check kagent uses). Same rule as everything else: one person can never see another's usage.
- Storage: a small table or file on a PVC; losing it loses history of numbers, not conversations. Retention follows BOT-18 (archived with the conversation).
- The naming calls (below) are metered too and shown as "Naming".

### Names (my call; correct if wrong)

- After the first completed turn, the app asks the namer for a 3–6 word title from the first message (and the first reply if short); after the second turn it asks once more with both messages, then stops.
- Namer = Haiku, called through the `llm` gateway on a dedicated, narrow route usable only by the app (Entra token, Botabot.User role), with a fixed system prompt, a small max-token limit, and no tools. No Anthropic key on the Mac.
- The title is written to the kagent session's name so it survives restarts and shows everywhere. A name the person set by hand is never overwritten (the app records that it was manual).
- Content handling: the namer sees text the conversation already contains; a conversation that has read mail is still named (the title stays inside Botabot), but the namer's output is treated as untrusted display text (length-capped, control and bidi characters stripped).
- If the namer fails, the conversation keeps its current name; no error shown.
- One-off: offer "Name these for me" for existing conversations with placeholder names.

### De-cluttering (my call)

- Sidebar row: name, and a status dot only when running, needs you, or error. No backend badge (`kagent`, `CLI`), no agent list, no "stopped".
- Header: no `$` total and no "N running · N need you" developer line; keep a count of conversations needing the person.
- Probe and test agents (`*-probe`, `k8s-helper` unless explicitly enabled) hidden from every picker, including Schedules.
- Schedules: the preset buttons stay; the cron field moves under "Advanced".
- Agent names shown in human form where they still appear ("Mail", "Coder", "Assistant").

### Shortcuts (my call)

- Use the existing `secondary!` macro in `src/fleet.rs` so macOS gets ⌘ and Windows/Linux get Ctrl.
- Order = the sidebar's visible order (including any grouping), so the number matches what the person sees.
- ⌘9 = last, matching browsers and Slack on both platforms.
- Number hints appear while the modifier is held (on Windows, Ctrl held for ~300 ms, to avoid flashing on every Ctrl shortcut).

## Constraints

- Everything the app calls goes through the Entra-checked `kagent` gateway or the new narrow namer route; no new direct network paths from the app.
- `meter` has no internet egress and no access to IMDS; it never stores prompt or reply text, only counts.
- Isolation proof (`lab/isolation.sh`) gains checks: one person cannot read another's usage; `meter` stores no content; the namer route rejects a sandbox's session token.

## Left to the builder

- Whether `meter` consumes access logs or OTLP from agentgateway v1.8.1 (pick whichever carries token usage and the session claim reliably).
- Exact layout of the Info pane (side panel vs sheet), within the sections above.
- The price table's initial values (current list prices for the models the lab uses).

## Builder check: resolved (all marked as my call; the person may correct)

1. **Gateway logging is unproven in v1.8.1** (nothing in `lab/` configures access logs or OTLP; the session identity is the Substrate actor JWT in `x-api-key`, `sub = actor/kagent/session-<id>`, lowercased). *My call:* the plan starts with a short spike: can agentgateway v1.8.1 emit per-request token usage plus the validated `jwt.sub` into an access log or OTLP export? If yes, `meter` consumes that. If no, `meter` becomes an ext_proc/ext_authz-style hop on the `llm` route (like `llm-guard`) that reads usage from responses, and is **fail-open for metering only** (a metering outage must never block model calls; missed records are logged as gaps).
2. **Session id vs context id** (lowercased actor name). *My call:* the spike confirms whether kagent's session id equals the A2A `contextId` the app stores (compare case-insensitively). If they differ, `meter` resolves the mapping from kagent's database read-only through a dedicated, least-privilege credential, never through a person's token.
3. **Delegation rollup** has no durable source (delegate-mcp's parent→child map is in memory). *My call:* delegate-mcp reports each new child context to `meter` on an internal port that only delegate-mcp may reach (NetworkPolicy + a shared service token), at the moment it creates the child. `meter` persists the mapping, so restarts of either side don't lose rollup. Sandboxes cannot reach that port, so they cannot move usage between conversations.
4. **Namer path.** *My call:* no new public listener. The app calls `/namer` on the existing Entra-checked `kagent` gateway (Botabot.User). That routes to a small `namer` service (in the `meter` namespace) which:
   - checks the caller owns the conversation id it names (same ownership rule as `/usage`);
   - calls Haiku through the existing Anthropic backend with a fixed prompt, small max-tokens, no tools;
   - reports its own token usage to `meter` against that conversation ("Naming").
   Sandboxes cannot reach `namer` (NetworkPolicy), and the `llm` route is unchanged.
5. **Manual names.** Rename uses kagent's own session rename (`rename_session` over kagent `/mcp`, `go/core/internal/mcp/sessions.go:205`; the spike confirms 1.0.1 exposes it). The "set by hand" flag is stored server-side in `meter`'s per-conversation metadata, so it holds across devices. Info-pane rename uses the same call and sets the flag.
6. **Activity, held calls, accounts.** *My call:* derived from data that survives restarts and other devices: activity and accounts from the conversation's stored history (`load_history`, `src/backend/kagent.rs:357`), held calls and decisions from the broker's taint records for that session. The Info pane works for old and resumed conversations, not only live ones.
7. **Retention.** `meter` keeps counts only. Deleting usage when a conversation is deleted or archived is deferred to BOT-18 and noted there.

## Spike result

Details in `2026-12-14-conversation-info-spike.md`.

- **`INGEST = otlp`**: the `llm` gateway's access-log OTLP export (`frontend.accessLog.otlp`,
  protocol `HTTP`, `POST /v1/logs`, OTLP protobuf) is pushed to `meter :9101`, with
  `filter: has(llm.inputTokens) || has(llm.outputTokens)`. That sends usage records, including
  streams cut short (which carry `message_start`'s counts, with output understated), and never
  401s, refusals, 5xx or count_tokens. No ext_proc hop is needed.
- Each record carries the validated `jwt.sub` (`actor/kagent/session-<id>`) together with
  `gen_ai.operation.name`, `gen_ai.request.model`, `gen_ai.response.model`, `gen_ai.response.id`,
  and the int attributes `gen_ai.usage.input_tokens`, `gen_ai.usage.output_tokens`,
  `gen_ai.usage.cache_read.input_tokens` and `gen_ai.usage.cache_creation.input_tokens`.
  `gen_ai.usage.input_tokens` is the **total** (uncached plus cache read plus cache write), so
  uncached input = input − cache_read − cache_creation. Streaming output counts are the final ones.
- `count_tokens` is `gen_ai.operation.name=count_tokens` with no usage fields, and isn't metered.
- Measured: an OTLP endpoint that never answers, or answers after 30 s, didn't slow or fail model
  calls (mean about 43 ms in both cases and in the baseline, 3,600-call burst included). The export
  is async (`try_send` into a 2,048-record queue, 10 s per-export timeout, drop when full). No
  extra setting is needed. `meter` must reply 2xx at once, or the gateway logs batches it received
  as lost.
- Records sent while `meter` is down or slow are lost to `meter`, so they aren't counted as gaps.
  The gateway's stdout log holds them only for pod log retention, and no task reads it. De-dup on
  `gen_ai.response.id` is precautionary.
- The session id is the contextId, both lowercase (`sub` matches the app's stored `resume`).
- kagent 1.0.1 `/mcp` has `rename_session {session_id, name}`, where an empty name clears it.

## Addendum (2026-12-15): Starred conversations

**Intent.** The person wants to favourite conversations so they sit at the top of the sidebar.

**Approaches.** (a) Star stored in meter's per-person conversation Meta (picked by the person): follows them to other devices and the future web client; costs a small meter change and redeploy. (b) Local only in fleet.json: simpler, but doesn't travel.

**Design.**
- meter `Meta` gains `starred: bool` (default false; schema migration via user_version). `GET/PUT /conversation-meta/{ctx}` carry it; same owner check, identical 404, ids and flags only. A PUT that omits `starred` must not clear it (read-modify-write as with manual_name).
- App: a star on each sidebar row (shown on hover, filled when starred), **Star / Unstar** beside Rename in the conversation header, and ⌘D / Ctrl+D. Starring applies to the conversation's lead context; read-only coder views can't be starred and move with their conversation.
- Sidebar: a **Starred** section at the top, then the rest in today's order. ⌘1–9 and number hints follow the displayed order (one `leads()` source of truth).
- Load stars for all conversations at startup and on sign-in (respect the account epoch: drop results across sign-out/sign-in); optimistic toggle, reverted with a quiet note if the PUT fails; per-person rate limits respected (batch/space the startup reads or add a list endpoint `GET /conversation-meta?ids=…` owner-checked per id — builder's call, but never more than the gateway limit allows).
- Isolation: a live check that starring a random id returns the identical 404; cross-person variant in the second-person wait set.

**Left to the builder:** exact icon, hover behaviour, whether starred rows keep their own relative order (default: most recent first, like the rest).
