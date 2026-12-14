# Polygon MCP Rust Port Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the Python Polygon MCP server (`lab/polygon-mcp/`) with a Rust crate `connectors/polygon` that serves the same five tools, returns the same results, and passes `lab/isolation.sh` with no edits. Only the Deployment's image changes.

**Architecture:** A new workspace crate, package `polygon-mcp`. `src/lib.rs` is the pure core, the `polygon.py` equivalent: it builds requests and shapes responses, makes no network calls and does not use rmcp. `src/main.rs` and `src/face.rs` form the binary, the `server.py` equivalent: an `rmcp` StreamableHTTP service on axum at `0.0.0.0:8080/mcp` that calls `api.polygon.io` with `reqwest` and sends the trimmed key as `Authorization: Bearer`. Parity is proved twice before the swap. A recorded harness runs the same MCP calls against the Python image and the Rust image, both pointed at the same stub Polygon, and the outputs must diff clean. Then `lab/isolation.sh` must pass live.

**Tech Stack:** Rust edition 2024 / `rust-version = 1.95`. `rmcp =3.13.0` with features `server`, `macros`, `transport-streamable-http-server` and no defaults, which leaves out chrono (RUSTSEC-2026-0543 per rmcp's README). Also `axum 0.8`, `reqwest 0.13` (`json`, `rustls`, `query`, no defaults; `server/` uses the first two, and 0.13 puts `RequestBuilder::query` behind the `query` feature), `tokio 1`, `tokio-util 0.7` (for the `CancellationToken` that ends open SSE streams on shutdown), `serde`/`serde_json 1`, `time 0.3` for the ms→date conversion, `anyhow`, `log`/`env_logger`. Docker builds use `rust:1.95-slim-bookworm` and then `gcr.io/distroless/cc-debian12:nonroot`. Images are built on the amd64 VM and loaded with `kind load`.

**Spec:** `docs/superpowers/specs/2026-12-09-polygon-rust-port-design.md`

## Global Constraints

- Like-for-like port. The same five tool names, input schemas and descriptions. The same compact response shapes and key order. The same error strings. **No** HTTP face, no connector trait, no new tools, and no changes to the gateway allow-list, the kagent `RemoteMCPServer`, the Secret or the namespace security posture.
- `lab/isolation.sh` must pass **with no edits**. Do not touch that file.
- The crate is `connectors/polygon`, package/binary `polygon-mcp`, a member of the root workspace (`members = [".", "server", "connectors/polygon"]`). Edition 2024, `rust-version = "1.95"`.
- Serve at `0.0.0.0:8080`, path `/mcp`, StreamableHTTP. Keep stateful sessions (`mcp-session-id`), because the probe and the gateway use them.
- Read `POLYGON_API_KEY` from env and trim it before building the header, since a Secret file keeps a trailing newline. If it is missing, use an empty key: start anyway, and every call then returns Polygon's 401 as an error. Read `POLYGON_BASE_URL` from env, default `https://api.polygon.io`, as `server.py` does.
- The key goes only in the `Authorization: Bearer` header, never in the URL or query.
- Polygon HTTP timeout is 15 s. If the request fails, return `{"error": "could not reach polygon: <reqwest error>"}`.
- Tool results that are errors are ordinary successful tool results carrying `{"error": …}`. They are not MCP `isError` and not JSON-RPC errors, which matches Python. The one known divergence: bad or missing arguments (for example no `ticker`) fail in rmcp's `Parameters<T>` extractor as a JSON-RPC `-32602`, where Python gives an `isError: true` result. Both fail the call, the parity probe's `missing_arg` accepts either, and no tool body runs; do not add workarounds that weaken the input schema to close it.
- Pod constraints are unchanged: uid 65532, `readOnlyRootFilesystem`, all caps dropped, `/tmp` the only writable path, limit 256Mi.
- Version pins: `rmcp = "=3.13.0"` is exact because its API moves fast between minors. The others use caret pins, as `server/Cargo.toml` does, and `Cargo.lock` fixes them. Docker builds use `--locked`.
- Image tag `botabot/polygon-mcp:0.2`. The Python `0.1` image stays on the VM as the rollback until Task 6.
- The lab is reached over Tailscale: `ssh botabot@botabot-lab`, working dir `~/botabot-lab`. Files reach the VM with `tar … | ssh … tar x`, and the VM has no git checkout. Never print `lab/out/polygon.env`, and never let it into a Docker build context.
- If the local `git` is unavailable when a Commit step comes up, leave the files in the working tree, note the step as pending, and carry on. Do not try to repair git as part of this plan.

## Review Focus

- **The gateway's `Host` header is not loopback.** rmcp 3.13's `StreamableHttpServerConfig::default()` only allows `localhost`/`127.0.0.1`/`::1`, so every call from agentgateway (`Host: polygon-mcp.polygon.svc.cluster.local:8080`) would be refused. The expected behaviour is that any Host is accepted, as Python's `allowed_hosts=["*"]` does. Task 3 covers this with `accepts_cluster_host_header`.
- **A POST's SSE response must end after the reply.** The probe uses `curl -m 8` and the gateway waits for the response. A stream that stays open would look like a hang, or would time out with no data. Task 3 covers this with `post_responses_complete`, which reads each body fully under a 5 s client timeout.
- **Agents send `limit` as `"3"` or `3.0`.** pydantic's lax mode accepted both, and strict serde would reject them. The schema must still say `integer` with default 5. Task 3 covers this with `news_limit_is_lenient` and Task 2 with the `TickerNewsArgs` deserialize tests.
- **Non-JSON error bodies from Polygon or a proxy.** An HTML 502, for example, must give `{"error":"polygon returned 502: <first 200 chars>"}`. The cut must not split a multibyte character, which Rust's byte slicing would panic on. Task 2 covers this with `parse_body_*`.
- **SIGTERM as PID 1.** Without a handler the pod takes the full 30 s grace period on every rollout or delete, where Python's uvicorn exits at once. A handler alone is not enough: `axum::serve(..).with_graceful_shutdown` waits for every open connection, and an SSE stream (a GET stream the gateway holds, or a POST stream with 15 s keep-alives) never finishes by itself. The shutdown future must also cancel the `CancellationToken` set on `StreamableHttpServerConfig`, which ends rmcp's streams. Task 4 checks that `docker stop` takes less than 3 s with an SSE stream held open.

---

### Task 1: Parity harness and Python goldens

**Files:**
- Create: `connectors/polygon/parity/stub_polygon.py`: a stdlib-only fake of `api.polygon.io`.
- Create: `connectors/polygon/parity/probe.sh`: drives one server image through MCP and prints normalized JSON.
- Create: `connectors/polygon/parity/run.sh <image>`: sets up a docker network, the stub, the server and the probe, then tears them down.
- Create: `connectors/polygon/parity/python.json`: the golden output, captured from `botabot/polygon-mcp:0.1`.

**Interfaces:**
- Produces: `parity/run.sh <image> > out.json`. Task 4 runs it on `:0.2` and diffs the result against `python.json`. `python.json` also tells Task 3 whether Python emits `structuredContent`/`outputSchema` and how it formats the text block.

- [ ] **Step 0: Preflight. Nothing changes until this passes.**
  - The lab is up: `ssh botabot@botabot-lab 'kubectl -n polygon get deploy polygon-mcp -o jsonpath="{.spec.template.spec.containers[0].image} {.status.readyReplicas}"'` prints `botabot/polygon-mcp:0.1 1`.
  - The Python image is still in the VM's Docker (Task 1 and the rollback need it): `ssh botabot@botabot-lab 'docker image inspect botabot/polygon-mcp:0.1 --format "{{.Id}}"'`. If it is gone, rebuild it from `lab/polygon-mcp` with the line in `polygon.yaml`'s head comment before going on.
  - The VM has the harness tools: `ssh botabot@botabot-lab 'command -v docker jq curl'` lists all three.
  - Baseline: `lab/isolation.sh` prints `all checks passed` **before** any change, so a later failure can be pinned on the swap. If it already fails, stop and fix that first; it is not part of this plan.
  - Record the script's hash for Task 5: `shasum -a 256 lab/isolation.sh > <scratchpad>/isolation.sha256` (git may be unavailable, so this is the "unedited" proof).

- [ ] **Step 1: Write `stub_polygon.py`** (port 9000, `http.server`). Every request must carry `Authorization: Bearer parity-key`, or it gets 401 `{"status":"ERROR","error":"bad key"}`. Routes:

| Path | Response |
|---|---|
| `/v2/aggs/ticker/AAPL/prev` (query must be `adjusted=true`, else 400 `{"error":"bad query"}`) | 200 `{"ticker":"AAPL","status":"OK","results":[{"T":"AAPL","t":1796688000000,"o":350.63,"h":354.7,"l":348.16,"c":354.05,"v":38083153.0}]}` |
| `/v2/aggs/ticker/APPL/prev` | 200 `{"ticker":"APPL","status":"OK","resultsCount":0,"results":[]}` |
| `/v2/aggs/ticker/RATE/prev` | 429 `{"status":"ERROR","error":"exceeded the request limit"}` |
| `/v2/aggs/ticker/HTML/prev` | 502 `text/html` body `<html>bad gateway</html>` |
| `/v2/aggs/ticker/AAPL/range/1/day/2026-12-01/2026-12-05` (query must be `adjusted=true&sort=asc`, else 400 `{"error":"bad query"}`) | 200 results `[{"t":1796083200000,"o":1,"h":2,"l":0.5,"c":1.5,"v":100},{"t":1796169600000}]` |
| `/v3/reference/tickers/AAPL` | 200 results with `ticker,name:"Apple Inc.",market,primary_exchange,currency_name,description:"Café ünïcode",homepage_url,total_employees:161000` |
| `/v2/reference/news` (query must have `ticker=AAPL` and an integer `limit`, else 400 `{"error":"bad query"}`) | 200 with `min(limit,10)` items, so the default of 5 is visible in the output `{"title":"Apple — up <i>","article_url":"https://n/<i>","published_utc":"2026-12-0<i>T00:00:00Z","publisher":{"name":"Wire"}}`. Item 2 has `"publisher":null`. |
| `/v1/marketstatus/now` | 200 `{"market":"closed","serverTime":"2026-12-14T10:00:00-05:00"}` |
| anything else | 404 `{"status":"NOT_FOUND","message":"no route"}` |

- [ ] **Step 2: Write `probe.sh <url>`.** It uses the same `initialize` (protocol `2025-06-18`), `mcp-session-id`, `notifications/initialized` and `sed -n 's/^data: //p;/^{/p' | tail -1` sequence as `lab/isolation.sh`'s `polygon_tools`, and sends `-H 'Host: polygon-mcp.polygon.svc.cluster.local:8080'` on every request. It prints one JSON object with these keys:
  - `tools`: `[.result.tools[] | {name, description, input: (.inputSchema | {type, required: ((.required // []) | sort), properties: ((.properties // {}) | map_values({type, default}))}), output: (.outputSchema | if . == null then null else {type} end)}] | sort_by(.name)`
  - One entry per call, each normalized as `{isError: .result.isError, structured: .result.structuredContent, value: (.result.content[0].text | fromjson? // .)}`. The calls are: `prev_aapl` `{"ticker":"AAPL"}`, `prev_typo` `APPL`, `prev_429` `RATE`, `prev_html` `HTML`, `bars` `{"ticker":"AAPL","from_date":"2026-12-01","to_date":"2026-12-05"}`, `details` `AAPL`, `news_2` `{"ticker":"AAPL","limit":2}`, `news_default` `{"ticker":"AAPL"}`, `news_str` `{"ticker":"AAPL","limit":"3"}`, `market_status` `{}`.
  - `prev_aapl_raw`: the exact `.result.content[0].text` string of `prev_aapl`. This pins the pretty-print format.
  - `missing_arg`: calls `polygon_previous_close` with `{}` and reduces the result to `{failed: (.error != null or .result.isError == true)}`. The error text is allowed to differ, but the call must fail.

- [ ] **Step 3: Write `run.sh <image>`.** It creates `docker network create polygon-parity`. It runs `python:3.12-slim python /p/stub_polygon.py` as `--name stub --network polygon-parity` with the parity dir mounted read-only. It runs `<image>` with `--network polygon-parity --read-only --tmpfs /tmp --user 65532 -e POLYGON_BASE_URL=http://stub:9000 -e POLYGON_API_KEY=$'parity-key\n' -p 127.0.0.1:18080:8080`. It waits until `:18080` accepts connections, runs `probe.sh http://127.0.0.1:18080/mcp`, and removes everything through a `trap`.

- [ ] **Step 4: Capture the golden on the VM.**
  Run: `tar czf - connectors/polygon/parity | ssh botabot@botabot-lab 'mkdir -p botabot-lab && tar xzf - -C botabot-lab' && ssh botabot@botabot-lab 'cd botabot-lab && connectors/polygon/parity/run.sh botabot/polygon-mcp:0.1' > connectors/polygon/parity/python.json`
  Expected: valid JSON (`jq . connectors/polygon/parity/python.json`). It must show five tools, `prev_aapl.value.close == 354.05`, `prev_typo.value.error == "no data for APPL"`, `prev_429.value.error == "polygon returned 429: exceeded the request limit"`, `prev_html.value.error == "polygon returned 502: <html>bad gateway</html>"`, `news_2` with 2 items, `news_default` with 5, `news_str` with 3, and `missing_arg.failed == true`. If the Python image cannot reach the stub (for example 401 everywhere), fix the stub or `run.sh`, never the Python server.

- [ ] **Step 5: Commit.**
```bash
git add connectors/polygon/parity
git commit -m "Polygon parity harness and goldens from the Python server"
```

---

### Task 2: Crate and pure core (`lib.rs`)

**Files:**
- Modify: `Cargo.toml` (root): `members = [".", "server", "connectors/polygon"]`
- Create: `connectors/polygon/Cargo.toml`, `connectors/polygon/src/lib.rs`, `connectors/polygon/src/main.rs` (for now `fn main() {}`, so the package builds)
- Modify: `Cargo.lock` (cargo regenerates it)

**Interfaces:**
- Produces (in `polygon_mcp::`):
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum Tool { DailyBars, PreviousClose, TickerDetails, TickerNews, MarketStatus }`, with `pub fn name(self) -> &'static str` returning `"polygon_daily_bars"` and so on.
  - `pub enum ToolCall { DailyBars { ticker: String, from: String, to: String }, PreviousClose { ticker: String }, TickerDetails { ticker: String }, TickerNews { ticker: String, limit: i64 }, MarketStatus }`, with `pub fn tool(&self) -> Tool`.
  - `pub struct PolygonRequest { pub method: &'static str, pub url: String, pub query: Vec<(&'static str, String)> }`
  - `pub fn auth_header(key: &str) -> (&'static str, String)` returns `("Authorization", "Bearer <trimmed>")`.
  - `pub fn build_request(call: &ToolCall, base_url: &str) -> PolygonRequest`
  - `pub fn parse_body(text: &str) -> serde_json::Value`: the parsed JSON, or `{"error": <first 200 chars>}`, matching Python's `r.text[:200]`.
  - `pub fn shape_response(tool: Tool, status: u16, body: &Value) -> Shaped`
  - `#[derive(Serialize, Debug)] #[serde(untagged)] pub enum Shaped`. Its variants serialize as structs whose fields are declared in `polygon.py`'s key order. Each field is a `serde_json::Value` (null when absent), so the source's number types pass through: `38083153.0` stays a float and `100` stays an int.
  - Input arg structs for the face, each `Deserialize + rmcp::schemars::JsonSchema`: `DailyBarsArgs { ticker, from_date, to_date }`, `TickerArgs { ticker }`, and `TickerNewsArgs { ticker, limit }`. In `TickerNewsArgs`, `limit` defaults to 5, has `#[schemars(with = "i64")]`, and has a lenient deserializer that accepts an int, an integral float, or a numeric string. Use `rmcp::schemars` (the re-export) rather than a separate `schemars` dependency.

- [ ] **Step 1: Write `connectors/polygon/Cargo.toml`.** Package `polygon-mcp`, edition 2024, rust-version 1.95, license Apache-2.0. Dependencies: `rmcp = { version = "=3.13.0", default-features = false, features = ["server", "macros", "transport-streamable-http-server"] }`, `axum = "0.8"`, `reqwest = { version = "0.13", default-features = false, features = ["json", "rustls", "query"] }` (without `query`, `RequestBuilder::query` does not exist in 0.13), `tokio = { version = "1", features = ["macros", "rt-multi-thread", "net", "signal", "time"] }`, `tokio-util = "0.7"`, `serde = { version = "1", features = ["derive"] }`, `serde_json = "1"`, `time = "0.3"`, `anyhow = "1"`, `log = "0.4"`, `env_logger = "0.11"`. Add the member to the root `Cargo.toml`.

- [ ] **Step 2: Write the failing tests** in `lib.rs` `#[cfg(test)] mod tests`. They port all 11 cases from `test_polygon.py` and add the leniency and fidelity cases. Compare with `serde_json::to_value(shape_response(..)).unwrap() == json!(..)`.
```rust
const BASE: &str = "https://api.polygon.io";
#[test] fn auth_header_strips_key() {
    assert_eq!(auth_header("abc123\n"), ("Authorization", "Bearer abc123".into()));
    assert_eq!(auth_header("  k "), ("Authorization", "Bearer k".into()));
}
#[test] fn daily_bars_url() {  // GET, url == BASE/v2/aggs/ticker/AAPL/range/1/day/2026-06-01/2026-06-30,
    // query == [("adjusted","true"),("sort","asc")], and no query key equals "apikey" ignoring case
}
#[test] fn daily_bars_shape()            // results [{"t":0,"o":1,"h":2,"l":0.5,"c":1.5,"v":100}] → {"bars":[{"date":"1970-01-01","open":1,"high":2,"low":0.5,"close":1.5,"volume":100}]}
#[test] fn previous_close_shape()        // test_polygon.py's body → {"ticker":"AAPL","date":"1970-01-01","open":10,"high":13,"low":9,"close":12,"volume":1000}
#[test] fn ticker_details_shape()        // test_polygon.py's body → the 8-key compact shape (exchange, currency, homepage, employees renamed)
#[test] fn ticker_news_url_and_shape()   // url BASE/v2/reference/news, query [("ticker","AAPL"),("limit","3")]; shape → {"news":[{"title","url","published","publisher":"Wire"}]}
#[test] fn previous_close_empty_results_is_readable_error()   // == {"error":"no data for APPL"}; no "date" key
#[test] fn previous_close_missing_results_key_is_readable_error() // {"ticker":"X","status":"OK"} → {"error":"no data for X"}
#[test] fn daily_bars_empty_results_is_empty_not_crash()      // == {"bars":[]}
#[test] fn daily_bars_row_missing_keys_does_not_crash()       // [{"t":0}] → date "1970-01-01", close null
#[test] fn error_is_surfaced()           // 429 {"error":"exceeded the request limit"} → {"error":"polygon returned 429: exceeded the request limit"}
// additions
#[test] fn error_message_falls_through_falsy_fields() // 500 {"error":"","message":"boom"} → "polygon returned 500: boom"; 500 {} → "polygon returned 500: unknown error"; 403 {"status":"NOT_AUTHORIZED"} → "...403: NOT_AUTHORIZED"
#[test] fn previous_close_ticker_falls_back_to_row_t() // body ticker "" and row T "MSFT" → ticker "MSFT"; empty results and no ticker → "no data for that ticker"
#[test] fn null_results_and_null_publisher_are_lenient() // bars results:null → {"bars":[]}; news publisher:null → publisher null; details without results → all 8 keys null
#[test] fn market_status_shape()          // {"market":"open","serverTime":"T"} → {"market":"open","server_time":"T"}
#[test] fn date_uses_utc_and_floors_float_ms() // t=1796688000000 → "2026-12-08"; t=86399999.9 → "1970-01-01"; t="x" → null
#[test] fn shapes_keep_python_key_order_and_number_types() {
    let s = serde_json::to_string(&shape_response(Tool::PreviousClose, 200, &json!({"ticker":"AAPL","results":[{"t":0,"o":1,"h":1,"l":1,"c":1,"v":38083153.0}]}))).unwrap();
    assert!(s.starts_with(r#"{"ticker":"AAPL","date":"1970-01-01","open":1,"high":1,"low":1,"close":1,"volume":38083153.0"#));
}
#[test] fn parse_body_falls_back_to_error_text() // "<html>bad gateway</html>" → {"error":"<html>bad gateway</html>"}; "{\"a\":1}" → {"a":1}
#[test] fn parse_body_truncates_on_char_boundary() // "é".repeat(300) → error is exactly 200 chars and does not panic
#[test] fn news_limit_accepts_int_float_and_string() // from_value::<TickerNewsArgs> for {"ticker":"A"} → 5; {"limit":3} → 3; {"limit":3.0} → 3; {"limit":"3"} → 3; {"limit":"x"} and {"limit":3.5} → Err
#[test] fn news_limit_schema_is_integer_default_5() // schema_for!(TickerNewsArgs): properties.limit.type == "integer", default == 5; required == ["ticker"]
```

- [ ] **Step 3: Run the tests to verify they fail.**
  Run: `cargo test -p polygon-mcp --lib`
  Expected: compile errors for the missing items (FAIL).

- [ ] **Step 4: Implement `lib.rs`** with the Interfaces above, following `polygon.py` line for line.
  - Python's `x or y` becomes a `truthy(&Value) -> bool` helper: null, `""`, `0`, `false`, `[]` and `{}` are falsy.
  - `results` that is not an array (or, for details, not an object) counts as empty.
  - A non-string error `msg` is formatted with `Value::to_string()`.
  - Dates use `floor(ms / 1000)` and then `time::OffsetDateTime::from_unix_timestamp(..).date()`, formatted as `%04d-%02d-%02d`. A non-number or out-of-range value gives null.
  - URLs interpolate the ticker unescaped, as Python does. `reqwest` percent-encodes spaces and the like, as httpx does.

- [ ] **Step 5: Run the tests to verify they pass.**
  Run: `cargo test -p polygon-mcp --lib && cargo clippy -p polygon-mcp --all-targets -- -D warnings`
  Expected: all 21 tests pass, with no clippy warnings.

- [ ] **Step 6: Commit.**
```bash
git add Cargo.toml Cargo.lock connectors/polygon/Cargo.toml connectors/polygon/src
git commit -m "polygon-mcp: Rust core ported from polygon.py with its tests"
```

---

### Task 3: MCP face (rmcp StreamableHTTP)

**Files:**
- Create: `connectors/polygon/src/face.rs` (the binary's module: the rmcp handler, the Polygon HTTP call and the router)
- Modify: `connectors/polygon/src/main.rs` (env, bind, serve, shutdown)

**Interfaces:**
- Consumes: everything from Task 2. From `parity/python.json` it takes the text format (`prev_aapl_raw`) and whether `structured` and `output` are null.
- Produces:
  - `#[derive(Clone)] pub struct Polygon`, holding a `reqwest::Client` with a 15 s timeout, `base_url: String` and `key: String`. No `tool_router` field: in rmcp 3.13 `#[tool_router]` generates an associated `fn tool_router()` and `#[tool_handler]` defaults to `router = Self::tool_router()`, so a field would never be read and `clippy -D warnings` would fail on dead code. Constructor: `pub fn new(base_url: String, key: &str) -> Polygon`.
  - `async fn call(&self, call: ToolCall) -> CallToolResult`
  - `pub fn router(polygon: Polygon, shutdown: tokio_util::sync::CancellationToken) -> axum::Router`, which serves `/mcp`. Cancelling `shutdown` ends every open rmcp SSE stream.

- [ ] **Step 1: Write the failing tests** in `face.rs` `#[cfg(test)] mod tests`.
  - Spawn a stub Polygon (an axum router on `127.0.0.1:0`) that records the `Authorization` header and the query string of each request and serves canned bodies for `/v2/aggs/ticker/AAPL/prev`, `/v2/aggs/ticker/RATE/prev` (429) and `/v2/reference/news`.
  - Spawn `router(Polygon::new(stub_url, "parity-key\n"), CancellationToken::new())` on `127.0.0.1:0`.
  - Add a helper `mcp(client, url, sid, body) -> (StatusCode, HeaderMap, Value)`. It sends `content-type: application/json`, `accept: application/json, text/event-stream` and `Host: polygon-mcp.polygon.svc.cluster.local:8080`, then takes the last `data: `/`{` line, as the probe does.

  Tests:
  - `accepts_cluster_host_header`: `initialize` (protocol `2025-06-18`) returns 200 with an `mcp-session-id` header.
  - `post_responses_complete`: with a `reqwest::Client` built with `.timeout(5s)`, the bodies of `initialize`, `tools/list` and `tools/call` read to the end without a timeout, and `notifications/initialized` returns 202.
  - `lists_the_five_tools_with_python_schemas`: the sorted names are the five tool names. `polygon_daily_bars` requires `["from_date","ticker","to_date"]`, and `polygon_ticker_news` has `limit` with type `integer` and default `5`. Each description equals the `server.py` docstring verbatim.
  - `previous_close_goes_through_with_trimmed_bearer`: the call returns text that parses to a value with `close` 354.05, and the stub saw exactly `Bearer parity-key`. The text equals `python.json`'s `prev_aapl_raw` when the stub body is the same. `isError` and `structuredContent` match `python.json` (`isError` is false).
  - `polygon_error_is_a_normal_result`: RATE returns `{"error":"polygon returned 429: exceeded the request limit"}` with `isError` false.
  - `news_limit_is_lenient`: `{"ticker":"AAPL","limit":"3"}` succeeds, and the stub saw `limit=3`. With no limit the stub saw `limit=5`.
  - `unreachable_polygon_is_readable`: with base `http://127.0.0.1:1`, the error text starts with `could not reach polygon: `.
  - `cancel_ends_open_streams`: open a GET `/mcp` SSE stream on an initialized session (with `accept: text/event-stream` and the `mcp-session-id`), cancel the token, and the stream's body ends within 2 s.

- [ ] **Step 2: Run the tests to verify they fail.**
  Run: `cargo test -p polygon-mcp --bin polygon-mcp`
  Expected: FAIL (compile errors: `face` items missing).

- [ ] **Step 3: Implement `face.rs`.**
  - Use `#[tool_router] impl Polygon` with five `#[tool(description = "<server.py docstring verbatim>")]` methods. Each method is named after its tool, takes `Parameters<DailyBarsArgs | TickerArgs | TickerNewsArgs>` (market status takes none), builds a `ToolCall` and returns `self.call(..)`.
  - Use `#[tool_handler] impl ServerHandler`, where `get_info` is `ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(Implementation::new("polygon", env!("CARGO_PKG_VERSION")))`.
  - `call` runs `build_request`, then `let (name, value) = auth_header(&self.key);` and `client.request(Method::from_bytes(req.method.as_bytes()).expect("static method"), &req.url).query(&req.query).header(name, value)` (`call` returns `CallToolResult`, not a `Result`, so no `?`) (`.header` takes two arguments, not a tuple). A `send()` error **or** a `.text()` error (a read timeout mid-body; httpx reads the body inside `httpx.request`, so Python reports it the same way) becomes `{"error":"could not reach polygon: {e}"}`. Otherwise it runs `parse_body(&text)` and then `shape_response`.
  - It returns a `CallToolResult` built to match `python.json`. `CallToolResult` is `#[non_exhaustive]` in rmcp 3.13, so a struct literal does not compile: start from `CallToolResult::success(vec![ContentBlock::text(..)])` (which sets `is_error: Some(false)`) and assign the public `structured_content` field afterwards if needed. Do not use `CallToolResult::structured`, whose text is compact `Value::to_string()`. The text is the serialized `Shaped` in `prev_aapl_raw`'s format (`serde_json::to_string_pretty` if Python indents by 2; `docs/wiki/Isolation.md`'s last result shows it does). `structured_content` is set only if `python.json` shows `structured` non-null; if it is, also turn on `serde_json`'s `preserve_order` feature so `to_value(&shaped)` keeps Python's key order. If `python.json` shows a non-null `output`, add `output_schema = <Arc<JsonObject>>` to the `#[tool]` attributes to match.
  - `router` builds `StreamableHttpServerConfig::default().disable_allowed_hosts().with_legacy_session_mode(true).with_cancellation_token(shutdown)` and mounts `StreamableHttpService::new(move || Ok(polygon.clone()), Arc::new(LocalSessionManager::default()), config)` at `/mcp` with `route_service`. Leave origin validation at its default (an empty list, which means off), matching Python's `allowed_origins=["*"]`.

- [ ] **Step 4: Implement `main.rs`.**
  - `#[tokio::main] async fn main() -> anyhow::Result<()>` starts `env_logger` and reads `POLYGON_API_KEY` (default `""`) and `POLYGON_BASE_URL` (default `https://api.polygon.io`).
  - It binds `0.0.0.0:8080` and logs `polygon-mcp listening on 0.0.0.0:8080/mcp` without the key.
  - It creates a `CancellationToken`, passes a clone to `router`, and runs `axum::serve(..).with_graceful_shutdown(..)` with a future that waits for whichever comes first, SIGTERM or ctrl-c (`tokio::signal::unix`), and then calls `token.cancel()`. Without the cancel, graceful shutdown waits on open SSE streams until the kubelet kills the pod.

- [ ] **Step 5: Run the tests to verify they pass.**
  Run: `cargo test -p polygon-mcp && cargo clippy -p polygon-mcp --all-targets -- -D warnings && cargo build --workspace`
  Expected: all lib and bin tests pass, no warnings, and the whole workspace still builds.

- [ ] **Step 6: Commit.**
```bash
git add connectors/polygon/src
git commit -m "polygon-mcp: rmcp StreamableHTTP face at :8080/mcp"
```

---

### Task 4: Image, built on the VM and diffed against Python

**Files:**
- Create: `connectors/polygon/Dockerfile`, and `connectors/polygon/Dockerfile.dockerignore` (BuildKit's per-Dockerfile ignore). Write it as an allowlist, `*` then `!Cargo.toml`, `!Cargo.lock`, `!server/Cargo.toml`, `!connectors/polygon`, then `connectors/polygon/target`. A denylist is not enough: the VM's `~/botabot-lab` context also holds `lab/out/polygon.env` (the live key), which must never be sent to the build daemon.
- Create: `connectors/polygon/README.md` (what it is, how to test, and the build/load line)

**Interfaces:**
- Consumes: the crate from Tasks 2–3 and `parity/run.sh` from Task 1.
- Produces: the image `botabot/polygon-mcp:0.2` on the VM, loaded into kind `botabot-lab`.

- [ ] **Step 1: Write the Dockerfile.** The build context is the repo root, because the crate is a workspace member.
  - Build stage `rust:1.95-slim-bookworm`. Copy `Cargo.toml`, `Cargo.lock`, `server/Cargo.toml` and `connectors/polygon/`. Stub the other members' targets (`mkdir -p src server/src && echo 'fn main(){}' | tee src/main.rs server/src/main.rs`).
  - Run `cargo build --release --locked -p polygon-mcp` (rustls 0.13 pulls `aws-lc-sys`, which the image's gcc builds; if it asks for `cmake`, add `apt-get install -y --no-install-recommends cmake` to this stage rather than switching TLS backends) with BuildKit cache mounts for `/usr/local/cargo/registry` and `/src/target`, then copy the binary out of the cache mount.
  - Runtime stage `gcr.io/distroless/cc-debian12:nonroot`, which provides glibc and CA certs for rustls-platform-verifier. Use `COPY --from=build /polygon-mcp /polygon-mcp`, `USER 65532:65532`, `EXPOSE 8080` and `ENTRYPOINT ["/polygon-mcp"]`.

- [ ] **Step 2: Build on the VM.**
  Run: `tar czf - --exclude target Cargo.toml Cargo.lock server/Cargo.toml connectors/polygon | ssh botabot@botabot-lab 'mkdir -p botabot-lab && tar xzf - -C botabot-lab' && ssh botabot@botabot-lab 'cd botabot-lab && DOCKER_BUILDKIT=1 docker build -f connectors/polygon/Dockerfile -t botabot/polygon-mcp:0.2 . && docker images botabot/polygon-mcp'`
  Expected: the build succeeds. The `0.2` image is listed and is much smaller than `0.1`'s 239MB (around 40MB or less).

- [ ] **Step 3: Diff against the Python goldens.**
  Run: `ssh botabot@botabot-lab 'cd botabot-lab && connectors/polygon/parity/run.sh botabot/polygon-mcp:0.2' > /tmp/rust.json; diff <(jq -S . connectors/polygon/parity/python.json) <(jq -S . /tmp/rust.json)` (use the scratchpad path in place of `/tmp`)
  Expected: no diff output. A difference in `tools[].description`, `input`, `output`, any `value`/`structured`/`isError`, or `prev_aapl_raw` is a parity bug. Fix it in Task 2 or 3 code, never in `python.json`.

- [ ] **Step 4: Check prompt shutdown and the locked-down runtime.**
  Run (on the VM, as one script piped through `ssh botabot@botabot-lab bash -s`):
  ```bash
  docker run -d --name pm --read-only --tmpfs /tmp --user 65532 --cap-drop ALL -p 127.0.0.1:18081:8080 botabot/polygon-mcp:0.2 && sleep 1
  h=(-H 'content-type: application/json' -H 'accept: application/json, text/event-stream')
  sid=$(curl -s -D - -o /dev/null "${h[@]}" -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}' http://127.0.0.1:18081/mcp | grep -i '^mcp-session-id:' | cut -d' ' -f2 | tr -d '\r')
  curl -s "${h[@]}" -H "mcp-session-id: $sid" -d '{"jsonrpc":"2.0","method":"notifications/initialized"}' http://127.0.0.1:18081/mcp
  curl -sN -m 60 -H 'accept: text/event-stream' -H "mcp-session-id: $sid" http://127.0.0.1:18081/mcp >/dev/null & sleep 1   # hold an SSE stream open, as the gateway may
  time docker stop pm; docker logs pm; docker rm pm
  ```
  Expected: `docker stop` takes less than 3 s (real) even with the stream open, and the logs show the listening line and no key.

- [ ] **Step 5: Load into kind.**
  Run: `ssh botabot@botabot-lab 'kind load docker-image --name botabot-lab botabot/polygon-mcp:0.2'`
  Expected: `Image: "botabot/polygon-mcp:0.2" … loading…` with no error.

- [ ] **Step 6: Commit.**
```bash
git add connectors/polygon/Dockerfile connectors/polygon/Dockerfile.dockerignore connectors/polygon/README.md
git commit -m "polygon-mcp: distroless image; parity diff clean against Python"
```

---

### Task 5: Swap the Deployment image and prove it live

**Files:**
- Modify: `lab/cluster/polygon.yaml`: the Deployment `image:` changes from `botabot/polygon-mcp:0.1` to `botabot/polygon-mcp:0.2` (the only manifest line that changes). Also update the head comment's build line and path (`connectors/polygon`, root context, `-f connectors/polygon/Dockerfile`).
- Modify: `lab/cluster/README.md`: the Polygon row points at `connectors/polygon/` (Rust).
- Modify: `docs/wiki/Isolation.md`: the Polygon layers row's "Where" becomes `polygon.yaml`, `connectors/polygon/`. Paste the new output into "Latest result · <date>".

**Interfaces:**
- Consumes: the `:0.2` image in kind (Task 4).

- [ ] **Step 1: Edit `polygon.yaml`, diff it, then apply.** Do the swap when no agent session is mid-call: the gateway's open MCP sessions belong to the old pod, and the new pod does not know their ids (true of any restart, Python included).
  Run: `tar czf - lab/cluster/polygon.yaml | ssh botabot@botabot-lab 'tar xzf - -C botabot-lab' && ssh botabot@botabot-lab 'cd botabot-lab && kubectl diff -f lab/cluster/polygon.yaml'`
  Expected: the only change is the Deployment's `image:` line (`kubectl diff` exits 1 when there is a diff; that is fine). If anything else differs (the backend, policy, route or `RemoteMCPServer`), stop: the live cluster has drifted from the repo, and applying would change more than the image.
  Then run: `ssh botabot@botabot-lab 'cd botabot-lab && kubectl apply -f lab/cluster/polygon.yaml && kubectl -n polygon rollout status deploy/polygon-mcp --timeout=120s'`
  Expected: the rollout succeeds, and the new pod is Ready under the unchanged security context (the restricted PSA admits it). The default RollingUpdate (maxSurge 1, maxUnavailable 0 for one replica) keeps the `0.1` pod serving until the new one is Ready.

- [ ] **Step 2: Check the pod directly.**
  Run: `ssh botabot@botabot-lab 'kubectl -n polygon get pod -l app=polygon-mcp -o jsonpath="{.items[0].spec.containers[0].image} {.items[0].status.containerStatuses[0].restartCount}"; kubectl -n polygon logs deploy/polygon-mcp | tail -5'`
  Expected: `botabot/polygon-mcp:0.2 0`, and a listening line with no key.

- [ ] **Step 3: Run the isolation proof, unedited.**
  Run: `shasum -a 256 -c <scratchpad>/isolation.sha256 && lab/isolation.sh` (the hash recorded in Task 1 Step 0 proves the script is unedited without needing git; if git works, `git diff --quiet -- lab/isolation.sh` is an equivalent guard)
  Expected: `all checks passed`. In particular `polygon_tool_list` shows the four allowed tools, `polygon_tool_call` shows a real AAPL close, and `polygon_other_tool` shows `{"error":"unknown resource"}`.
  If it fails, roll back with `kubectl -n polygon set image deploy/polygon-mcp polygon-mcp=botabot/polygon-mcp:0.1`, fix, and repeat from Task 4.

- [ ] **Step 4: Check an agent end to end.**
  Run: `BOTABOT_LIVE_KAGENT=http://botabot-lab:8083 BOTABOT_LIVE_AGENT=kagent/coder BOTABOT_LIVE_PROMPT='What was AAPL'"'"'s most recent daily close, via the Polygon tool? One line.' cargo test -q -- --ignored --exact backend::kagent::tests::live_prompt --nocapture`
  Expected: the reply between `REPLY-BEGIN` and `REPLY-END` gives a real close price.

- [ ] **Step 5: Update the README row and `Isolation.md`** (the layers row and the latest result pasted from Step 3).

- [ ] **Step 6: Commit.**
```bash
git add lab/cluster/polygon.yaml lab/cluster/README.md docs/wiki/Isolation.md
git commit -m "Run the Rust polygon-mcp in the lab; isolation proof passes unchanged"
```

---

### Task 6: Retire the Python server

This task runs only after Task 5 Step 3 has passed live.

**Files:**
- Delete: `lab/polygon-mcp/` (`Dockerfile`, `polygon.py`, `server.py`, `test_polygon.py`, `requirements.txt`)
- Modify: any remaining live reference to `lab/polygon-mcp`. Run `grep -rn 'lab/polygon-mcp' --exclude-dir=target . | grep -v docs/superpowers/` to find them. Leave the historical plans and specs under `docs/superpowers/` alone.

- [ ] **Step 1: Delete and re-grep.**
  Run: `rm -r lab/polygon-mcp && grep -rn 'lab/polygon-mcp' --exclude-dir=target . | grep -v docs/superpowers/`
  Expected: no output.

- [ ] **Step 2: Remove the VM copy. Keep the `0.1` image for one more rollback window.**
  Run: `ssh botabot@botabot-lab 'rm -r botabot-lab/lab/polygon-mcp && kubectl -n polygon get deploy polygon-mcp -o jsonpath="{.spec.template.spec.containers[0].image}"'`
  Expected: `botabot/polygon-mcp:0.2`.

- [ ] **Step 3: Workspace check.**
  Run: `cargo test -p polygon-mcp && cargo build --workspace`
  Expected: the tests pass and the build succeeds.

- [ ] **Step 4: Commit.**
```bash
git add -A lab/polygon-mcp lab docs/wiki
git commit -m "Retire the Python polygon-mcp; the Rust server is live"
```
