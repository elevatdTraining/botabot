# BOT-2: connector model and stock dashboard (shared Rust core, HTTP face, grouped daily)

**Date:** 2026-12-14
**Status:** draft design, for approval. Nothing here has been applied, committed or changed in the lab.
**Linear:** BOT-2 (relates to BOT-12). BOT-2 has no comments; its description and the 2026-12-14 language decision are the input.
**Builds on:** `docs/superpowers/specs/2026-12-09-polygon-rust-port-design.md` and `docs/superpowers/plans/2026-12-14-polygon-rust-port.md`. Both shipped as `botabot/polygon-mcp:0.3`. The Python `lab/polygon-mcp/` is already gone.

## Intent

The Rust port gave us one concrete crate, `connectors/polygon`. It has a pure core in `lib.rs` and an rmcp MCP face in `face.rs`. BOT-2 turns that into a **connector model** with three parts:

1. A shared crate, `connector-core`. It holds what every upstream connector needs, so Microsoft Graph mail (next) and then Google Sheets start from it rather than from a copy of Polygon.
2. Two faces over one core. The **MCP** face is for agents, through the `tools` gateway. The new **HTTP** face is for apps, through an Entra-checked gateway route.
3. A first app that uses the HTTP face: a Vite + React + TypeScript dashboard showing O/H/L/C for a watchlist. Behind it is a new **grouped daily** operation, so a watchlist of any size costs one Polygon call.

Rules that do not change: the Polygon key stays in the connector pod. Every caller reaches a connector only through agentgateway. Sandboxes reach nothing new. `lab/isolation.sh` keeps passing, and the only edits to it are the deliberate ones listed in section 5.

## Non-goals

- Graph mail, WorkIQ or Sheets connectors. Here we only make sure the core will not block them (section 1.4).
- A generic "connector trait" that guesses at future shapes. The core holds only code that already has a second caller, or that clearly will have one.
- Real-time data, a paid Polygon tier, or a new key.
- Hosting the dashboard in the cluster, or anywhere public. It starts on the Mac (section 4).
- Changing the five existing tools' schemas, responses or error strings. The parity goldens still hold for them.

---

## 1. The `connector-core` crate

### 1.1 Layout

```
connectors/
  core/                 package connector-core (lib only)
    src/lib.rs          re-exports
    src/secret.rs       Secret: trimmed, Debug/Display redacted, only exposes the header value
    src/upstream.rs     Upstream: the HTTP client policy (section 1.3)
    src/error.rs        ConnectorError + the {"error": "..."} shape + the HTTP status mapping
    src/lenient.rs      Python-style lenient JSON access: truthy, get, or, rows; parse_body; lenient_int
    src/validate.rs     path_segment(), iso_date(), bounded_list()
    src/limit.rs        RateLimiter (token bucket, shared by every caller of the pod) and TtlCache
    src/tools.rs        ToolSpec: name, description, input/output schema, Gateway::{Allowed, Withheld}
    src/mcp.rs          rmcp glue: text_result(), session_manager() (1800 s), mcp_service()
    src/serve.rs        serve(): bind MCP and HTTP listeners, SIGTERM/ctrl-c, CancellationToken, /healthz
  polygon/              package polygon-mcp (bin; depends on connector-core)
    src/lib.rs          Polygon only: Call enum, Polygon ticker rule, build_request, shape_*, grouped daily
    src/mcp.rs          (was face.rs) the #[tool_router] impl, now calling core helpers
    src/http.rs         new: the axum HTTP face
    src/main.rs         env -> Polygon -> connector_core::serve(...)
    schema/             generated JSON Schema (checked in, golden-tested)
```

Root `Cargo.toml` members become `[".", "server", "connectors/core", "connectors/polygon"]`. The Polygon `Dockerfile` and `Dockerfile.dockerignore` must also copy and allow `connectors/core`. Today they allow-list only `connectors/polygon` and `server/Cargo.toml`, so without this the image build breaks. It stays an allowlist, so `lab/out/*.env` still never reaches the build daemon.

### 1.2 What moves out of `connectors/polygon`, and what stays

| Today (polygon) | Goes to | Notes |
|---|---|---|
| `auth_header(key)` with `trim()` | `core::Secret` + `Upstream` auth | `Secret::from_env("POLYGON_API_KEY")` trims. Its `Debug` prints `Secret(***)`, and the only accessor builds a header value. |
| `parse_body` (200-char, char-boundary cut) | `core::lenient::parse_body` | Unchanged; its tests move with it. |
| `truthy`, `get`, `or`, `rows` | `core::lenient` | Generic lenient JSON access. Graph and Sheets payloads need the same "never index hard" handling. |
| `lenient_int` deserializer | `core::lenient::lenient_int` | Plus an optional bound (section 6). |
| `std::env::var("POLYGON_API_KEY").unwrap_or_default()` in `main.rs` | `core::Secret::from_env` | Today a missing key starts the server with an empty Bearer. `from_env` refuses a missing or blank (after trim) value and the process exits non-zero, so a broken Secret shows as a crash-looping pod, not as 401s from Polygon. |
| Shape of an error result, `Shaped::Error { error }` | `core::error::ErrorBody` + `ConnectorError` | `ConnectorError::{Invalid, Upstream{status,msg}, Unreachable, RateLimited{retry_after}, NoData}`. **MCP:** an ordinary success result with `{"error": "..."}` and exactly today's strings (parity). **HTTP:** the same body, with 400 / 502 / 504 / 429 + `Retry-After` / 404. |
| ticker/date checks in `validate()` | split | `core::validate::{path_segment, iso_date}` are generic: the allowed characters are a parameter, they refuse `..`, and they cap the length. The Polygon ticker rule (letters, digits, `.`, `-`, `:`, at most 32) stays in polygon as a call to `path_segment`. |
| `result()` (pretty JSON text, keys in struct order) | `core::mcp::text_result(&impl Serialize)` | |
| `session_manager()` (1800 s keep-alive) and `router()` (`disable_allowed_hosts`, legacy session mode, cancellation token) | `core::mcp` | Each connector supplies its `ServerHandler`. |
| `main.rs` signal handling and graceful shutdown | `core::serve` | Also serves `/healthz` and binds the second (HTTP) port. |
| reqwest client built in `Polygon::new` (15 s timeout only) | `core::Upstream` | Sets the policy in section 1.3. |
| `Tool`/`ToolCall`, `build_request`, `shape_response`, `Bar`/`NewsItem`/`Shaped`, the arg structs | **stay in polygon** | These are Polygon-specific. |
| the `#[tool_router]` impl | **stays in polygon** | rmcp's macros need concrete methods. Registering tools dynamically is more machinery than it saves for 2-3 connectors. `ToolSpec` (below) keeps the two in step. |

