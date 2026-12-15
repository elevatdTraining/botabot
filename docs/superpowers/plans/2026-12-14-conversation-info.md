# Conversation names, Info pane, gateway metering, shortcuts: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Conversations get descriptive names from Haiku, the main view loses its developer clutter, each conversation gets an Info pane with gateway-measured usage, and ⌘/Ctrl+1–9 jump between conversations.

**Architecture:** A new Rust service `meter` (crate `connectors/meter`, two binaries: `meter` and `namer`) records per-call token counts from the `llm` gateway against sessions, rolls delegated child conversations into their parents, and serves per-conversation usage to the app through the Entra-checked `kagent` gateway. `namer` names conversations with Haiku behind the same gateway. The app (GPUI, `src/`) adds auto-naming, an Info pane, de-cluttering and number shortcuts.

**Tech Stack:** Rust (axum, tokio, serde, rusqlite with `bundled`, reqwest; shared `connector-core`), agentgateway v1.8.1, kagent 1.0.1, GPUI.

**Spec:** `docs/superpowers/specs/2026-12-14-conversation-info-design.md` (approved; its "Builder check: resolved" section is binding).

**Runs after:** the BOT-16 delegation plan (`docs/superpowers/plans/2026-12-14-agent-delegation.md`) is complete; both change the app and the gateways.

## Global Constraints

- Usage comes from the `llm` gateway, never from agent output or kagent's usage field.
- `meter` and `namer` store and log counts and ids only: never prompt, reply, tool-argument or title text in logs; `meter` never stores content at all.
- Neither service has internet egress except `namer` → the existing Anthropic backend path; neither can reach IMDS.
- Every app call goes through the existing Entra-checked `kagent` gateway (Botabot.User). No new public listener; the `llm` route's behaviour for sandboxes is unchanged.
- Ownership: `/usage`, `/conversation-meta` and `/namer` answer only for conversations the caller owns, decided by asking kagent `GET /api/sessions/<id>` with the caller's own forwarded token; anything else (not found or not owned) returns the same `404 {"error":"not found"}`.
- Session ids are compared lowercased (Substrate actor `sub = actor/kagent/session-<id>`, lowercased by kagent).
- Metering is fail-open: a `meter` outage never blocks or slows a model call; missed records are counted as gaps and shown as "some usage may be missing".
- Cost is labelled "estimate", computed from a price table (USD per million input / output / cache-read / cache-write tokens per model) in `meter`'s config.
- Namer: Haiku (`claude-haiku-5-5`), fixed system prompt, `max_tokens` 24, no tools; titles 3–6 words, at most 60 characters, control/bidi/zero-width characters stripped, no surrounding quotes; a manually set name is never overwritten.
- Info pane labels reuse `session::activity()` phrases ("Reading your email", "Searching the web", …).
- Shortcuts use the existing `secondary!` macro (`src/fleet.rs:30`): ⌘ on macOS, Ctrl elsewhere.
- Probe/test agents (`*-probe`, `k8s-helper`) are hidden from every picker unless the developer setting "Show test agents" is on.
- git, cargo and tofu run via `nix develop --command sh -c '...'`; app builds use `--features runtime-shaders`. Commit messages end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never print tokens or `lab/out/*.env` values.

## Review Focus

1. Info opened on a brand-new conversation, or while `meter` is down → "No model usage recorded yet" / "Usage unavailable right now", never `$0.00` presented as fact or an error dialog. (Task 9 test `info_usage_states`.)
2. A guessed or another person's conversation id on `/usage`, `/conversation-meta` or `/namer` → `404 not found`, identical to a missing id. (Task 3 test `foreign_context_is_not_found`, Task 5 test `namer_rejects_foreign_context`, Task 6 isolation check `usage_cross_person`.)
3. Namer output that is empty, over-long, quoted, multi-line, or carries bidi/zero-width characters → cleaned or ignored, the old name kept. (Task 5 test `sanitize_title_cases`.)
4. ⌘3 with only two conversations, ⌘1 with none, ⌘9 with exactly one → no-op / the only one; numbers follow the sidebar's visible order after a rename or reorder. (Task 10 test `number_shortcut_targets`.)
5. A delegated child's usage arriving before (or without) its parent mapping → stored by session and attributed at query time once the mapping exists; never dropped, never attributed to the wrong parent. (Task 2 test `late_child_mapping_rolls_up`.)

---

### Task 1: Spike: what the gateway and kagent actually expose

