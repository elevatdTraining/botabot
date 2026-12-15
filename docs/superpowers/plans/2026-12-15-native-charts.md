# Native Charts Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The assistant can put a native, hoverable chart in a conversation by calling one `show_chart` tool.

**Architecture:** A shared `chart-spec` crate (types + validation) used by a tiny no-egress Rust MCP server (`charts-mcp`) and by the desktop app, which draws `show_chart` tool steps with `gpui_component::chart`. Wired through the existing `tools` gateway for the assistant only.

**Tech Stack:** Rust 2024, serde, rmcp + axum (as connectors/polygon), gpui-pre 0.3.16 + gpui-component 0.13.0 charts, kagent/agentgateway lab.

**Spec:** docs/superpowers/specs/2026-12-15-native-charts-design.md

## Global Constraints

- Schema v1 exactly as the spec: types line/area/bar/candlestick/pie; title ≤80, subtitle ≤120, series name ≤40, unit ≤12; ≤8 series; ≤2,000 points total; pie ≤12 slices; numbers finite; dates `YYYY-MM-DD`; strings plain text (control and bidi characters stripped).
- Over any cap → error, never silent truncation.
- charts-mcp: no egress at all (not even DNS beyond cluster), no IMDS, stores nothing, logs only chart type + point count; distroless; reachable only through the `tools` gateway with the assistant's actor token.
- `show_chart` is not an outbound tool: never held after mail.
- App: labels plain text; invalid chart → "This chart couldn't be drawn" + collapsed table; step label "Showing a chart"; works on history replay.
- Repo rules: cargo/git via `nix develop --command sh -c '…'`; app builds `--features runtime-shaders`; commits end `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`; images built on the VM from `git archive`, never `lab/out` in a context; never print tokens.

## Review Focus

1. A series with one point, or all-equal values → chart draws (no divide-by-zero in scaling), tooltip still works.
2. Dates out of order or duplicated → sorted for drawing or refused with a clear error (pick one, test it).
3. Negative values on bar/area and percent formatting of 0.05 vs 5 → `format: "percent"` means the value is a fraction (0.05 = 5%); documented in the tool description.
4. A `show_chart` step from history whose arguments were cut or malformed → fallback text, no panic.
5. Mixed x kinds across series (dates in one, categories in another) → validation error.

---

### Task 1: `chart-spec` crate and `charts-mcp` server

**Files:** Create `connectors/chart-spec/{Cargo.toml,src/lib.rs}`, `connectors/charts/{Cargo.toml,Dockerfile,Dockerfile.dockerignore,README.md,src/main.rs,src/lib.rs}`; modify root `Cargo.toml` workspace members.

**Interfaces — Produces:** `chart_spec::{Chart, ChartType, Axis, XKind, YFormat, Series, Point, validate(&serde_json::Value) -> Result<Chart, Vec<String>>, MAX_SERIES, MAX_POINTS}`; `chart_spec::sanitize(&str) -> String`. charts-mcp: MCP tool `show_chart` (input schema generated from `Chart`), returns text `"shown"` or `"invalid: <errors>"`; `/healthz`.

- [ ] Tests first in chart-spec: every cap (exactly at limit OK, one over → error naming the field), each Review Focus case 1–3 and 5, candlestick tuple length, pie slice cap, sanitize strips C0/C1/bidi.
- [ ] Implement chart-spec (serde only, no gpui).
- [ ] charts-mcp following connectors/polygon's structure (rmcp + axum), tool description tells the model the schema, the caps and "percent = fraction".
- [ ] Tests: MCP call with valid/invalid input; log line has no labels or values.
- [ ] `cargo test -p chart-spec -p charts-mcp`, clippy clean; commit.

### Task 2: Lab wiring and isolation

**Files:** Create `lab/cluster/charts.yaml`; modify `lab/cluster/egress.py` (+regenerate `egress.yaml`), the `tools` gateway config where polygon/exa are routed (follow `polygon.yaml`), `lab/llm-guard` assistant group tool list, `lab/cluster/assistant.yaml` (tool + instructions per spec), `lab/isolation.sh`, `docs/wiki/Isolation.md`.

**Interfaces — Consumes:** Task 1 image `botabot/charts-mcp:0.1.0`.

- [ ] Build on the VM from `git archive HEAD`, apply, `kubectl diff` shows only intended changes.
- [ ] Isolation checks: `charts_no_egress` (internet, IMDS, kagent all blocked from a charts-labelled pod), `charts_only_assistant` (another agent's actor token refused), `charts_refuses_oversize`, `show_chart_not_held` (after mail taint, show_chart passes without a card).
- [ ] Live: ask the assistant "chart MDY vs SPY over the last quarter, rebased to 100" through the kagent gateway; confirm a `show_chart` call with 2 series in the session history.
- [ ] `MAIL_REQUIRE_LINK=1 lab/isolation.sh` passes (second-person waits expected); commit.

### Task 3: App chart rendering

**Files:** Create `src/chart_view.rs`; modify `src/session.rs` (`tool_label`: `show_chart` → "Showing a chart"), `src/fleet.rs` (transcript step rendering), app `Cargo.toml` (+chart-spec path dep).

**Interfaces — Consumes:** `chart_spec::validate`, `Chart`.

- [ ] Tests first: a `show_chart` step (live and from `load_history`) maps to a chart model; invalid/cut args → fallback; Review Focus 1 and 4; percent/currency formatting of tooltip values; rebased subtitle shown.
- [ ] Draw with `gpui_component::chart` (LineChart/AreaChart/BarChart/CandlestickChart/PieChart): title, subtitle, legend, axis labels, hover tooltip with exact value; height ~280 px; theme palette in light and dark.
- [ ] Fallback: "This chart couldn't be drawn" + collapsed table of values.
- [ ] `cargo test --features runtime-shaders -p botabot`, no new clippy/build warnings; ignored live test against `BOTABOT_LIVE_KAGENT` that loads the Task 2 conversation and builds a chart model; commit.

### Task 4: Docs

**Files:** `README.md` (features), `docs/wiki/Architecture.md` (+charts-mcp; regenerate PDF as before, /Title "Architecture"), `connectors/charts/README.md`.

- [ ] Update; commit.

### Task 2b: Chart references from the coder

**Files:** `connectors/chart-spec` (ref variant + id validation), `connectors/charts` (tool accepts ref; description per spec addendum), `connectors/delegate` (append `chart:` lines from the child's stored show_chart calls), `lab/cluster/coder.yaml` + coder harness allow-list + `charts.yaml` CHARTS_FROM, `lab/cluster/assistant.yaml` instructions, `src/chart_view.rs` + `src/backend/kagent.rs` (resolve refs), `lab/isolation.sh`, `docs/wiki/Isolation.md`.

- [ ] Tests first: ref shape validation; delegate-mcp extracts only this turn's show_chart calls (name suffix, function_call part), caps 8, ids from kagent; app resolves a child ref, refuses a non-child or unknown call ("This chart couldn't be loaded"), validates resolved args.
- [ ] Bump images (charts-mcp 0.2.0, delegate-mcp 0.8.0, harness digests as needed); build on the VM from `git archive HEAD`; `kubectl diff` first.
- [ ] Isolation: `coder_chart_ref` (live: ask the assistant to have the coder chart 6 tickers over a year rebased to 100; the assistant's show_chart carries a ref; the ref resolves to a valid chart in the coder's history); refusal check still a broker 403 for a non-listed agent with no widened origins; existing checks pass.
- [ ] `MAIL_REQUIRE_LINK=1 lab/isolation.sh` passes; commit.
