# Conversation info: spike result (Task 1)

Run on 2026-12-15 against the lab (agentgateway v1.8.1, kagent 1.0.1), in a throwaway namespace
`spike-meter` that was deleted afterwards. It was run twice: the first run for the fields, then fix
round 1 for slow and dead OTLP endpoints and the filter edge cases. The real `llm` gateway, the `anthropic` route, kagent and
other namespaces weren't changed. Nothing was sent to Anthropic.

## Decision

**`INGEST = otlp`**: agentgateway's access-log OTLP export (`frontend.accessLog.otlp`, protocol
`HTTP`), pushed from the `llm` gateway to `meter :9101` at `/v1/logs`.

Why:

- The default access log already carries the token usage and the validated `jwt.sub` on the same
  record (shown below), and the OTLP export sends the same record, with typed attributes, as it
  happens. So no ext_proc hop is needed, and model calls never wait on `meter`.
- Reading the stdout access log would mean `meter` needs pod-log access in `agentgateway-system`,
  or a sidecar on the gateway. OTLP is a push to one port, which a NetworkPolicy can restrict to
  the `llm` gateway's pods.
- The export's CEL `filter` keeps only usage records, so `meter` never receives 401s, llm-guard
  refusals, upstream errors or `count_tokens` calls.
- A dead or slow `meter` didn't block or slow model calls in the measurements below. Records are
  lost instead.

ext_proc isn't needed, so the fail-open note for ext_proc doesn't apply.

**Filter for Task 6:** `has(llm.inputTokens) || has(llm.outputTokens)` (see "Filter edge cases").

## Setup used

A copy of the `llm` config in `spike-meter`:

- a Gateway `spike-llm` (class `agentgateway`);
- an `AgentgatewayBackend` with `ai.provider.anthropic: {}` plus `host`/`port` overridden to a
  mock Service, and the same `ai.routes` (`/v1/messages: Messages`,
  `/v1/messages/count_tokens: AnthropicTokenCount`). The overridden host was reached over plain
  HTTP, with no TLS settings needed;
- an HTTPRoute;
- `jwtAuthentication` exactly like `llm-actors` (Strict, `x-api-key`, audience `llm-gateway`),
  but with a throwaway issuer and an inline JWKS. The test token's
  `sub = actor/kagent/session-01a2spike-0000-7000-8000-000000000001`;
- a frontend `accessLog` policy on the Gateway: `attributes.add` `meter.sub = jwt.sub`, and
  `otlp {protocol: HTTP, path: /v1/logs, backendRef: Service mock:4318}`.

The mock (python, in-cluster only, namespace egress default-deny plus in-cluster) returned canned
Anthropic Messages replies:

- **JSON**: `usage {input_tokens: 11, output_tokens: 7, cache_read_input_tokens: 1000, cache_creation_input_tokens: 200}`.
- **SSE**: `message_start` with `usage {input_tokens: 13, cache_creation_input_tokens: 300, cache_read_input_tokens: 2000, output_tokens: 1}`, then `message_delta` with `usage {output_tokens: 9}`.
- **count_tokens**: `{"input_tokens": 42}`.

The mock also printed the OTLP bodies it received.

## What the gateway records

Stdout access log, one line per request (the same keys as the OTLP LogRecord attributes):

| Request | Fields |
|---|---|
| No token | `http.status=401 reason=JwtAuth`, no `jwt.sub`, no usage |
| JSON | `jwt.sub=actor/kagent/session-…0001 protocol=llm gen_ai.operation.name=chat gen_ai.request.model=claude-haiku-4-5 gen_ai.response.model=claude-haiku-4-5 gen_ai.response.id=msg_spike_json gen_ai.usage.input_tokens=1211 gen_ai.usage.cache_creation.input_tokens=200 gen_ai.usage.cache_read.input_tokens=1000 gen_ai.usage.output_tokens=7 agw.ai.usage.cost.total=0.000396 agentgateway.user="actor/kagent/session-…0001" meter.sub="actor/kagent/session-…0001"` |
| SSE (`?beta=true`) | same keys; `gen_ai.response.id=msg_spike_sse gen_ai.usage.input_tokens=2313 …cache_creation…=300 …cache_read…=2000 gen_ai.usage.output_tokens=9`, plus `agw.ai.time_to_first_token`, `agw.ai.time_per_output_token` |
| count_tokens | `gen_ai.operation.name=count_tokens`, `url.path=/v1/messages/count_tokens`, **no `gen_ai.usage.*`**, `agw.ai.usage.cost.total=0` |

