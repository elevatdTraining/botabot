# Conversation info: spike result (Task 1)

Run on 2026-12-15 against the lab (agentgateway v1.8.1, kagent 1.0.1), in a throwaway namespace
`spike-meter` that was deleted afterwards. The real `llm` gateway, the `anthropic` route, kagent and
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
  refusals or `count_tokens` calls.

ext_proc isn't needed, so the fail-open note for ext_proc doesn't apply. OTLP is fail-open by
construction (see "Failure behaviour").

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
  (no 401, no count_tokens).

## Failure behaviour

With the OTLP backend unreachable, model calls still returned 200, because export is an async
batch. The gateway logged `opentelemetry-otlp Export.Failed.Exhausted … retries=3 "OTLP export
exhausted retries - telemetry data will be lost"`. So a `meter` outage loses those records
silently from `meter`'s point of view. It can't count a gap it never received. The stdout access
log still has every record, so it's the audit and backfill source. Retries may resend a batch, so
`meter` should de-duplicate on `gen_ai.response.id`.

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
        filter: has(llm.outputTokens)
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
`contextId` (preflight S9). The case check, for sam's stored conversations in `fleet.json`
(`resume`):

| `resume` (app) | `jwt.sub` in the `llm` log (last 96 h) |
|---|---|
| `01a27953-973e-7175-a5e7-65a967db236d` (kagent/assistant) | `actor/kagent/session-01a27953-973e-7175-a5e7-65a967db236d`, 40 lines |
| `01a2797b-e62d-7dcc-8dbc-dd4281e0b977` (kagent/assistant) | same form, 20 lines |
| `01a2797f-56bf-7da8-a5f2-a0bfebd6472f` (kagent/k8s-helper) | same form, 5 lines |

Both sides are lowercase hyphenated UUIDs, and no `jwt.sub` in that window has an uppercase
letter. Mapping: `context = sub.strip_prefix("actor/kagent/session-")`, lowercased defensively.

## kagent `/mcp`

`tools/list` through the `kagent` gateway with sam's token. **`rename_session` exists**:

- `rename_session` "Set or clear a Session's display name". Input
  `{session_id: string (Session UUID), name: string (empty clears it)}`, both required, no other
  properties. Output `{session: {id, agent, name, state, operation, failure, created_at, updated_at}}`.
- `get_session` input `{session_id (required), last_turns?: int, max_bytes?: int}`. Output
  `{session: {id, agent, name?, state, …}, total_turns, omitted_turns, truncated, hint, turns[]}`.
- `list_sessions` returns `name` per session, so names set by `rename_session` are readable there.

`rename_session` wasn't called, so no session of sam's was renamed.

## Cleanup

`kubectl delete namespace spike-meter` was run. Afterwards, `kubectl get ns spike-meter` returned
`NotFound`, `kubectl get all -n spike-meter` found no resources, and no Gateway, HTTPRoute or
agentgateway Backend or Policy containing "spike" remains in any namespace.
