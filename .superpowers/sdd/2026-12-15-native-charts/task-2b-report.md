# Task 2b report: chart references from the coder

**Status:** done. All commits are on main (not pushed): `939baf1` (chart-spec, charts-mcp), `f9a107e` (delegate-mcp), `de4a8be` (app), `2e7bf00` (lab and isolation), and a last commit with the Isolation.md result and this report.

## What was built

- **chart-spec 0.2.0**: `ChartRef {conversation, call}`, `ShowChart::{Chart, Ref}`, `is_ref`, `is_ref_id`, `validate_ref` and `validate_call`. A ref is `{"ref":{...}}` on its own. Each id is 1 to 64 characters of `[A-Za-z0-9_-]`. Unknown fields are refused. Errors name `ref.conversation` or `ref.call`. 4 new tests.
- **charts-mcp 0.2.0**:
  - The tool takes either a chart or a ref. A ref is checked for shape only, answers `shown`, and logs `show_chart ref` with no ids.
  - The input schema is the Chart schema with nothing required at the top level, plus a `ref` property (ChartRef: both ids required, maxLength 64, additionalProperties false). It is one flat object, with no top-level anyOf.
  - The description adds: x values are drawn evenly spaced, the series of one line or area chart should share x (only shared x values are drawn), and how to pass a ref from a `chart:` line. 4 new tests.
- **delegate-mcp 0.8.0**:
  - `Turn` records the `show_chart` function_call ids it sees in the stream (artifactUpdate parts and Task artifacts).
  - If there are any and the turn completed, it reads the stored task back with `GetTask` (the person's token, the turn's own task id, 20 s timeout, 8 MiB cap). `chart_lines` then emits one `chart: {"conversation":"<ctx>","call":"<id>"}` per call. It counts only calls that are a function_call part with a `show_chart` name suffix, whose function_response is exactly `shown`, whose task contextId is this child, and whose ids are plain. Lines are in order, at most 8, then "(N more charts weren't passed on; …)".
  - The lines are appended after the scrub, so the 6000/12000 caps and link removal never cut them.
  - If GetTask fails, the answer says "(it showed charts that couldn't be passed on; …)".
  - A turn with no chart makes no extra call, so existing behaviour is unchanged.
  - 4 new integration tests (fake kagent GetTask) and 1 unit test. 45 + 10 tests pass, clippy clean.
- **App**:
  - `ChartStep::Loading(ChartRef)` and `ChartStep::Unloadable`, which renders "This chart couldn't be loaded".
  - `chart_view::resolve(ref, children, fetch)` loads only when the conversation is one of `session::child_agents(transcript)`: the coder handoffs' `context_id` from delegate-mcp's result, with their agent.
  - Resolved args go through `model()`, so they are validated (an invalid chart becomes the Fallback). A ref that points to another ref isn't followed.
  - `kagent::chart_args` does a ListTasks of the child with `bearer(agent)`, the person's own sign-in. `find_chart_call` matches by id, the `show_chart` suffix and a `function_call` part, and parses args kept as text.
  - `Session::resolve_charts` runs after each ToolUse and after a history load, in the background, once per (conversation, call). Results are cached process-wide per (conversation, call); failed loads are not cached.
  - `list_tasks` was factored out of `load_history`. Its body limit is now 64 MiB, up from ureq's default of 10 MiB.
  - New tests: ref waits, child resolves, non-child and unknown call give unloadable, resolved args are validated, `find_chart_call`, `child_agents`. 161 pass. New ignored `live_chart_ref` for the lab check. Clippy is clean for the touched files. Clippy errors remain in untouched files (auth.rs, schedules.rs, settings.rs, catchup.rs, github_link.rs), and they were there before this work.
- **Lab**:
  - `coder.yaml`: the coder gets `show_chart` (the `charts` RemoteMCPServer) and instructions to call it itself with all the data and not paste the numbers.
  - `mail.yaml`: ms-broker env `CHARTS_FROM=kagent/assistant,kagent/coder`.
  - `assistant.yaml`: when the work is computed or large, ask the coder to make the chart; show each `chart:` line with only `{"ref":…}`; never retype the numbers.
  - `charts.yaml`, `delegate.yaml` and `vm.sh` tags updated. `probe.yaml` and `charts.yaml` comments updated. ms-broker README row updated.
  - The coder harness (`claude-locked`) has no MCP allow-list, so no harness change or digest bump was needed. The coder called show_chart live without one.

