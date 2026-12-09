# Polygon MCP → Rust port — design

**Date:** 2026-12-09
**Status:** proposed
**Linear:** relates to BOT-12 (Polygon shipped), BOT-2 (connector model — the next phase this seeds)

## Intent and why

The Polygon market-data tool for agents is today a small **Python** MCP server
(`lab/polygon-mcp/`). The connector model we want to build next (BOT-2) has its
**core in Rust**, with thin faces (MCP for agents, HTTP for apps) over that core.
As a first, self-contained step we port Polygon to Rust: one Rust crate that
serves the same MCP tools, behaving identically, deployed in place of the Python
pod. This proves the Rust MCP-server pattern in this cluster and retires the
Python service, so the later connector work starts from a Rust core instead of
straddling two languages.

This is deliberately a **like-for-like port**, not the connector model. We build
the connector abstraction (HTTP face, shared core, identity, dashboard) in the
*next* phase. This step changes the language, nothing else.

## Goals

- A Rust crate `connectors/polygon` that serves the **same five** Polygon tools
  over **StreamableHTTP** at `:8080/mcp`, holding `POLYGON_API_KEY` from its pod
  env and adding it as a `Bearer` header to `api.polygon.io` — exactly as the
  Python server does.
- **Behavioural parity**, proven by `isolation.sh` passing **with no edits**:
  same tool names, same 4-allowed / 1-withheld split at the gateway, same compact
  response shapes, same error behaviour on the known edge cases.
- The gateway wiring (agentgateway backend/policy/HTTPRoute) and the kagent
  `RemoteMCPServer` are **unchanged** — only the Deployment image and the code
  change.
- The Python `lab/polygon-mcp/` is retired **after** the Rust server is proven
  live, so there is never a gap in Polygon availability.

## Non-goals / anti-goals

- **No** HTTP (app-facing) face. That is the connector model, next phase.
- **No** connector abstraction / trait / shared crate yet. One concrete crate.
- **No** new tools, no changed tool schemas, no changed response shapes, no
  changed gateway allow-list. Any behavioural change is a failure of this port.
- **No** change to how the key is supplied (pod env from the existing
  `polygon-api-key` secret) or to the namespace's security posture.

## Constraints

- Rust edition 2024, `rust-version = 1.95` (matches the workspace).
- Served at `0.0.0.0:8080`, MCP path `/mcp`, transport StreamableHTTP — the
  Service and gateway already target this.
- Runs under the existing pod security context: non-root (65532),
  `readOnlyRootFilesystem: true`, all caps dropped, `/tmp` the only writable
  mount. A static Rust binary suits this well.
- The API key is read from env, `.strip()`-equivalent trimmed (a secret file read
  keeps a trailing newline that makes the header value illegal — the Python code
  documents this; preserve it).
- MCP library: **`rmcp`** (official Rust SDK), server-side StreamableHTTP via
  `StreamableHttpService` + `LocalSessionManager` (feature
  `transport-streamable-http-server`).

## The five tools (exact surface to preserve)

Tool input schemas must match what agents send today (the Python function
signatures), not the internal REST params:

| Tool | Inputs | Gateway |
| --- | --- | --- |
| `polygon_daily_bars` | `ticker`, `from_date`, `to_date` (YYYY-MM-DD) | allowed |
| `polygon_previous_close` | `ticker` | allowed |
| `polygon_ticker_details` | `ticker` | allowed |
| `polygon_ticker_news` | `ticker`, `limit` (default 5) | allowed |
| `polygon_market_status` | (none) | **withheld** — server offers it, gateway denies, proving the gateway refuses a tool the server exposes |

Response shapes and the REST mapping are specified by the current `polygon.py`
(`build_request` / `shape_response`); the Rust core reproduces them field-for-field.

Edge cases that must behave identically (they have Python tests to port):
- Unknown/typo ticker on `polygon_previous_close` → HTTP 200 with empty results →
  `{"error": "no data for <ticker>"}`, **not** an index panic.
- `polygon_daily_bars` with empty or short results, or a row missing a field →
  shape leniently (`None`/absent), never index hard.
- Any non-200 from Polygon → `{"error": "polygon returned <status>: <msg>"}`.

## Approaches considered

1. **A module inside `botabot-server`.** Rejected: that crate is the OIDC
   sign-in / session server — a different concern. Folding market data into it
   couples unrelated services and muddies both.
2. **Hand-roll the MCP StreamableHTTP protocol over axum.** We understand the
   protocol (the isolation probes speak it by hand), so it's feasible — but
   `rmcp` exists and is the official SDK, so hand-rolling is avoidable risk and
   maintenance. Rejected.
3. **Chosen: a new `connectors/polygon` workspace crate** — pure core in
   `lib.rs` (the `polygon.py` equivalent, unit-tested), `rmcp` StreamableHTTP
   face in `main.rs` (the `server.py` equivalent). The `connectors/` directory is
   where the BOT-2 connector model will live, so this seeds it without building
   the abstraction. (`lab/polygon-mcp-rs` beside the Python one was the
   alternative home; `connectors/polygon` chosen for the forward-looking layout.)

## What's decided

- Crate: `connectors/polygon`, a new workspace member. Core/`lib.rs` separated
  from face/`main.rs`, mirroring the Python split so the core lifts into a
  connector later untouched.
- `rmcp` for the MCP face.
- TDD on the core: port `test_polygon.py`'s cases to Rust unit tests **first**,
  including the edge cases above.
- New multi-stage Dockerfile producing a static binary; bump the image tag; the
  Deployment's image ref is the only manifest line that changes.
- Retire `lab/polygon-mcp/` (Python) once the Rust server is green live and
  `isolation.sh` passes unchanged.

## Left to the builder

- Exact `rmcp` API for registering tools and serving StreamableHTTP at the given
  host/port/path (follow the `counter_streamable_http.rs` example for the
  crate's pinned version), and whether rmcp needs the transport-security /
  host-rebinding opt-out the Python server sets (`allowed_hosts=["*"]`); in
  cluster the gateway + Substrate egress are the real controls.
- Rust HTTP client choice for the Polygon calls (`reqwest` is already in the
  workspace; `ureq` is in the desktop crate — builder picks, `reqwest` likely
  since the server is async/tokio).
- The Dockerfile base and build details (musl static vs distroless) consistent
  with `readOnlyRootFilesystem`.
- Idiomatic Rust types for the tool inputs and the shaped responses; the shapes
  are fixed by the table above and `polygon.py`, the types are the builder's.
