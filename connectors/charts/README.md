# charts-mcp

A tiny MCP server with one tool, `show_chart`, over StreamableHTTP at `0.0.0.0:8080/mcp`, plus
`GET /healthz` (204). The assistant calls `show_chart` with a chart's data; the server checks it
against the v1 chart schema and answers `shown`, or `invalid: <errors>` naming each field to fix.
The desktop app draws the chart from the tool call's arguments (validating them again with the
same crate), so the chart lives in the conversation's history.

It holds nothing and calls nothing: no upstream, no secrets, no storage. It logs one line per call
with the chart type and point count only (`show_chart type=line points=128`), never a label or a
value; rmcp's own logging is held to errors, and nothing below info is ever written, whatever
`RUST_LOG` says (rmcp logs whole requests at trace).

- `src/lib.rs`: the tool, the logger and the axum app (`/mcp`, `/healthz`).
- `src/main.rs`: startup and graceful shutdown (`connector-core`).
- `../chart-spec`: the chart types, caps and validation, shared with the desktop app. The tool's
  input schema is generated from `chart_spec::Chart` (feature `schema`).

## The chart (schema v1)

    {"type": "line" | "area" | "bar" | "candlestick" | "pie",
     "title": text ≤80, "subtitle": text ≤120 (optional),
     "x": {"kind": "date" | "category" | "number", "label": text ≤40 (optional)},
     "y": {"label": text ≤40, "unit": text ≤12, "format": "number" | "percent" | "currency"} (optional, each field optional),
     "series": [{"name": text ≤40, "points": [[x, y], ...]}]}

- Candlestick points are `[x, open, high, low, close]`; high ≥ open, close; low ≤ open, close.
- Dates are `YYYY-MM-DD` (real calendar days, years 1900–2100). Category labels are at most 40
  characters. Every x in every series is of `x.kind`.
- 1–8 series, at most 2,000 points in total. A pie chart: one series, x.kind `category`, at most
  12 slices, values ≥ 0 adding up to more than 0.
- `format: "percent"` means the value is a fraction: 0.05 is 5%.
- Points are sorted by x for drawing (dates and numbers; categories keep the order given). The same
  x twice in one series is an error.
- Strings are plain text: control characters (C0, DEL, C1), format characters (Cf: bidi
  controls, zero-width characters, U+2060, U+FEFF) and U+2028/U+2029 are removed; a blank
  optional string is dropped. Unknown fields are refused.
- Anything over a cap is refused, never cut short. At most 10 errors are listed, then a count.

## Test

    cargo test -p chart-spec -p charts-mcp

## Build and load (on the lab VM)

The build context is the repo root, because the crate is a workspace member;
`Dockerfile.dockerignore` limits it to the files the build needs (`connectors/core`,
`connectors/chart-spec`, `connectors/charts` and the other members' `Cargo.toml`).

    docker build -f connectors/charts/Dockerfile -t botabot/charts-mcp:0.1.0 . && kind load docker-image --name botabot-lab botabot/charts-mcp:0.1.0