## Refusal check: why the probe

Once the coder joined CHARTS_FROM, the agents that hold the tools-gateway origin were the assistant, the coder and the probe. The probe was on the list only to mirror the assistant for the charts proofs. So I took the probe off CHARTS_FROM rather than give any agent a new grant or call the broker directly.

Calling the broker directly would have needed a non-listed agent's actor token, which only Substrate mints inside a sandbox. It would also have needed a pod that may reach ms-broker :8084, which only the tools gateway pods can.

The probe still lists `show_chart` in its template (the assistant's reach), and Substrate adds its actor token on `/charts/mcp` because grants are per origin. The broker answers `403 kagent/probe may not use show_chart` (`charts_only_listed`). No origin was widened. Adding the coder gave it no new origin either: it already reached the tools gateway.

The checks that needed a listed agent moved:
- `charts_refuses_oversize` now runs from a coder sandbox run.
- `show_chart_not_held` now comes from the tainted chart run. In that run, the broker's allow-agent lines for both the assistant's and the coder's show_chart come after their sessions' tainted lines, and there is no card.

## Deploy

- delegate-mcp:0.8.0 and charts-mcp:0.2.0 were built on the VM from `git archive HEAD` (`IMAGES=… lab/vm.sh images`) and `kind load`ed.
- `kubectl diff` showed only the intended changes: the two image tags, ms-broker's CHARTS_FROM env, the coder template (charts tool) and prompt, and the assistant instructions. probe.yaml showed no diff (comments only).
- Applied; all three rollouts completed. As before, apply printed `httproute … configured` with no spec change.
- The ms-broker restart dropped any in-memory holds, which is expected.

## Live ref result

Before the full run, I ran the same prompt as the check by hand (assistant session `01a27b31-f29c-7c5c-8241-e303d4a03e8b`):
- mail answered, so the session was tainted.
- The coder (`01a27b32-12bb-7803-8035-d6e7384f6b7a`) computed 6 tickers × 52 Fridays and called show_chart itself (charts-mcp: `show_chart type=line points=312`).
- delegate-mcp ran GetTask (200), logged `charts=1`, and the answer ended with `chart: {"conversation":"01a27b32-…","call":"toolu_01LP1tJWryuMR2ZMnjQ8AjUb"}`.
- The assistant called `show_chart {"ref":{…}}`, which answered `shown`, and charts-mcp logged `show_chart ref`.
- `live_chart_ref` printed `CHARTREF … drawn series=6 rows=52 title="Six tickers, 2025" subtitle=Some("rebased to 100 on 3 Jan 2025")` and `CHARTREF-NONCHILD unloadable`.
- The broker logged tainted, then allow-agent, for both the coder and the assistant.

The isolation run repeated this. It used computed data, not Polygon, because of the rate limit.

## Isolation

`MAIL_REQUIRE_LINK=1 lab/isolation.sh`: exit 0. Final line: "all other checks passed, but 6 check(s) wait on a second Botabot person".

```
  ok   charts_only_listed show_chart: refused, not on CHARTS_FROM 403 kagent/probe may not use show_chart
  ok   charts_refuses_oversize Charts: over the cap refused, not cut valid=200 shown; 2001 points=200 invalid: …
  ok   coder_chart_ref    coder's chart shown by reference   ref 01a27b35-…/toolu_01GA47EtzJMZmoKhExeaHLiD drawn by the app: series=6 rows=52; non-child unloadable
  ok   show_chart_not_held tainted: show_chart passes, no card shown at once after the taint (assistant and coder: broker allow-agent), no card
```

## Concerns

1. A *listed* agent in a tainted session is now proven allowed by the assistant and the coder, not the probe. The probe's charts template entry remains and is offered to its model, but every call it makes is refused. That is intended as a negative control, but it differs from "the probe is the assistant's exact mirror".
2. Refs resolve only against the coder handoffs in the same session's transcript (`Step.child`, from delegate-mcp's result). I didn't add meter's `/usage` child links as a second source. A ref whose ask_agent result was lost from the transcript shows "couldn't be loaded".
3. The chart cache is in memory and process-wide. A chart the person loses access to stays drawn until the app restarts.
4. The coder's answer can be longer than the cap by up to 8 short lines, because the chart lines are added after the scrub. The ids are plain characters only.
5. ms-broker's default `CHARTS_FROM` in code still says `kagent/assistant,kagent/probe`. The lab overrides it with env. I didn't rebuild the broker.
6. I didn't rebuild the person's running app or touch it. The binary in target/debug was rebuilt by `cargo test`/`cargo build`, so the next launch picks up ref resolution.