**Files:**
- Create: `docs/superpowers/specs/2026-12-14-conversation-info-spike.md`
- Modify: `docs/superpowers/specs/2026-12-14-conversation-info-design.md` (append "Spike result" naming the chosen ingestion path)

**Interfaces:**
- Produces: `INGEST = access-log | otlp | ext-proc` (recorded in the spike doc and the spec), the exact record fields available (token counts names, where `jwt.sub` appears), whether kagent session id == A2A `contextId` (case-insensitively), and whether kagent 1.0.1 `/mcp` exposes `rename_session` with its argument names.

- [ ] **Step 1:** In a throwaway namespace, deploy an echo upstream and a copy of the `llm` route config pointing at it (never the real Anthropic backend). Enable agentgateway v1.8.1 access logging (and OTLP if access logs lack token usage) and send one request with a test actor JWT. Record which fields appear for token usage and whether the validated `jwt.sub` can be added to the log line. Token values must never be logged; claims only.
- [ ] **Step 2:** For one existing conversation of sam's, compare the A2A `contextId` stored by the app (`src/store.rs`) with the kagent session id behind the sandbox actor name (`kubectl get` the Substrate actor; ids only).
- [ ] **Step 3:** Call kagent `/mcp` `tools/list` with sam's token and record whether `rename_session` exists and its schema.
- [ ] **Step 4:** Delete the throwaway namespace; confirm nothing was left behind (`kubectl get all -n <ns>` → NotFound).
- [ ] **Step 5:** Write the spike doc (findings + chosen `INGEST` with reason) and append "Spike result" to the spec. If `INGEST = ext-proc`, note the fail-open behaviour required by Global Constraints. Commit both.

### Task 2: `meter` core: records, store, rollup, cost

**Files:**
- Create: `connectors/meter/Cargo.toml`, `connectors/meter/src/lib.rs`, `connectors/meter/src/store.rs`, `connectors/meter/src/price.rs`
- Modify: workspace `Cargo.toml` members
- Test: in-module `#[cfg(test)]`

**Interfaces:**
- Produces:
  - `pub struct UsageRecord { pub session: String, pub model: String, pub input: u64, pub output: u64, pub cache_read: u64, pub cache_write: u64, pub at: i64 }` (session already lowercased, without the `actor/kagent/session-` prefix).
  - `pub struct Store` with `Store::open(path: &Path) -> Result<Store>`, `record(&self, r: &UsageRecord) -> Result<()>`, `link_child(&self, parent: &str, child: &str, agent: &str) -> Result<()>`, `note_gap(&self, n: u64) -> Result<()>`, `summary(&self, context: &str, prices: &Prices) -> Result<Summary>`, `meta(&self, context: &str) -> Result<Meta>`, `set_meta(&self, context: &str, m: &Meta) -> Result<()>`.
  - `pub struct Summary { pub models: Vec<ModelLine>, pub children: Vec<ChildLine>, pub naming: Option<ModelLine>, pub total_cost_usd: f64, pub gaps: bool, pub recorded: bool }`; `ModelLine { model, requests, input, output, cache_read, cache_write, cost_usd }`; `ChildLine { agent, context, models: Vec<ModelLine> }`.
  - `pub struct Meta { pub manual_name: bool, pub named_turns: u8 }`.
  - `pub struct Prices` loaded from TOML: `[models."claude-haiku-5-5"] input = .., output = .., cache_read = .., cache_write = ..` (USD per million). Unknown model → cost 0 and `ModelLine.cost_usd` flagged by `price_known: bool`.

- [ ] **Step 1: Failing tests:** `records_sum_per_model` (two records same model → requests 2, tokens summed); `children_roll_into_parent` (child records appear under `children` and in `total_cost_usd`); `late_child_mapping_rolls_up` (record for child before `link_child`, then link → summary includes it); `case_insensitive_sessions` (`ABC` and `abc` are one session); `naming_is_separate` (records with session `naming:<context>` appear only in `naming`); `cost_from_prices` (1,000,000 input tokens at input=3.0 → 3.0); `unknown_model_cost_zero_flagged`; `empty_context_not_recorded` (`recorded == false`); `meta_roundtrip`.
- [ ] **Step 2:** Run `cargo test -p meter` → FAIL (missing items).
- [ ] **Step 3:** Implement with SQLite (`rusqlite`, bundled): tables `usage(session, model, input, output, cache_read, cache_write, at)`, `children(parent, child, agent)`, `meta(context, manual_name, named_turns)`, `gaps(n)`. Attribution happens at query time (rollup resolves `children` on read).
- [ ] **Step 4:** `cargo test -p meter` → PASS; `cargo clippy -p meter --all-targets -- -D warnings` clean.
- [ ] **Step 5:** Commit.