Findings:

1. **`gen_ai.usage.input_tokens` is the total input**: Anthropic's `input_tokens` plus
   `cache_read_input_tokens` plus `cache_creation_input_tokens` (11+1000+200 = 1211;
   13+2000+300 = 2313). The real `llm` log shows the same pattern. For pricing, `meter` must use
   uncached input = `input_tokens − cache_read − cache_creation`. CEL also has it directly as
   `llm.providerInputTokens` (11, 13), next to `llm.cachedInputTokens`,
   `llm.cacheCreationInputTokens` and `llm.outputTokens` (seen by logging the `llm` object).
2. **Streaming is parsed**: output is the final `message_delta` count (9), not `message_start`'s
   1. Cache counts come from `message_start`.
3. **`jwt.sub` is on the same record** by default, and also as `agentgateway.user`. Custom
   attributes work too (`meter.sub` = `jwt.sub` appeared in stdout and OTLP). Only claims are
   logged. The token never is, and the upstream didn't receive `x-api-key` (header names seen
   upstream: accept, anthropic-version, content-length, content-type, host, user-agent).
4. **count_tokens is distinguishable**: `gen_ai.operation.name=count_tokens`, its own path, and
   no usage fields. It is excluded by `meter` and by the filter below.
5. The gateway prices calls itself (`agw.ai.usage.cost.total`, Haiku 4.5 rates 1 / 5 / 0.1 / 1.25
   $/MTok). That's useful as a cross-check, but `meter` keeps its own price table as planned.
6. **Records arrive batched**: one ExportLogsServiceRequest held all four records, so `meter` must
   go through every LogRecord in it.

## OTLP wire format

- `POST /v1/logs`, `content-type: application/x-protobuf` (OTLP/HTTP protobuf
  `ExportLogsServiceRequest`; the CRD offers only `GRPC` or `HTTP`, no JSON). `meter` needs
  `opentelemetry-proto` (prost) to decode it.
- Resource attributes: `service.name` = gateway name, `k8s.namespace.name`, `k8s.pod.name`, etc.
  Scope name: `agentgateway.access`.
- LogRecord: severity text `INFO` (`ERROR` for the 401), body string `"POST /v1/messages 200"`,
  and attributes with the keys above. Token counts are **intValue**, `jwt.sub` / model / ids are
  stringValue, and `agw.ai.usage.cost.total` is a **stringValue** (`"0.000396"`). Also
  `http.response.status_code` (int), `url.path`, `url.query`, `route`, `gateway`.
- `otlp.filter: has(llm.outputTokens)` worked. With it, the batch held only the two chat records
  (no 401, no count_tokens). `has(llm.inputTokens) || has(llm.outputTokens)` was also checked on
  the OTLP side. It sent the cut, error and abort records, and not the 500s, count_tokens or 401.

## Failure behaviour (measured)

The mock upstream replied in milliseconds. Each row is a batch of sequential requests from one
in-cluster client: 50 JSON and 50 SSE requests, three rounds each. Then 6 clients ran in parallel
with 600 JSON requests each (3,600 calls in about 30 s), to fill the export queue.

| OTLP endpoint | Sequential mean / max | 6 × 600 parallel mean / max | Non-200 |
|---|---|---|---|
| healthy mock (baseline) | 43.6 ms / 62 ms (JSON), 43.1 ms / 49 ms (SSE) | n/a | 0 |
| (a) accepts TCP, never replies | 43.5 ms / 62 ms, 43.1 ms / 50 ms | 45.3 ms / 64 ms | 0 |
| (b) replies after 30 s | 43.6 ms / 57 ms, 43.0 ms / 46 ms | 45.5 ms / 67 ms | 0 |