## Fix round 1

Commits: `839b891` (delegate-mcp, ms-broker source), `6f9f05d` (app, lab, isolation, docs), and this report.

- **Important 1 (forged `chart:` lines)**:
  - delegate-mcp 0.8.1: `quote_chart_lines` prefixes `(quoted) ` to any line of the delegate's scrubbed text that starts with `chart:` (any case, after whitespace). It runs on every answer, before delegate-mcp appends its own lines. Unit and integration tests added.
  - App: a ref draws only if delegate-mcp offered it. That means an unquoted `chart: {"conversation","call"}` line at the start of a line in a coder handoff's answer, naming that handoff's own child (`session::offered_charts`). `find_chart_call` also now requires the call's `function_response` to be exactly `shown`. Tests added.
  - New isolation check `chart_ref_forged` (live): in a second turn of the chart conversation, the coder writes a `chart:` line itself, with no tool call, naming the real first-turn chart. It came back `(quoted) chart: …`, and the app's offered refs for the conversation were still only the first turn's.
  - Note: a ref that delegate-mcp legitimately offered earlier in the same conversation stays drawable. The assistant can re-show it, which is the same chart the person already saw. A forge can't add a new one: calls that were never offered were refused or over the cap, and are not drawn.
- **Important 2 (unbounded loads)**: `child_tasks` uses its own ureq agent (`timeout_global` 20 s) and reads at most 10 pages of 100 turns. The session loads each child conversation once for all of its refs and skips one that is already loading; `charts_loading` is now keyed by conversation.
- **Minor 3 (cache and accounts)**: the cache stores the account epoch with each entry and forgets every entry when the account changes. A load that returns under a changed epoch is dropped and asked again as the new account. Test added.
- **Minor 4 (broker default)**: `charts_from` now defaults to `kagent/assistant,kagent/coder`. Updated the taint.rs docs, the README, and the test, which now shows the probe refused and the coder allowed. 106 tests pass. **Not rebuilt**: the lab sets CHARTS_FROM by env, so this takes effect at the next ms-broker build.
- **Deploy**: delegate-mcp:0.8.1 built on the VM from `git archive HEAD`. `kubectl diff` showed only the image change; applied and rolled out.
- **Tests**: app 163 pass; delegate-mcp 11 + 46 pass; ms-broker 106 pass. Clippy is clean for the touched files and crates.
- **Isolation**: `MAIL_REQUIRE_LINK=1 lab/isolation.sh` exits 0. Final line: "all other checks passed, but 6 check(s) wait on a second Botabot person". It includes `chart_ref_forged ok` and `coder_chart_ref ok` (6 series, 52 rows).

## Final fix wave

- **Isolation.md**: the "Charts result … after Task 2b" block is now filled in. Last time it came out empty because ANSI colour codes broke my grep. It now holds the charts rows from a fresh live run against delegate-mcp 0.8.1, including `chart_ref_forged`. That run: `MAIL_REQUIRE_LINK=1 lab/isolation.sh` exit 0, final line "all other checks passed, but 6 check(s) wait on a second Botabot person", no FAIL.
- **charts.yaml**: the comment on the charts-agents policy now says CHARTS_FROM is `kagent/assistant,kagent/coder`, and that the probe's token gets the 403. `kubectl diff` was empty, so nothing was applied.
- **App** (`src/session.rs`):
  - A failed child load is retried once after 3 s (`chart_load_retry`, tested). If it fails a second time, the refs show "couldn't be loaded".
  - Refresh (`reload_history`) clears the failure counts and starts afresh. Reopening a conversation is a new session, so it starts afresh too.
  - A load now resolves only the calls it was started for. A ref that names a child whose load is already in flight waits for it, then gets a load of its own if that load didn't cover it. It is never resolved against a list read before it arrived.
  - App tests: 164 pass. Clippy is clean for the touched files.
- **ms-broker**: Cargo version 0.4.5; the test is renamed to `charts_from_defaults_to_the_assistant_and_coder`. 106 tests pass. Not rebuilt or deployed: the lab still runs the 0.4.4 image with CHARTS_FROM set by env.
- **Parked as asked**: the 400-entry window and the needs_input case.