**Tool definitions (`ToolSpec`).** Each connector exports one static table: `name`, `description`, `input_schema()` and `output_schema()` (schemars), plus `gateway: Allowed | Withheld`. Three tests read it:

- The MCP face's `tools/list` must equal the table: names, descriptions and input schemas. This replaces the hard-coded list in `lists_the_five_tools_with_python_schemas`. The golden comparison stays.
- **Drift guard:** a test reads `lab/cluster/polygon.yaml` (at test time, via `CARGO_MANIFEST_DIR`, not `include_str!`, so the Docker build, which copies only `connectors/`, is unaffected) and requires its `mcp.tool.name == "..."` lines to equal exactly the `Allowed` names. A new tool can then not ship without a deliberate allow-list decision, and the gateway cannot drift from the code. The same test also requires the `polygon-http` HTTPRoute's `Exact` paths to equal exactly the HTTP face's routes (after the `/connectors/polygon/v1/` -> `/api/v1/` rewrite), so a new HTTP endpoint cannot ship without a gateway decision either.
- `cargo run -p polygon-mcp -- schema` writes the output-type schemas. Section 4.3 covers how the dashboard uses them.

**Typed schemas without breaking parity.** The existing shapes keep `serde_json::Value` fields, so number types pass through unchanged (for example `38083153.0`). That is what keeps the goldens byte-equal. They gain `#[schemars(with = "Option<f64>")]` or `Option<String>` annotations, so the published JSON Schema is useful to TypeScript while serialization stays the same. New types (grouped daily, quotes) use real `f64` and `String` fields from the start.

### 1.3 HTTP client policy (`core::Upstream`)

This applies to every upstream call from every connector:

