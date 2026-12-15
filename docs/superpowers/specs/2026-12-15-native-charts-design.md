# Native charts in conversations

**Status:** short design, for approval. 2026-12-15.

## Intent

The person asked for "mid-caps versus SPY over the last quarter, as a graph". The coder produced the numbers, but Botabot could only show text: nothing lets an agent put a chart on the person's screen. We want answers that include a real, native chart (GPUI, with hover values), drawn in the conversation.

**Goals:** line, area, bar, candlestick and pie charts in a conversation; charts survive restarts (stored in history) and show for old conversations; the assistant can chart data it fetched itself (Polygon) or data a delegated agent handed back.
**Non-goals (for now):** zoom/pan, editing a chart, exporting PNG/CSV, charts in the Info pane, dashboards.
**Anti-goals:** a new way for data to leave the cluster; letting an agent draw arbitrary content (HTML, links, images); a chart that silently misrepresents data (truncated series, wrong units).

## Approaches

- **A. A `show_chart` tool (picked by the person).** The assistant calls one tool with structured chart data; the app draws the call as a chart. Validated by a fixed schema on the server; survives delegation; no new network path; stored in history.
- B. A fenced chart block in answer text — rejected: brittle (models drift from the format) and delegation's length cap can cut it.
- C. Images (matplotlib PNG) — rejected for now: not native or interactive, needs a new way to move files out of sandboxes; overlaps the "coder results to the right" ticket.

## Design

**Tool.** `show_chart` on a new tiny Rust MCP server, `charts-mcp` (`connectors/charts`, distroless, no egress at all, built like the other connectors), routed through the existing `tools` gateway and allowed for the **assistant only** at first. It validates and returns `"shown"`, or a short error the model can act on. It stores nothing and logs only the chart type and point count.

**Schema (v1).**
```
{ "type": "line" | "area" | "bar" | "candlestick" | "pie",
  "title": str (≤80),
  "subtitle": str? (≤120),           // e.g. "rebased to 100 on 1 Oct"
  "x": { "label": str?, "kind": "date" | "category" | "number" },
  "y": { "label": str?, "unit": str? (≤12), "format": "number" | "percent" | "currency"? },
  "series": [ { "name": str (≤40),
                "points": [[x, y], …] }  // candlestick: [[x, open, high, low, close], …]
            ] }
```
Caps: ≤8 series, ≤2,000 points in total, every number finite, dates ISO `YYYY-MM-DD`, strings plain text (control/bidi characters stripped), pie ≤12 slices. Anything over a cap is an error, never silently truncated.

**App.** The transcript recognises a `show_chart` tool step and draws it with `gpui_component::chart` (line/area/bar/candlestick/pie) instead of the usual step row: title, subtitle, legend, axis labels, hover tooltip with the exact value. The app re-validates with the same rules; if invalid it shows "This chart couldn't be drawn" and a collapsed table of the values. Labels are plain text. Step label: "Showing a chart" (Info pane activity uses it too). Works when replaying history.

**Assistant instructions.** When a question asks for a trend, comparison or "graph", fetch the data (Polygon tools, or ask the coder), then call `show_chart` once with the series, and add a one-paragraph written summary of what the chart shows. For "A vs B performance", rebase both series to 100 at the start and say so in the subtitle.

**Taint and gates.** `show_chart` sends nothing outside the cluster, so it is **not** an outbound tool: allowed after mail without a card. The tools gateway allow-list and the llm-guard group for the assistant gain exactly this one tool name.

**Isolation proof.** charts-mcp has no internet or IMDS; only the assistant's actor token reaches it through the tools gateway; an oversized or malformed chart is refused.

## Left to the builder

Colours (theme palette, readable in light and dark), axis tick density, date formatting, exact tooltip layout, chart height (≈240–320 px), whether the tool lives in charts-mcp or as a module of an existing server if that's clearly simpler (it must still have no egress).

## Addendum (2026-12-15): chart references from the coder

**Intent.** Delegated answers are text, capped at 6,000 characters in tainted conversations and passed through the models. Large chart data shouldn't travel that way. kagent already stores every tool call with its full arguments in the conversation's history (owner-only, Postgres), so a chart the coder made can be referenced instead of copied (the person chose this).

**Design.**
- The coder gets `show_chart` (allow-list and CHARTS_FROM gain kagent/coder; no new origin, the coder already reaches the tools gateway). Its instructions: when asked for a chart or chart data, call `show_chart` itself with the full data and say in its answer that it made a chart.
- delegate-mcp, after a child's turn, reads that turn's `show_chart` calls from the child's stored task (artifact parts, `function_call`, name suffix `show_chart`) and appends one structured line per chart to its answer: `chart: {"conversation":"<child ctx>","call":"<call id>"}`. The ids come from kagent, never from the model. At most 8 per answer.
- `show_chart` accepts either a full chart or `{"ref":{"conversation":…,"call":…}}`; the server validates the ref's shape only (ids ≤64, `[A-Za-z0-9_-]`).
- The assistant calls `show_chart` with the ref (instructions: when a delegated answer carries `chart:` lines, show each with its ref, don't retype the numbers).
- The app resolves a ref only when the conversation is one of this conversation's own children (meter's child links, or the read-only child views it already knows), loads it with the person's own token, finds the call by id with the `show_chart` suffix, validates it with chart_spec and draws it. Anything else: "This chart couldn't be loaded". Cached per (conversation, call).
- Tool description adds: x values are drawn evenly spaced; series in one line/area chart should share x values (only shared ones are drawn).

**Isolation.** No agent gains an origin. The "another agent is refused" check must still prove a broker refusal for an agent not on CHARTS_FROM without widening anyone. A ref to someone else's conversation, or a non-child, never draws.