The slight rise under parallel load matched concurrency, not the endpoint: both bad endpoints
showed the same numbers. So **a dead or slow OTLP endpoint didn't slow or fail model calls.**

What the gateway did:

- **Per-export timeout of 10 s**, with no retry after a timeout: `Export.Failed.DeadlineExceeded
  retries=0 elapsed_ms=10001 "telemetry data will be lost"`. For (b), the mock *received* every
  batch in full, but the gateway gave up at 10 s and counts it as lost. While the endpoint was
  stuck, the gateway sent one batch about every 11 s.
- **Queue bound 2,048 records**. When it's full, new records are dropped without blocking:
  `BatchLogProcessor.LogDroppingStarted "dropped a LogRecord due to queue full"`, logged once, with
  a count only at shutdown. This was seen in both parallel runs.
- When the endpoint is unreachable (the first run, with no listener), the exporter retries 3 times,
  then drops the batch (`Export.Failed.Exhausted retries=3`).

Source (agentgateway v1.8.1 = `b22a72a`, `crates/agentgateway/src/telemetry/log.rs` ~2714-2740).
The access-log OTLP sink is `SdkLoggerProvider::builder().with_batch_exporter(..)` with no custom
config, so the `opentelemetry_sdk` 0.33.1 / `opentelemetry-otlp` 0.33.1 defaults apply:

- `BatchLogProcessor::emit` does a `try_send` into a bounded channel, so it never waits.
- `OTEL_BLRP_MAX_QUEUE_SIZE` = 2048, `OTEL_BLRP_SCHEDULE_DELAY` = 1000 ms,
  `OTEL_BLRP_MAX_EXPORT_BATCH_SIZE` = 512, all read from the environment.
- `OTEL_EXPORTER_OTLP_TIMEOUT` defaults to 10 000 ms.
- Export runs on the processor's own thread and agentgateway's admin runtime, not on the request
  path.

**Setting Task 6 must use:** nothing extra. The access-log OTLP sink is already an async,
bounded, drop-on-full batch exporter, and the CRD has no knob that could make it synchronous. Task 6
must **not** use ext_proc or ext_authz for metering, because those sit on the request path. Two
rules follow for `meter`:

- **Answer `/v1/logs` with 2xx at once** (decode, queue, reply), well under 10 s. Otherwise
  batches it actually received are logged as lost by the gateway.
- **Keep the record small.** Add no extra attributes. The spike's debug attribute holding the
  whole `llm` object made batches of about 1.2 MB.

Optionally, `OTEL_BLRP_MAX_QUEUE_SIZE` could be raised (env on the gateway pod through
`AgentgatewayParameters`) to ride out a longer `meter` restart. That wasn't tested, and isn't
required.

**Loss, not gaps:** records dropped during a `meter` outage never reach `meter`, so it can't count
them as gaps per conversation. Each request is still in the gateway's stdout access log, but only
for as long as the pod keeps its logs (kubelet log rotation, and a pod restart loses them). **No
task reads that log.** A backfill would need a task added for it. Retries after a refused or
failed connection (`retries=3`) could resend a batch that `meter` partly handled, so
de-duplicating on `gen_ai.response.id` is **precautionary**. A duplicate wasn't observed.

## Filter edge cases

The mock produced each case. The table shows the record emitted (stdout and OTLP), whether each
filter is true, and the counts.

