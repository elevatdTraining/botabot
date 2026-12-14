# Inference gateway

How agentgateway serves models to Botabot, and what else it could do. The lab runs agentgateway
**v1.8.1** (controller and proxies, checked live). Doc links below point at agentgateway.dev's
`kubernetes/latest` pages, which may be newer than 1.8.1. Every field named in the examples
was checked against the lab's installed CRDs with `kubectl explain`. Nothing marked *example*
is applied.

## What it's for

Clients send model requests to the gateway and never talk to the provider directly. That gives
one place to:

- **Hold the credential.** No API key exists anywhere else.
- **Check callers.** Decide who may call it.
- **Apply policy.** Block tools, guard prompts, pin or alias models.
- **Set limits.** Requests and tokens, per caller.
- **Audit.** Every call is logged and its tokens are counted.
- **Swap providers.** Move between Anthropic, Bedrock, Vertex or a local model without
  changing any client.

## What runs today

```
kagent agent / Claude Code sandbox
  │  POST /v1/messages, placeholder key
  ▼
Gateway llm (agentgateway-system, :8080)          ← HTTPRoute anthropic
  │  AgentgatewayPolicy llm-guard: extAuth → llm-guard Service, body included, FailClosed
  │  AgentgatewayBackend anthropic: replaces the key with Bearer <WIF token>
  ▼
api.anthropic.com
```

- **Callers.** kagent `ModelConfig`s point at
  `http://llm.agentgateway-system.svc.cluster.local:8080`: `claude-via-agentgateway`
  (claude-haiku-4-5) and `claude-coder` (claude-sonnet-5-5). They hold only the placeholder
  Secret `agentgateway-placeholder`.
- **Backend.** `AgentgatewayBackend/anthropic` uses `provider.anthropic: {}`, so the model is
  whatever each request asks for. `routes` passes Anthropic's native API through:
  `/v1/messages: Messages` and `/v1/messages/count_tokens: AnthropicTokenCount`. Without that,
  the gateway would answer in OpenAI's format, which kagent can't read.
- **Credential (WIF).** The `anthropic-wif` Deployment runs as ServiceAccount
  `anthropic-wif`. It gets a 10-minute projected Kubernetes token with audience
  `https://api.anthropic.com` and exchanges it at `/v1/oauth/token` (a jwt-bearer grant under a
  federation rule in the Claude Console) for a short-lived `sk-ant-oat01-…` token. It writes
  that token to Secret `anthropic-wif-token` and renews it at two-thirds of its lifetime. The
  backend's `policies.auth.secretRef` reads that Secret. See [Inference](Inference).
- **What's blocked.** `llm-guard` refuses:
  - server-side tools: `web_search_*`, `web_fetch_*`, `code_execution_*`, and the
    `mcp_servers` connector;
  - every path other than the messages endpoints, such as `/v1/messages/batches`.

  If `llm-guard` is down, or a body is over 32 MiB, the request is refused. Claude Code's
  managed settings (`claude-locked`) also remove WebSearch and WebFetch. See
  [Isolation](Isolation).
- **Known gap.** Callers aren't authenticated. Any pod in the cluster can call `llm`, and no
  per-caller limits exist yet.

## Adding a model or a new consumer

**Another Anthropic model needs no gateway change.** The backend doesn't pin a model, so add a
kagent `ModelConfig` like `claude-coder` with a different `model:`. To give clients stable
names, add `modelAliases` to the backend's `policies.ai` (for example `fast: claude-haiku-4-5`).

**A new consumer outside the cluster** (a laptop app, or Claude Code with
`ANTHROPIC_BASE_URL`) should get its own Gateway, so in-cluster traffic stays as it is and this
door requires a key. *Example, not applied:*

```yaml
# EXAMPLE ONLY, not applied. A keyed door to the same Anthropic backend.
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: llm-tailnet, namespace: agentgateway-system}
spec:
  gatewayClassName: agentgateway
  listeners:
    - {name: http, port: 8080, protocol: HTTP, allowedRoutes: {namespaces: {from: Same}}}
---
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: anthropic-tailnet, namespace: agentgateway-system}
spec:
  parentRefs: [{name: llm-tailnet}]
  rules:
    - backendRefs:
        - {group: agentgateway.dev, kind: AgentgatewayBackend, name: anthropic}
---
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata: {name: llm-tailnet, namespace: agentgateway-system}
spec:
  targetRefs:
    - {group: gateway.networking.k8s.io, kind: HTTPRoute, name: anthropic-tailnet}
  traffic:
    apiKeyAuthentication:          # reads "Authorization: Bearer <key>" by default
      mode: Strict
      configMapSelector:
        matchLabels: {agentgateway.dev/apikey: "true"}
    rateLimit:
      local:
        - {tokens: 200000, unit: Hours, key: apiKey.user_id}   # per key, per proxy replica
    extAuth:                       # same llm-guard as the in-cluster route
      backendRef: {kind: Service, name: llm-guard, namespace: llm-guard, port: 8080}
      failureMode: FailClosed
      forwardBody: {maxSize: 33554432}
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: llm-tailnet-keys
  namespace: agentgateway-system
  labels: {agentgateway.dev/apikey: "true"}
data:
  sam-laptop: |
    {"keyHash": "sha256:<hex of the key>", "metadata": {"user_id": "sam-laptop"}}
```

On the laptop:

```sh
export ANTHROPIC_BASE_URL=https://llm.<tailnet>.ts.net
export ANTHROPIC_AUTH_TOKEN=<the raw key>   # sent as Authorization: Bearer
```