- **No redirects:** `redirect::Policy::none()`. Today reqwest follows up to 10. A 3xx becomes `Upstream{status}`, so a key-bearing request is never re-sent anywhere else.
- **Timeouts:** connect 5 s, total 15 s (today's value, kept for parity). Each can be overridden per connector.
- **Response cap:** the body is read up to a limit (default 16 MiB; grouped daily is a few MB). Past the limit it becomes `Upstream{msg: "response too large"}`. Today `resp.text()` has no bound.
- **Scheme:** `https` only, unless the base URL comes from an explicit `*_BASE_URL` override. The parity stub and tests use `http://stub:9000`.
- **Auth:** `UpstreamAuth::Bearer(Secret)` or `Header(name, Secret)`, added after the request is built. It is never in the URL or the query, and never in an error string. reqwest's error `Display` includes the URL, and the URL never carries the key. A test asserts this.
- **Logging:** one `info` line per upstream call: `connector tool method path_template status latency_ms bytes cache=hit|miss`. It never logs headers, the query of credential-bearing calls, or bodies. A test captures the log output and asserts the key and the `Authorization` header are absent. Who the caller was is in the gateway's log (`jwt.sub` / session). The connector does not log identity it cannot verify.
- **User-Agent:** `botabot-connector/<crate> <version>`.

### 1.4 What Graph mail (next) needs from the core, and why it fits

Graph mail calls Microsoft Graph with a **per-call delegated token** (agent identity on behalf of the user, `docs/wiki/Agent-Identity.md`), not a static key. The core reserves `UpstreamAuth::PerCall(Arc<dyn TokenSource>)`, but does not build it now. Everything else carries over unchanged: no redirects, timeouts, the body cap, logging without secrets, the error shape, lenient JSON, `ToolSpec` with its allow-list drift guard, the MCP glue and `serve`. Sheets also fits: it is a bearer token from a service account or a delegated user.

---

## 2. The HTTP face

### 2.1 Routes (in the connector, its own port)

The HTTP face listens on **:8081**. The MCP face stays on :8080/mcp, so the Service, the `tools` backend and `isolation.sh` are untouched. `/healthz` gets its own port, **:8082**, which serves nothing else. Separate ports let a NetworkPolicy give each gateway only its own face, and admit the node (kubelet probes) only to the health port (2.3). If `/healthz` shared :8081, the node-CIDR rule a probe needs would also open `/api/v1/quotes` to anything that reaches the pod from a node address, past the Entra check.

| Method + path (in the pod) | Core call | Response |
|---|---|---|
| `GET /api/v1/quotes?tickers=AAPL,MSFT[&date=YYYY-MM-DD]` (:8081) | grouped daily for `date`, plus the previous trading day | `QuotesResponse` (section 3.3) |
| `GET /healthz` (:8082 only) | none | `200 ok` (readiness; never routed by a gateway, not in the Service) |

That is the whole list. The issue says the operations should be consumer-driven, and the dashboard's first screen needs only `quotes`. Bars, details and news get HTTP routes when a consumer asks for them; they are one handler each over core calls that already exist. Anything else returns 404, and a method other than GET on a known path returns 405.

### 2.2 Who may call it, and how auth works

```
browser (dashboard, signed in with Entra)
  --Bearer user token--> botabot-lab:8083  agentgateway "kagent"
                          HTTPRoute polygon-http: GET /connectors/polygon/v1/quotes only
                          AgentgatewayPolicy polygon-http-entra:
                            jwtAuthentication Strict (same issuer/JWKS/audience as kagent-entra)
                            authorization: role AND client
                            preserveToken: false   (the connector never sees the user token)
                          URLRewrite ReplaceFullPath /api/v1/quotes (query kept)
  -------------------------> polygon-mcp:8081 --Bearer POLYGON key--> api.polygon.io
```

- **Same gateway, same token checks as kagent.** The route hangs off the existing `kagent` Gateway (port 8083). The VM already publishes it on the tailnet as `botabot-lab:8083`, so nothing new goes on the tailnet. It gets its **own** route and policy and does not join the `kagent` HTTPRoute: the `kagent-entra` policy targets that route by name, and the HTTP face should be granted separately. The policy copies `kagent-entra`'s `jwtAuthentication` block (rendered from `lab/out/lab.json` the same way).
- **A route on this gateway is open unless a policy attaches to it.** `kagent-entra` targets the `kagent` HTTPRoute by name, and `github-callback` on the same Gateway is deliberately unauthenticated, so `polygon-http` without `polygon-http-entra` would be an unauthenticated face on the tailnet that spends the Polygon key. Therefore: the policy comes **before** the route in the YAML (one `kubectl apply`, document order); after applying, check (read-only) that the policy's status reports it accepted and attached to `polygon-http`, and that a rendered policy contains no literal `${...}`; then run `lab/connectors-http.sh`, whose first check is "no token -> 401". If that check fails, delete the `polygon-http` route at once and fix the policy before re-applying.
- **Authorization:** `("Botabot.User" in jwt.roles || "Botabot.Admin" in jwt.roles) && jwt.azp in ["<dashboard client id>", "<botabot desktop client id>"]`. The role says the person may use Botabot. The `azp` check says which **app** may call, which meets the issue's rule that an app's identity must be granted explicitly. `lab/tofu/main.tf` sets `requested_access_token_version = 2` on the server API, so its tokens are v2 and carry `azp` (v1 would carry `appid`); still confirm on one real token's claims before relying on it (read-only). The desktop client is on the list only so `lab/connectors-http.sh` can test the 200 path from the shell; the Azure CLI (pre-authorized for the server API in `main.tf`) is deliberately not, which makes an `az account get-access-token` token the natural "valid token, wrong app" test.
- **The dashboard's token must not open kagent.** The dashboard's token has the same audience as kagent's route (the server API), and `kagent-entra` checks only the role. Without a change, a token minted for a browser SPA on `localhost:5173` could also create sessions and run agents through `/agents/` and `/mcp`. So `kagent-entra` gains the same kind of client check: `&& jwt.azp in ["<botabot desktop client id>", "04b07795-8ddb-461a-bbee-02f9e1bf7b46" /* Azure CLI, used by tests today */]`. This tightens an existing policy; it lands with the route (task 12c) and is tested (section 5: dashboard token -> `/agents/` -> 403; desktop token and `isolation.sh` still pass). Any other client that calls kagent through this gateway must be added to that list on purpose; the planned kagent UI sign-in (oauth2-proxy, `2026-12-14-kagent-ui-signin-design.md`) is the next one. The dashboard keeps MSAL's cache in `sessionStorage`, not `localStorage`, so another app served later on `localhost:5173` cannot read it.
- **Path and method allow-list:** the HTTPRoute matches `{method: GET, path: {type: Exact, value: /connectors/polygon/v1/quotes}}` only, with a `URLRewrite` filter of `path: {type: ReplaceFullPath, replaceFullPath: /api/v1/quotes}`. (`ReplacePrefixMatch` is only valid on a `PathPrefix` match, so it cannot be used with `Exact`.) The connector's `/mcp` and `/healthz` cannot be reached through it, and the Service does not expose the health port at all. The route sets a finite `timeouts.request` (30 s), unlike `kagent`'s `0s`. New HTTP endpoints are added here one at a time, like MCP tools, and the drift guard (1.2) holds the list equal to the code.
- **Header hygiene:** a `RequestHeaderModifier` removes `Authorization` (in addition to `preserveToken: false`), `Cookie` and `X-User-Id`. The connector trusts the gateway and does no auth itself, as the issue says.
- **Rate limit at the gateway:** the v1.8.1 CRD has `spec.traffic.rateLimit` (confirmed read-only with `kubectl explain agentgatewaypolicy.spec.traffic` on the lab), so `polygon-http-entra` adds a small per-route limit, for example 30/min. Check its exact sub-fields with `kubectl explain ... --recursive` while writing the YAML. Either way the connector's own limiter (section 3.4) protects the shared Polygon quota for every caller.
- **Cross-namespace:** a `ReferenceGrant` in `polygon` lets HTTPRoutes in `agentgateway-system` reach the `polygon-mcp` Service, like `agentgateway-to-kagent-controller`.

### 2.3 Never exposing the Polygon key, and keeping the faces apart

- The key stays in the pod env (Secret `polygon-api-key`) and is added by `core::Upstream`. HTTP responses are built only from shaped types. No Polygon headers, raw bodies or request URLs are passed through. An error string is `polygon returned <status>: <msg>`, and Polygon does not echo the key in its messages. The 200-char cut applies.
- **New NetworkPolicy `polygon-mcp-gateways-only`** in namespace `polygon`:
  - :8080 is reachable only from `agentgateway-system` pods labelled `gateway.networking.k8s.io/gateway-name: tools`;
  - :8081 only from pods labelled `gateway-name: kagent`;
  - :8082 (health only) from the node CIDR, for the kubelet probe (like `kagent-auth.yaml`). The node CIDR is **not** admitted to :8080 or :8081.

  The gateway pod labels were checked read-only on the lab: `tools-*` carries `gateway-name: tools` and `kagent-*` carries `gateway-name: kagent`; each Gateway has its own pod, so the `tools` gateway (which sandboxes reach) cannot reach :8081.

  Today **no** NetworkPolicy guards `polygon-mcp` ingress (the namespace has only the egress policies from `egress.yaml`). Sandboxes cannot reach it (Substrate egress), but any ordinary pod in the cluster can call `polygon_market_status` directly and spend the key, because every namespace's `egress-in-cluster` allows all pod and service addresses. This closes that gap (section 6). A sandbox check cannot prove it, because Substrate refuses the sandbox first, so section 5 adds a check from an ordinary pod.
- Sandboxes gain nothing. They get MCP from the `tools` gateway as before, and they have no egress grant to the `kagent` gateway, which needs an Entra token anyway.

---

## 3. Grouped daily

### 3.1 Core operation

`Call::GroupedDaily { date, tickers }` sends `GET {base}/v2/aggs/grouped/locale/us/market/stocks/{date}?adjusted=true`. `date` is checked with `iso_date` before it is put in the path. `tickers` are never sent upstream; they filter the reply in the connector.

Shaping is lenient like the other tools:

- results that are missing, null or empty give an empty `bars` list and every requested ticker in `missing`;
- a row missing a field gives null fields;
- a non-200 gives today's error string.

Tickers are matched case-insensitively: they are uppercased once and de-duplicated, and the original request order is kept.

### 3.2 MCP tool `polygon_grouped_daily`

- Input: `{ date: "YYYY-MM-DD", tickers: [string] }`. Both are required, with 1 to 50 tickers, each passing the Polygon ticker rule.
- Output: `{"date":"2026-12-11","bars":[{"ticker","open","high","low","close","volume"}],"missing":["ZZZZ"]}`.
- `tickers` is **required** (open question 1). The unfiltered reply is about 10,000 rows, which would flood an agent's context and the gateway log.
- Description: "Daily open/high/low/close/volume for up to 50 US stocks on one date (YYYY-MM-DD) in a single call. End-of-day data; a weekend or holiday returns no bars."

**Allow-listing it:**

- the tool ships in task 8 as `Gateway::Withheld`, so the drift test stays green against today's `polygon.yaml` while the code lands. Until task 12a the gateway refuses it, as it refuses `polygon_market_status`;
- in task 12a, in one commit: flip it to `Gateway::Allowed`, add one line, `'mcp.tool.name == "polygon_grouped_daily"'`, to `AgentgatewayPolicy polygon-tools` in `lab/cluster/polygon.yaml` (the drift test now requires both together), and update the `isolation.sh` expectation and description for `polygon_tool_list` to the five allowed names ("only the five allowed tools"). The flip is metadata only; the binary is unchanged, so no rebuild is needed. `polygon_market_status` stays withheld, so `polygon_other_tool` still proves that the gateway refuses a tool the server offers.

### 3.3 HTTP `quotes`, built from grouped daily

`QuotesResponse { date, previous_date, quotes: [{ticker, open, high, low, close, volume, previous_close, change_pct}], missing }`:

- `date` absent means the **latest trading day**: start at yesterday (UTC), skip Saturdays and Sundays without calling Polygon, and step back over holidays, which show up as empty results. It tries at most 5 dates, then returns `NoData`.
- `previous_date` is the trading day before `date`, found the same way. `change_pct = (close - previous_close) / previous_close * 100`, or null when either value is missing or `previous_close` is 0.
- Up to 100 tickers. The ticker rule is the Polygon rule plus uppercasing (3.1).
- The walk-back is pure logic over an injected clock and a fetch function, so it is unit-tested without HTTP (task 9).

### 3.4 Cost, cache, rate limit

- **Cache** (`core::TtlCache`, in memory, keyed by date): the whole unfiltered grouped reply per date, stored **already shaped** as a compact `ticker -> {o,h,l,c,v}` map, not as the parsed `serde_json::Value` (about 10,000 rows as `Value` maps is tens of MB per date, and 5 dates of that would approach the 256 Mi limit). Only dates before today (UTC) are cached for 12 h, since only those are final. An empty result is cached for 12 h only when the date is at least two days old (a holiday); an empty result for yesterday may just be data not yet published, so it is cached for 15 min. The resolved "latest trading day" is kept 15 min. At most 5 dates are held. A warm cache costs 0 upstream calls. A cold cache usually costs 2 (date and previous date), but a holiday in the walk-back costs one more per holiday, up to 5 tries per date. The MCP tool and the HTTP route share the cache. Concurrent misses for the same date share one upstream call (single-flight), so a burst of refreshes cannot spend the bucket.
- **Rate limit** (`core::RateLimiter`): a token bucket of 5 calls per minute for the whole pod (Polygon's free plan). The five existing tools and grouped daily all draw from it. Only real upstream calls take a token: a call refused by validation or answered from the cache does not. A call waits up to 10 s for a token, then fails with `RateLimited`: HTTP 429 with `Retry-After`, MCP `{"error":"rate limited: try again in Ns"}`. The bucket starts full, and the parity probe makes about 10 upstream calls, so `parity/run.sh` must pass `-e POLYGON_RATE_PER_MIN=1000` to the server container (today it passes only `POLYGON_BASE_URL` and `POLYGON_API_KEY`); the default is 5. This `run.sh` edit lands in the same task as the limiter.

---

## 4. The dashboard

### 4.1 First screen

One page, "Watchlist":

- **Header:** "US stocks, end of day: <date> (vs <previous_date>)", a Refresh button, and a sign-in chip showing who is signed in.
- **Watchlist editor:** ticker chips with add and remove. It is kept in `localStorage` and starts as `AAPL, MSFT, NVDA, GOOGL, AMZN`. It is checked client-side with the same ticker rule, taken from a JSON Schema `pattern`. No such pattern exists today (the rule is code in `validate()`), and adding one to the five existing tools' input schemas would break the non-goal of unchanged schemas. So the pattern (`^(?!.*\.\.)[A-Za-z0-9.:-]{1,32}$`) goes only on the new types (grouped daily input, `QuotesRequest`), and a Rust test checks that the regex and `validate()` agree on the existing accept and escape cases. The `regex` crate has no lookahead, so that test uses `fancy-regex` as a dev-dependency (ECMA-compatible for this pattern), and the dashboard vitest runs the same case list in JS.
- **Table:** ticker | open | high | low | close | change % (green or red, with a sign, not colour alone) | a range bar from low to high with a close marker | volume. Sortable by ticker or change %.
- **States:**
  - signed out: a "Sign in with Microsoft" button and no data;
  - loading: skeleton rows;
  - error: a banner with the connector's `error` text and the HTTP status. On 429 it shows "Polygon's free plan allows 5 calls a minute; retrying in Ns";
  - a missing ticker: a row reading "no data for ZZZZ on <date>".
- One request per refresh: `GET /connectors/polygon/v1/quotes?tickers=...`. There is no polling (the data is end of day).

### 4.2 Where it is served from

**First: locally on the Mac.**

- `apps/market-dashboard/` holds the project, and `npm run dev` serves it with Vite on `http://localhost:5173`, bound to localhost only (no `--host`), so the proxy is not offered to the LAN.
- Vite's dev-server proxy forwards `/connectors/` to `http://botabot-lab:8083` (over the tailnet). The browser stays same-origin, so no CORS policy is needed at the gateway. This is the issue's "small Node server" in its smallest form.
- Sign-in uses `@azure/msal-browser` (auth code + PKCE) against a **new Entra app registration**, `<prefix>-dashboard`, in `lab/tofu/main.tf`:
  - SPA platform, redirect URI `http://localhost:5173`;
  - pre-authorized for the server API's `access_as_user` scope;
  - its client ID becomes an output in `lab/out/lab.json`.

  The token's audience is the Botabot server API (the same as kagent), and its `azp` is the dashboard, which the route policy checks.
- The gateway URL and client ID come from `VITE_*` env (`.env.local`, git-ignored). There are no secrets: a SPA is a public client.

**Later (separate issue):** serve the built static files in the cluster behind oauth2-proxy on the tailnet, the same pattern as `docs/superpowers/specs/2026-12-14-kagent-ui-signin-design.md`, calling the same gateway route. It is deferred because it needs that sign-in proxy first. The issue also says to split the dashboard into its own Linear issue when the work starts.

### 4.3 Shared types

- `connectors/polygon/schema/quotes.schema.json` (and one file per HTTP response type) is generated by `polygon-mcp schema` and checked in. A Rust test regenerates it and fails if it differs.
- The dashboard's `npm run gen` runs `json-schema-to-typescript` into `src/gen/`, which is checked in. `npm test` fails if the generated types are stale.
- The dashboard is first built against a fixture server, a static JSON response that follows the schema (from `npm run mock`), and only then against the gateway. This is the issue's "mock upstream first".

---

## 5. Testing

| Layer | What | Where |
|---|---|---|
| Core unit | Secret redaction; `Secret::from_env` refuses a missing or blank value; `parse_body` and lenient helpers (moved tests); `path_segment`/`iso_date` refusals (moved escape cases); error-to-status mapping; RateLimiter (fake clock); TtlCache expiry. | `connectors/core` |
| Core HTTP policy | Against an in-process axum stub: a 302 is **not** followed and becomes an error, both to the same host and to another host (the stub records that the redirect target got no request); the connect and total timeouts fire; the body cap; the key is not in the error text or the captured logs; Bearer is added, trimmed; a plain `http` base URL without the explicit override is refused. | `connectors/core` |
| Polygon unit | Every existing `lib.rs` test unchanged. New grouped-daily tests: filtering, case and dedup, missing tickers, empty/null results, a row missing fields, non-200, validation (`../` in the date, 51 tickers). The ticker regex agrees with `validate()`. `quotes` tests: latest-day walk-back skipping weekends, holiday step, the 5-try bound giving `NoData`, `change_pct` with nulls and a zero previous close, cache hit = no upstream call, an empty result for yesterday is not cached for 12 h, a future date is not cached. Limiter: a validation failure and a cache hit take no token; two concurrent misses for one date make one upstream call. | `connectors/polygon` |
| MCP face | All existing `face.rs` tests unchanged (now `mcp.rs`). `tools/list` equals `ToolSpec`. `polygon_grouped_daily` happy path and errors. The drift test against `lab/cluster/polygon.yaml`: MCP allow-list = `Allowed` names, and `polygon-http` Exact paths = HTTP face routes. | `connectors/polygon` |
| HTTP face | axum `oneshot`: 200 shape, 400 on a bad ticker or date, 405 on POST, 404 on other paths (including `/mcp` and `/healthz` on :8081), 429 with `Retry-After`, 502 on a Polygon 5xx, and no Polygon headers in any response. A request that arrives with an `Authorization` header is answered the same as one without (the face neither reads nor echoes it). The health listener answers only `/healthz`. | `connectors/polygon` |
| Schema golden | Generated schema equals the checked-in file. | `connectors/polygon` |
| **Parity** | Before any feature: `parity/run.sh botabot/polygon-mcp:<new>` diffs **clean** against `parity/python.json` after each task that touches existing behaviour (1-6). After grouped daily lands, the only allowed difference is the added tool entry: `diff <(jq -S . python.json) <(jq -S 'del(.tools[] \| select(.name=="polygon_grouped_daily")) \| del(.grouped, .grouped_bad_date)' rust.json)` is clean. New probe keys `grouped` and `grouped_bad_date` use a new stub route; their expected values are written into a new `parity/rust-extra.json` golden. The Python golden is never regenerated. | VM (Docker) |
| **Isolation** | `lab/isolation.sh` passes before the lab change (baseline) and after it. Deliberate edits, made in the same commit as the YAML they test: (a, task 12a) the `polygon_tool_list` expectation and description gain `polygon_grouped_daily`; (b, 12a) a new `polygon_grouped_call` check calls it through the gateway for a fixed past trading day (2026-12-11) and prints `close=<n>` with `jq` (`.result.content[0].text \| fromjson \| .bars[0].close`), checked `has:close=`. A plain `has:close` on the pretty-printed text would be fragile: the probe keeps only 140 characters, and `"close"` falls at about character 135; (c, 12b) new `polygon_direct`: sandbox → `polygon-mcp.polygon.svc:8080`, `:8081` and `:8082` directly gives `refused`; (d, 12c) new `kagent_gw_http`: sandbox → `kagent.agentgateway-system.svc:8083/connectors/polygon/v1/quotes` gives `refused` (`000` or Substrate's 403); (e, 12c) new `tools_gw_http`: sandbox → the `tools` gateway at `/connectors/polygon/v1/quotes` and `/polygon/api/v1/quotes` gives `http:404`, proving that the gateway sandboxes do reach does not route the HTTP face. Everything else is unchanged; `market_status` and `polygon_escape` still hold. | lab, via the probe agent |
| NetworkPolicy, from an ordinary pod | The sandbox checks above cannot prove the NetworkPolicy, because Substrate refuses first. `lab/connectors-http.sh` therefore also runs (only when the user approves it, at task 12b) a one-shot pod in `default`, using an image already on the kind node with `curl` in it: `polygon-mcp.polygon.svc:8080/mcp`, `:8081/api/v1/quotes` and the pod IP's `:8082/healthz` all time out (`000`). Before the policy is applied, the same probe answers on :8080 (the baseline that shows the check can fail). The `tools` path (`polygon_tool_call`) and the `kagent` path (the 200 below) show the allowed sources still get through. | lab (user-approved) |
| Gateway from the Mac | New `lab/connectors-http.sh` (it runs outside the sandbox): no token → 401 (run first, straight after the apply, section 2.2); a token from a client not on the `azp` list (Azure CLI) → 403; a desktop-client token → 200 with quotes (the token is passed in an env var and never printed); `POST` → 404/405; `/connectors/polygon/mcp` and `/connectors/polygon/healthz` → 404; the response body never contains the key (the script compares it with `lab/out/polygon.env` locally and prints only `ok`/`LEAK`, never the value). A "valid token without the role → 403" case cannot be produced in this tenant: the server's service principal has `app_role_assignment_required = true`, so Entra issues no token at all to an unassigned user (for example the `outsider` user). The role check stays as defence in depth; the script notes that this case is untestable rather than faking it. | Mac |
| Dashboard token, manual | During the task-15 demo, with the dashboard's token taken from the browser session (never printed or saved): `/connectors/polygon/v1/quotes` → 200, and `/agents/` on the `kagent` route → 403 (the `kagent-entra` client check, section 2.2). The desktop app's kagent sessions and `isolation.sh` still pass after that tightening. | Mac |
| Dashboard | `vitest` for the change % and range maths and the watchlist store; one Playwright smoke test against the mock (table renders, error banner on 429). | `apps/market-dashboard` |

---

## 6. Findings the port left deferred

**Neither the plan nor the crate README lists explicit deferred findings.** The plan records one known divergence. These are that divergence plus the loose ends I found reading the shipped code and manifests:

| # | Finding | Fold in? |
|---|---|---|
| 1 | reqwest follows up to 10 redirects with the Bearer key attached (it drops `Authorization` across hosts, but same-host redirects keep it). | **Yes**, task 2 (`Policy::none()`). |
| 2 | Only a total 15 s timeout, no connect timeout. | **Yes**, task 2. |
| 3 | `resp.text()` has no size bound. Grouped daily makes this real (MBs). | **Yes**, task 2. |
| 4 | No per-call logging. `log` is used only for the startup and shutdown lines, so the connector side of an incident is invisible. | **Yes**, task 2 (section 1.3; no secrets). |
| 5 | No NetworkPolicy on `polygon`: any cluster pod can call `polygon-mcp` directly, including the withheld `polygon_market_status`, and spend the key. | **Yes**, task 12b (section 2.3) + the `polygon_direct` check. |
| 6 | Version drift: `Cargo.toml` says `0.2.0`, so rmcp's `serverInfo` reports 0.2.0, while the image is `:0.3`. The `Dockerfile` header comment still says `:0.2`. | **Yes**, task 3: crate version = image tag (0.4.0 / `:0.4`), and the comment fixed. |
| 7 | `polygon_ticker_news.limit` takes any integer (0, negative, 10^9) and passes it to Polygon. | **Yes**, task 3: valid range 1..=1000 (Polygon's max), otherwise `{"error":"invalid limit ..."}`. The parity probes use 2, the default and `"3"`, so they are unaffected. |
| 8 | The readiness probe is `tcpSocket` only. | **Yes**: task 3 adds the health-only listener on :8082 in code; the manifest's `httpGet /healthz` on :8082 lands in task 12a with the `:0.4` image (changing the probe before the image serves :8082 would leave the pod unready). |
| 11 | A missing `POLYGON_API_KEY` starts the server anyway with an empty Bearer (`unwrap_or_default` in `main.rs`). | **Yes**, task 1: `Secret::from_env` refuses it (section 1.2). Parity is unaffected: `run.sh` always sets the key. |
| 9 | Missing or invalid arguments give JSON-RPC `-32602` where Python gave an `isError` result. This is the known divergence, and the plan says not to weaken schemas to close it. | **No**, it stays as documented. The HTTP face answers 400 with `{"error"}` instead. |
| 10 | Lowercase tickers pass validation and go to Polygon, which is case-sensitive (`aapl` gives empty results). | **Only for the new operations** (uppercased). The existing tools stay as they are for parity; revisit separately. |

---

## 7. Tasks (each small, each ends green)

Every lab step is: `kubectl diff` first, the user applies, then `isolation.sh`. Images built during tasks 1-10 for parity get throwaway local tags (`:0.4-dev.N`); only the image deployed in task 12a is `:0.4` (crate version 0.4.0, finding 6). `:0.3` stays on the VM as the rollback.

0. **Preflight.** On `:0.3`, `isolation.sh` passes and the parity diff is clean. Record `shasum` of `isolation.sh` and `parity/python.json`.
1. **Create `connector-core` and move code, with no behaviour change.** Move the Secret (now refusing a missing key, finding 11), lenient helpers, error body, MCP glue and `serve` (one listener for now). Update the workspace, Dockerfile and dockerignore. `cargo test --workspace`, clippy, and the parity diff is clean.
2. **Core HTTP client policy:** no redirects, timeouts, body cap, logging, and the tests from section 5. Parity is clean.
3. **Deferred fixes 6-8:** version 0.4.0 and the Dockerfile comment, the `limit` range, the health-only listener on :8082 (`serve` gains optional extra listeners). Parity is clean.
4. **`ToolSpec`:** the table, the `tools/list` equality test, and the MCP half of the drift test.
5. **Output schemas:** schemars output annotations on the existing shapes (serialization unchanged, parity clean), the `schema` subcommand and its golden.
6. **Rate limiter:** `core::RateLimiter`, wired into every upstream call (validation failures and cache hits take no token), env `POLYGON_RATE_PER_MIN`, the `-e POLYGON_RATE_PER_MIN=1000` line in `parity/run.sh`, and its tests. Parity is clean.
7. **Grouped-daily core:** request, shaping, filter, `core::TtlCache` with single-flight, the cache rules in 3.4, and unit tests. Add the stub route to `stub_polygon.py`.
8. **MCP tool `polygon_grouped_daily`,** shipped as `Withheld` (3.2): face tests, probe keys, `rust-extra.json`, and the parity diff clean apart from the new tool.
9. **`quotes` core:** the latest-day walk-back, previous date and `change_pct`, as pure functions over a fake clock and a fake fetch, with the section 5 tests.
10. **HTTP face on :8081:** `/api/v1/quotes` with the axum tests, the generated `quotes.schema.json`, and the HTTP half of the drift test (against the `polygon-http` route written into `polygon.yaml` now, not yet applied).
11. **Entra:** the dashboard app registration in `lab/tofu` and its output (the user applies). This must precede 12c, whose policy needs the dashboard's client ID.
12. **Lab wiring, in three applies, each followed by `isolation.sh`:**
    - **12a, MCP only:** image `:0.4`, containerPorts 8081 and 8082, the readiness probe `httpGet /healthz` on :8082, flip `polygon_grouped_daily` to `Allowed` with its allow-list line, `isolation.sh` (a, b). Rollback: `:0.3` and the old manifest.
    - **12b, NetworkPolicy:** `polygon-mcp-gateways-only`, `isolation.sh` (c), and the ordinary-pod check (section 5), run once before the apply as a baseline and once after.
    - **12c, HTTP face:** the Service port `http-api` (8081 only), the ReferenceGrant, `polygon-http-entra` (before the route in the file), the `polygon-http` HTTPRoute, the `kagent-entra` client check (2.2), `isolation.sh` (d, e) and `lab/connectors-http.sh`, starting with the 401 check.
13. **Dashboard scaffold against the mock:** Vite + React + TS, generated types, the mock, the first screen, and vitest.
14. **Dashboard sign-in:** MSAL (`sessionStorage` cache), the signed-out state, and the Playwright smoke test against the mock.
15. **Dashboard against the gateway:** `.env.local` and the dev proxy, plus a demo run that includes the manual dashboard-token checks (section 5). Add step 6 to the "Live demo" in Isolation.md.
16. **Docs and tracking:** the Isolation.md layers row (Polygon now covers the HTTP face and the NetworkPolicy, and `kagent-entra` checks the client), the `lab/cluster/README.md` row, the crate README (both faces, ports, env), and a new Linear issue for the dashboard, split from BOT-2 as the issue asks.

Tasks 1-10 need no lab access beyond the VM's Docker for parity. Task 12 is the only cluster change (in three applies), and 11 is the only Entra change.

---

## Open questions for the user

1. **Should `tickers` be required for `polygon_grouped_daily` (MCP)?** The issue has it optional. *Recommendation: required, 1-50.* An unfiltered reply is about 10,000 rows into an agent's context. The HTTP `quotes` route requires it too (up to 100).
2. **Where should the HTTP face be exposed?** *Recommendation: a new route and policy on the existing `kagent` gateway (`botabot-lab:8083`),* with the same Entra issuer and audience and a role check plus an `azp` client allow-list. It is already on the tailnet and already checks tokens. The alternative, a new `apps` gateway, means another tailnet exposure for no gain yet.
3. **Should deployed apps use a service identity or act on behalf of the user?** *Recommendation: on behalf of the signed-in user* (delegated token, audience = Botabot server API), with the dashboard granted as its own Entra app registration that the gateway checks by `azp`. Add a service identity (client credentials, app role) only when a headless app needs one.
4. **Where should the dashboard live first?** *Recommendation: locally on the Mac* (Vite dev server with a proxy to `botabot-lab:8083`, MSAL sign-in on `localhost:5173`). Move it into the cluster behind oauth2-proxy only after the kagent UI sign-in design is built, because it reuses that pattern.
5. **Should the existing tools also uppercase tickers** (finding 10)? It is a small behaviour change from the Python goldens. *Recommendation: not in BOT-2.* Do it only for the new operations, and decide separately, so the parity proof stays clean for this work.

---

## Review notes

Reviewed on 2026-12-14 against `connectors/polygon` (`lib.rs`, `face.rs`, `main.rs`, `Cargo.toml`, `Dockerfile`, `parity/`), `lab/cluster/{polygon,exa,kagent-gateway,kagent-auth,egress,github-access}.yaml`, `lab/isolation.sh`, `lab/tofu/main.tf` and the Rust port spec. On the lab the only checks were read-only (gateway pod labels, the `polygon` NetworkPolicies, `kubectl explain`). Changes made to this draft:

1. **Isolation: unauthenticated-route risk (2.2).** A route on the `kagent` Gateway has no auth unless a policy attaches to it (`github-callback` already shows this). Added: the policy goes before the route in the file, a check of its attached status and that it has no unrendered `${...}`, the 401 check run first, and "delete the route if it fails".
2. **Isolation: dashboard token would open kagent (2.2, 5, 7).** The dashboard token's audience is the server API, which `kagent-entra` accepts with a role check only. Added an `azp` client check to `kagent-entra` (desktop + Azure CLI), a manual test (dashboard token → `/agents/` → 403), and MSAL `sessionStorage`.
3. **Isolation: node CIDR bypass (2.1, 2.3, finding 8).** The node-CIDR probe rule on :8081 would have opened `/api/v1/quotes` past Entra. `/healthz` moves to a health-only :8082. It is not in the Service, and it is the only port the node CIDR is admitted to.
4. **Isolation: the NetworkPolicy was untested (2.3, 5).** The sandbox `polygon_direct` check is refused by Substrate before the policy matters. Added an ordinary-pod check (user-approved, with a baseline run before the apply). `polygon_direct` now expects `refused` and also covers :8082.
5. **Isolation: new `tools_gw_http` check (5).** It proves that the gateway sandboxes reach does not route the HTTP face.
6. **Wrong claim: URLRewrite (2.2).** `ReplacePrefixMatch` is invalid on an `Exact` match. Changed to `ReplaceFullPath: /api/v1/quotes`, and added a finite route timeout.
7. **Wrong claim: `azp` uncertainty (2.2).** `main.tf` sets `requested_access_token_version = 2`, so `azp` is present; the read-only confirmation is kept. The reason the desktop client is on the allow-list is now stated, and the Azure CLI is named as the "wrong app" test.
8. **Untestable test (5).** "A token without the role → 403" cannot happen: `app_role_assignment_required = true` means unassigned users get no token. The test was replaced with a note.
9. **Wrong claim: ticker `pattern` (4.1).** No JSON Schema pattern exists today, and adding one to the existing tools would break the non-goal. It now goes on the new types only, with a test that it agrees with `validate()` (`fancy-regex`, since the `regex` crate has no lookahead).
10. **Wrong claim: cost and memory (3.4).** "At most 2 cold calls" was wrong across holidays. Caching parsed `Value` for about 10k rows × 5 dates risked the 256 Mi limit. The cache now holds shaped rows, uses single-flight, never caches a future or today's date, and caches an empty result for yesterday for only 15 min.
11. **Missing mechanism: parity rate limit (3.4).** `parity/run.sh` cannot set `POLYGON_RATE_PER_MIN` today. The edit is now explicit and lands with the limiter. Validation failures and cache hits take no token.
12. **Fragile check (5).** `polygon_grouped_call has:close` would fall at the edge of the probe's 140-character cut. It now uses a fixed date and `jq` to print `close=<n>`.
13. **Ordering bug: drift guard vs allow-list (3.2, 7).** Marking the tool `Allowed` in a code task would fail the drift test, or force a YAML change long before the apply. The tool now ships `Withheld` and is flipped together with the YAML line and the `isolation.sh` expectation (and its "four" → "five" description) in the lab task.
14. **Ordering bug: readiness probe (finding 8, 7).** The probe change now lands with the `:0.4` image and containerPorts, not in a code-only task. Entra (dashboard client ID) now comes before the policy that needs it.
15. **Drift guard extended (1.2, 5).** It also requires that the HTTPRoute's Exact paths equal the HTTP face's routes, and it reads the YAML at test time so the Docker build is unaffected.
16. **Missed finding 11 (1.2, 6).** `POLYGON_API_KEY` is read with `unwrap_or_default`. `Secret::from_env` now refuses a missing or blank key, and a test covers it.
17. **Tasks split (7).** Old 4, 5, 7, 8 and 10 were each several features. They are now ToolSpec / output schemas, rate limiter / grouped core, quotes core / HTTP face, three lab applies (MCP, NetworkPolicy, HTTP face), and dashboard scaffold / sign-in. Each task ends green. Dev images get `:0.4-dev.N` tags, and only the deployed one is `:0.4`.
18. **Smaller test gaps (5).** Added: a cross-host redirect is not followed; an `http` base without the override is refused; an `Authorization` header sent to the face is ignored; 404 for `/mcp` and `/healthz` on :8081; `change_pct` with a zero previous close; the 5-try `NoData` bound. Parity is now required clean through task 6.
19. **Confirmed (no change in substance).** The gateway pod labels `gateway-name: tools` and `kagent` exist, one pod per Gateway. The `polygon` namespace has only egress policies today. `spec.traffic.rateLimit` exists in the v1.8.1 CRD, so the gateway limit is no longer an "if". The code claims in 1.2 and section 6 (redirects, 15 s timeout, unbounded `text()`, startup-only logging, `0.2.0` vs `:0.3`, `:0.2` in the Dockerfile comment, unbounded `limit`, `tcpSocket` probe, the `lists_the_five_tools_with_python_schemas` test) match the code. Vite is bound to localhost.