| Case | Client saw | Record | `has(llm.outputTokens)` | `has(llm.inputTokens) \|\| has(llm.outputTokens)` | Counts |
|---|---|---|---|---|---|
| (a) upstream 500 (JSON and `stream:true`) | 500 | yes, no `gen_ai.usage.*` | false | false | none |
| (b) SSE: `message_start` (usage) + a text delta, then the connection is cut | 200, curl exit 18 | yes, `error="response body failed: error reading a body from connection"` | true | true | input 2313 (13 uncached + 2000 read + 300 write), output **1** |
| (c) SSE: `message_start` + a delta, then `event: error` (overloaded) | 200 | yes, no `finish_reasons` | true | true | input 2313, output **1** |
| (d) client aborts mid-stream (curl `--max-time 1`, upstream pauses 5 s) | curl exit 28 | yes, `duration=1001ms` | true | true | input 2313, output **1** |
| normal SSE / JSON | 200 | yes | true | true | full counts (output 9 / 7) |

When a stream is cut short, the record keeps `message_start`'s counts. Input and cache are right,
but output is `message_start`'s placeholder (1), not what Anthropic bills for the partial output.
That's a small undercount of output tokens on broken streams, which `meter` can't recover. The two
filters behaved the same here, because `message_start` always carries `output_tokens`.

**Recommended filter for Task 6:** `has(llm.inputTokens) || has(llm.outputTokens)`. It is just as
strict against 401, llm-guard refusals, 5xx and count_tokens, and it still keeps a record whose
provider reported input but no output.

## Config for Task 6 (untested in this exact form)

```yaml
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata: {name: llm-meter, namespace: agentgateway-system}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: llm}]
  frontend:
    accessLog:
      otlp:
        protocol: HTTP
        path: /v1/logs
        filter: has(llm.inputTokens) || has(llm.outputTokens)
        backendRef: {kind: Service, name: meter, namespace: meter, port: 9101}
```

The spike used a same-namespace Service. The cross-namespace `backendRef` may need a
ReferenceGrant in `meter`, so check the policy status. A `backendRef` to a missing Service is
reported in the policy status (`failed to translate access log OTLP backend`). It's a frontend
(Gateway-wide) policy, so it also covers the namer-only route (ruling 7). `meter` must drop
records whose `jwt.sub` isn't `actor/kagent/session-<id>`, because namer's usage comes through
`/internal/naming`, and counting it here too would double count it.

## Session id, contextId, actor `sub`

Already established: delegate-mcp uses kagent `create_session`'s `session.id` as the A2A
`contextId` (preflight S9). The case check, for the person's stored conversations in the app's `fleet.json`
(`resume`):

| `resume` (app) | `jwt.sub` in the `llm` log (last 96 h) |
|---|---|
| `01a27953…` (kagent/assistant) | `actor/kagent/session-01a27953…` (the same full id), 40 lines |
| `01a2797b…` (kagent/assistant) | same form, 20 lines |
| `01a2797f…` (kagent/k8s-helper) | same form, 5 lines |

Both sides are lowercase hyphenated UUIDs, and no `jwt.sub` in that window has an uppercase
letter. Mapping: `context = sub.strip_prefix("actor/kagent/session-")`, lowercased defensively.

## kagent `/mcp`

`tools/list` through the `kagent` gateway, signed in as a lab user. **`rename_session` exists**:

- `rename_session` "Set or clear a Session's display name". Input
  `{session_id: string (Session UUID), name: string (empty clears it)}`, both required, no other
  properties. Output `{session: {id, agent, name, state, operation, failure, created_at, updated_at}}`.
- `get_session` input `{session_id (required), last_turns?: int, max_bytes?: int}`. Output
  `{session: {id, agent, name?, state, …}, total_turns, omitted_turns, truncated, hint, turns[]}`.
- `list_sessions` returns `name` per session, so names set by `rename_session` are readable there.

`rename_session` wasn't called, so no session was renamed.

## Cleanup

After each run, `kubectl delete namespace spike-meter` was run. Afterwards, `kubectl get ns spike-meter` returned
`NotFound`, `kubectl get all -n spike-meter` found no resources, and no Gateway, HTTPRoute,
ReferenceGrant, or agentgateway Backend, Policy or Parameters containing "spike" remains in any
namespace. The spike created no cluster-scoped objects. A check of ClusterRoles,
ClusterRoleBindings, webhook configurations, GatewayClasses and PVs for "spike" found 0.