Things to check before applying it:

- llm-guard's `ReferenceGrant` already admits any `AgentgatewayPolicy` in `agentgateway-system`,
  so the new policy can call it.
- **Unverified:** that the gateway strips the caller's key before the backend adds the WIF
  token.
- **Unverified:** that Claude Code works with only the two messages routes. agentgateway's
  Claude Code guide adds `'*': Passthrough`, which would widen what reaches Anthropic.
  llm-guard would still refuse other paths, but test it.

Docs: [Anthropic provider](https://agentgateway.dev/docs/kubernetes/latest/llm/providers/anthropic/),
[Claude Code client](https://agentgateway.dev/docs/kubernetes/latest/integrations/llm/clients/claude-code/),
[virtual keys](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/cost-controls/virtual-keys/),
[model aliasing](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/alias/).

## Beyond Anthropic direct

- **Claude on Bedrock or Vertex.** Both providers are in the lab's CRD (`bedrock`, `vertexai`),
  and agentgateway's docs say both accept `/v1/messages` for Claude. Bedrock needs AWS
  credentials (a `policies.auth.aws` Secret, or workload identity). Vertex needs a GCP key or
  service account. Neither fits the keyless WIF setup: you'd need AWS or GCP federation from
  this cluster's issuer. That's possible but not done.
- **Failover.** Replace `provider` with `ai.groups`, a list of groups each holding
  `providers`. The first group is preferred. Providers in a group are load-balanced, and when
  every provider in a group is evicted, requests move to the next group. A 5xx or a connection
  failure evicts a provider for 3s with backoff. A 429 counts only if a health policy's
  `unhealthyCondition` says so. Anthropic first, then Bedrock Claude, is realistic once Bedrock
  credentials exist.
  [Failover](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/failover/)
- **Self-hosted open models.** Run Ollama or vLLM-CPU in a pod. Point a backend at it with
  `provider.openai` plus `host`/`port`/`path` (`/v1/chat/completions`).
  [Ollama guide](https://agentgateway.dev/docs/kubernetes/latest/integrations/llm/providers/ollama/)
  - **Be realistic about the VM.** It has 8 vCPUs, 31 GiB RAM and no GPU (`nvidia-smi`
    absent). That's enough for small quantized models (roughly 1–8B parameters, a few to maybe
    ~10 tokens/s). It's good for classification, cheap summaries, or testing the gateway. It
    can't replace Claude for agent or coding work.
  - **Format mismatch.** These models speak OpenAI chat-completions, while kagent's Claude
    runtimes speak Anthropic Messages. So a local model would serve an OpenAI-format kagent
    `ModelConfig`, not a drop-in for `claude-locked`. The docs suggest a `custom` provider for
    exposing messages-format too. **Unverified.**

## Per-caller identity, limits, cost, Tailscale

- **Identity.**
  - **People:** use API keys (above), or `jwtAuthentication` with Entra, as `kagent-entra`
    already does on the `kagent` route.
  - **Agents:** the planned fix is `actorJwt` on model configs, enforced at `llm`. See
    [Agent config](Agent-Config).
- **Token limits.** `rateLimit.local` with `tokens` and a CEL `key` works without extra
  services. Keys include `jwt.sub`, `apiKey.user_id` and `llm.requestModel`. Each proxy
  replica keeps its own counters, which is fine with one replica. Shared budgets need
  `rateLimit.global` and an external rate-limit service.
  [Rate limits](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/rate-limit/)
- **Cost and audit.**
  - The metric `agentgateway_gen_ai_client_token_usage` is labelled with
    `gen_ai_token_type`, `gen_ai_request_model`, `gen_ai_response_model`, and `user_id` when
    API keys are in use. It's on proxy port 15020 at `/metrics`.
  - Access logs carry `gen_ai.usage.input_tokens` and `gen_ai.usage.output_tokens`:
    `kubectl -n agentgateway-system logs deploy/llm`.
  - The docs describe a cost catalog and budgets.
    [Observability](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/observability/),
    [cost controls](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/cost-controls/).
    **Unverified** that these work in 1.8.1.
- **Prompt guards.** `policies.ai.promptGuard` on the backend takes `request`/`response`
  lists: regex with built-in PII patterns (Mask/Reject), webhook, and OpenAI, Bedrock, Google
  or Azure moderation. They add to llm-guard and don't replace it.
  [Guardrails](https://agentgateway.dev/docs/kubernetes/latest/documentation/llm/guardrails/overview/)
- **Tailscale.**
  - `https://agentgateway.snowy-geological.ts.net` is the `llm` gateway's **admin UI**, not
    inference. It's a tailnet Service, `svc:agentgateway`, that `tailscale serve` on the VM
    sends to `127.0.0.1:15001`.
  - To expose inference, add an Ingress like `tailscale-ui.yaml` (`ingressClassName:
    tailscale`, `tailscale.com/tags: tag:botabot-lab`, no Funnel ever) in front of Service
    `llm-tailnet` port 8080. Grant only your login to `tag:botabot-lab` in
    `infra/tailnet/policy.hujson`.

**Security caveat.** An inference endpoint spends money. Whoever reaches it can use the lab's
Anthropic budget under the WIF service account. Never put the unauthenticated `llm` gateway on
the tailnet. Only expose a door that requires a key or token, has a token limit, and keeps
llm-guard in front. Keep the tailnet grant owner-only as a second layer, not the only one.