### Task 3: `meter` service: ingestion, child links, `/usage`, `/conversation-meta`

**Files:**
- Create: `connectors/meter/src/main.rs`, `connectors/meter/src/ingest.rs`, `connectors/meter/src/http.rs`, `connectors/meter/src/owner.rs`, `connectors/meter/Dockerfile`
- Test: `connectors/meter/tests/http.rs`

**Interfaces:**
- Consumes: Task 2 `Store`, `Prices`; Task 1 `INGEST` and record fields.
- Produces (HTTP):
  - Ingestion per `INGEST` (log/OTLP receiver on internal port 9101, or ext_proc on 9101); malformed records increment gaps.
  - `POST /internal/child` on internal port 9102, body `{"parent":"<ctx>","child":"<ctx>","agent":"kagent/mail"}`, header `authorization: Bearer <METER_CHILD_TOKEN>` (from a Secret); 401 otherwise.
  - `POST /internal/naming` on 9102 (same token, used by `namer`): `{"context":"<ctx>","model":..,"input":..,"output":..}`.
  - Public port 8080 (only reachable from the kagent gateway): `GET /usage/<ctx>` → `Summary` JSON; `GET /conversation-meta/<ctx>` → `Meta`; `PUT /conversation-meta/<ctx>` body `Meta`.
  - `owner::owns(kagent_url, bearer, ctx) -> Result<bool>`: `GET {kagent}/api/sessions/<ctx>` with the caller's forwarded `authorization`; 200 → true, 404/403 → false.

- [ ] **Step 1: Failing tests** (axum test server, mock kagent): `usage_for_owner` (mock kagent 200 → summary JSON); `foreign_context_is_not_found` (mock 404 → 404 `{"error":"not found"}`); `missing_auth_is_401`; `child_link_needs_token` (wrong/missing token → 401, right → 204); `ingest_counts_gap_on_garbage`; `meta_put_then_get`.
- [ ] **Step 2:** `cargo test -p meter` → FAIL.
- [ ] **Step 3:** Implement. Logs: one line per request with route, status and context id only.
- [ ] **Step 4:** PASS; clippy clean. Docker build context is `connectors/` only (never `lab/out`).
- [ ] **Step 5:** Commit.

### Task 4: delegate-mcp reports child conversations to `meter`

**Files:**
- Modify: `connectors/delegate/src/lib.rs` (where a child context is created, near the existing `audit ask_agent` line, ~`:480`), `connectors/delegate/src/main.rs` (config: `METER_CHILD_URL`, `METER_CHILD_TOKEN`)
- Test: in-module tests

**Interfaces:**
- Consumes: Task 3 `POST /internal/child`.
- Produces: one report per new child context, sent before the child's first turn; failure is logged (`meter child-link failed`) and never fails the delegation.

- [ ] **Step 1: Failing tests:** `reports_new_child` (mock meter receives `{parent, child, agent}` once per new child, not on reuse); `meter_down_does_not_fail_ask`; `token_never_logged`.
- [ ] **Step 2:** FAIL. **Step 3:** Implement. **Step 4:** PASS + clippy. **Step 5:** Commit.

### Task 5: `namer`

**Files:**
- Create: `connectors/meter/src/bin/namer.rs`, `connectors/meter/src/title.rs`
- Test: in-module + `connectors/meter/tests/namer.rs`

**Interfaces:**
- Consumes: Task 3 `owner::owns`, `POST /internal/naming`.
- Produces: `POST /namer` body `{"context":"<ctx>","messages":["<first user msg>", "<optional reply or second msg>"]}` → `{"title":"..."}` or `{"title":null}`; `pub fn sanitize_title(raw: &str) -> Option<String>`.
  - Model call through the existing Anthropic backend path used by `anthropic-wif` (same upstream, no new key), model `claude-haiku-5-5`, `max_tokens` 24, system prompt: `Name this conversation in 3 to 6 plain words. Reply with the name only.` Input text truncated to 2,000 characters total.

- [ ] **Step 1: Failing tests:** `sanitize_title_cases` table: `"  \"Lisbon offsite venues\"\n"` → `Lisbon offsite venues`; `""` → None; 80-char string → None if no clean ≤60 cut at a word boundary exists, else the cut; `"Q1\u{202E}gnp.exe plan"` → bidi removed; `"a\u{200B}b"` → `ab`; two lines → first line only. `namer_rejects_foreign_context` (mock kagent 404 → 404); `namer_reports_usage` (mock model returns usage → `/internal/naming` called with it); `model_error_returns_null_title`.
- [ ] **Step 2:** FAIL. **Step 3:** Implement. **Step 4:** PASS + clippy. **Step 5:** Commit.

