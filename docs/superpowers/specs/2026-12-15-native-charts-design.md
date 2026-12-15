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