### Task 6: Lab wiring and isolation checks

**Files:**
- Create: `lab/cluster/meter.yaml`, `lab/meter-check.sh`
- Modify: `lab/cluster/llm-gateway.yaml` (or the file holding the `llm` gateway; logging/OTLP or ext_proc per Task 1), `lab/cluster/kagent-gateway.yaml` (routes `/usage/`, `/conversation-meta/`, `/namer` → `meter`/`namer`, Entra-checked like the rest), `lab/cluster/egress.yaml` (meter: no egress; namer: Anthropic backend only), `connectors/delegate` deployment env, `lab/isolation.sh`, `docs/wiki/Isolation.md`

**Interfaces:**
- Consumes: Tasks 3–5 images `botabot/meter:0.1`, `botabot/namer:0.1`, `botabot/delegate-mcp` next version.
- Produces: live `/usage/<ctx>`, `/conversation-meta/<ctx>`, `/namer` behind the kagent gateway.

- [ ] **Step 1:** Write `lab/meter-check.sh` (mock-style, like `lab/tools-gateway-check.sh`): a call through a throwaway `llm` route copy produces a usage row; a sandbox token on `/namer` is refused; `/usage` for a context the caller doesn't own → 404.
- [ ] **Step 2:** Add isolation checks (fail closed): `usage_cross_person` (jamie's token on sam's context → 404; WAIT if jamie unlinked/unavailable), `meter_no_content` (meter's DB schema has no text columns beyond ids/model names), `namer_sandbox_refused`, `meter_no_egress`, `usage_live` (after one assistant turn, `/usage/<ctx>` for that conversation has `recorded: true`).
- [ ] **Step 3:** Build images on the VM, deploy, apply routes and policies. `lab/isolation.sh` → all checks passed (record the result line). `lab/egress-check.sh` → pass.
- [ ] **Step 4:** Update `docs/wiki/Isolation.md` check table. Commit.

### Task 7: App: automatic names

**Files:**
- Create: `src/naming.rs`
- Modify: `src/backend/kagent.rs` (rename via kagent `/mcp` `rename_session` per Task 1; `/namer`, `/conversation-meta` calls), `src/fleet.rs` (trigger after turn 1 and turn 2; manual rename sets the flag; "Name these for me")

**Interfaces:**
- Consumes: Task 5 `/namer`, Task 3 `/conversation-meta`.
- Produces: `naming::should_name(meta: &Meta, turns_done: u32) -> bool` (true for turn 1 and 2 when `!manual_name` and `named_turns < turns_done`); `KagentBackend::name_conversation(ctx) -> Result<Option<String>>`; `KagentBackend::rename(ctx, title, manual: bool) -> Result<()>`.

- [ ] **Step 1: Failing tests:** `should_name` table (turn 1 → yes; turn 2 → yes; turn 3 → no; manual → never); `rename_marks_manual` (mock: manual rename PUTs meta `manual_name: true`); `namer_null_keeps_name`; `placeholder_names_detected` (`new`, `tester`, agent-named titles → candidates for "Name these for me").
- [ ] **Step 2:** FAIL. **Step 3:** Implement; naming runs in the background and never blocks the turn. **Step 4:** PASS (`cargo test --features runtime-shaders`), no warnings. **Step 5:** Commit.

### Task 8: App: de-clutter

**Files:**
- Modify: `src/fleet.rs` (`render_sidebar` ~`:1037`, header totals ~`:1040`–`:1160`, row rendering ~`:1540`), `src/schedules_view.rs` (cron under "Advanced"; agent picker), `src/settings.rs` (developer toggle "Show test agents"), the new-conversation agent picker

**Interfaces:**
- Produces: `fn visible_agents(all: &[String], show_test: bool) -> Vec<String>` (filters `*-probe` and `k8s-helper`); `fn human_agent(name: &str) -> String` (`kagent/mail` → `Mail`); `fn row_status(s: &Session) -> Option<Status>` (Some only for Running, NeedsYou, Error).

- [ ] **Step 1: Failing tests:** `visible_agents_hides_probes`; `human_agent_names`; `row_status_only_when_it_matters`.
- [ ] **Step 2:** FAIL. **Step 3:** Implement: sidebar rows show name + status dot only; no backend badge, agent list, "stopped" or `$`; header keeps "N need you" only when N > 0. **Step 4:** PASS, no warnings. **Step 5:** Commit.

### Task 9: App: Info pane

**Files:**
- Create: `src/info_view.rs`
- Modify: `src/fleet.rs` (action `ToggleInfo`, ⓘ button in the conversation header), `src/backend/kagent.rs` (`usage(ctx)`), `src/settings.rs` shortcuts list

**Interfaces:**
- Consumes: Task 3 `Summary`; `session::activity()`; broker taint records for held calls (existing `/link/taint` endpoints used by `src/backend/confirm.rs`); stored history (`load_history`, `src/backend/kagent.rs:357`).
- Produces: sections General (name editable via Task 7 `rename`, created, last activity, turns), Usage, Activity, Protection, Accounts, per the spec.

- [ ] **Step 1: Failing tests:** `info_usage_states` (recorded → table with models, tokens, "≈ $x.xx estimate"; `recorded:false` → "No model usage recorded yet"; fetch error → "Usage unavailable right now"; `gaps:true` → "some usage may be missing"); `activity_counts_from_history` (three mail reads → "Reading your email ×3"); `held_calls_summary` (2 held, 1 allowed, 1 denied).
- [ ] **Step 2:** FAIL. **Step 3:** Implement as a right-side panel toggled by ⌘I / Ctrl+I; works for loaded (non-live) conversations. Protection text is fixed copy:
  `Ran in an isolated sandbox · Agents never held your passwords or keys · Mail was read-only · Anything sent outside after reading mail waited for your OK` (only the clauses that apply to this conversation), plus a "How Botabot keeps this safe" link to `docs/wiki/Isolation.md`'s published page.
- [ ] **Step 4:** PASS, no warnings. **Step 5:** Commit.

### Task 10: App: number shortcuts

**Files:**
- Modify: `src/fleet.rs` (`actions!`, `bind_keys` ~`:36`, `leads()` ~`:635` order, sidebar hint rendering), `src/settings.rs` shortcuts list

**Interfaces:**
- Produces: `actions` `GoTo1`…`GoTo8`, `GoToLast`, `ToggleInfo`; `fn number_target(leads: &[usize], n: u8) -> Option<usize>` (n in 1..=8 → `leads[n-1]`; 9 → last; out of range → None).

- [ ] **Step 1: Failing test:** `number_shortcut_targets` (2 leads: 1→first, 2→second, 3→None, 9→second; 0 leads: all None; 1 lead: 9→it).
- [ ] **Step 2:** FAIL. **Step 3:** Bind `secondary!("1")`…`secondary!("9")` and `secondary!("i")`; show faint 1–9 beside the first nine sidebar rows while the modifier is held (on non-macOS after ~300 ms held). **Step 4:** PASS, no warnings. **Step 5:** Commit.

### Task 11: Docs and tickets

**Files:**
- Modify: `docs/wiki/Architecture.md` (+ regenerate `docs/wiki/Architecture.pdf` as before), `README.md` (shortcuts), BOT-18 in Linear (note: usage rows follow conversation deletion/archival)

- [ ] **Step 1:** Add `meter` and `namer` to the architecture diagram and text; regenerate the PDF.
- [ ] **Step 2:** Add the shortcuts table to `README.md`.
- [ ] **Step 3:** Comment on BOT-18 that `meter` rows must be archived/deleted with their conversation.
- [ ] **Step 4:** Commit.

### Task 12: Starred conversations

**Spec:** design doc, "Addendum (2026-12-15): Starred conversations".

**Files:** connectors/meter (Meta `starred`, migration, GET/PUT, optional batch read), src/naming.rs or a new src/star.rs (meta client), src/fleet.rs (row star, header Star/Unstar, Starred section, `leads()` order), src/settings.rs (SHORTCUTS: ⌘D/Ctrl+D), lab/isolation.sh, README shortcuts, docs/wiki/Isolation.md if the route table changes.

- [ ] Tests first: meter — `starred` round-trips, a PUT without `starred` keeps it, a migrated old DB reads false, not-owned → identical 404. App — `leads()` puts starred first and ⌘1–9 follow it; toggling is optimistic and reverts on failure; results across an account change are dropped; read-only views can't be starred.
- [ ] Implement; redeploy meter (bump version); verify live (star/unstar your own conversation, random id → 404).
- [ ] Add the isolation check; re-run `MAIL_REQUIRE_LINK=1 lab/isolation.sh`.
- [ ] Commit.
