# Agent config

> ✅ Now running: `assistant` (Exa + `ask_agent` to Forge) and `forge` (the coding agent, on `claude-forge`), both on Claude Code
> harness; Exa behind the `tools` gateway; `llm-guard` at the model gateway. See
> `lab/cluster/assistant.yaml`, `exa.yaml`, `llm-guard.yaml`, `claude-locked.yaml`.

One coding agent, wired for model access, tools, identity and egress. Fields are kagent 1.0
(`api.kagent.dev/v1alpha3`) and agentgateway (`agentgateway.dev/v1alpha1`).
✅ = running in the lab · 🔜 = planned.

```mermaid
flowchart LR
    agent[Agent forge] --> tpl[AgentTemplate forge]
    agent --> h[Harness claude-default]
    agent --> ep[EgressPolicy github-via-gateway]
    ep --> gw[agentgateway git: two orgs, App tokens]
    tpl --> mc[ModelConfig claude-coder]
    tpl --> mcp1[RemoteMCPServer whoami]
    tpl --> mcp2[RemoteMCPServer github]
    tpl --> sk[Skills from git]
```

## Model: through agentgateway

```yaml
apiVersion: api.kagent.dev/v1alpha3
kind: ModelConfig
metadata:
  name: claude-coder
  namespace: kagent
spec:
  provider: Anthropic
  model: claude-sonnet-5-5
  anthropic:
    baseUrl: http://llm.agentgateway-system.svc.cluster.local:8080   # ✅ never Anthropic directly
  # ✅ the session's own identity, so the gateway knows which agent is calling
  actorJwt:
    audiences: [llm-gateway]
    expirationSeconds: 900
```

✅ The gateway insists on that identity (`lab/cluster/llm-actors.yaml`). kagent puts the token in
`x-api-key`, so the policy reads it from there; the JWKS is fetched through a backend that trusts
Substrate's CA:

```yaml
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata:
  name: llm-actors
  namespace: agentgateway-system
spec:
  targetRefs:
    - {group: gateway.networking.k8s.io, kind: HTTPRoute, name: anthropic}
  traffic:
    jwtAuthentication:
      mode: Strict
      location: {header: {name: x-api-key}}
      providers:
        - issuer: https://idp.ate-system.svc          # Substrate's actor issuer
          audiences: [llm-gateway]
          jwks:
            remote:
              backendRef: {group: agentgateway.dev, kind: AgentgatewayBackend, name: ate-idp}
              jwksPath: /openid/v1/jwks
```

## Tools: allow-listed, identity attached

```yaml
apiVersion: api.kagent.dev/v1alpha3
kind: RemoteMCPServer
metadata:
  name: github                                           # 🔜 in-cluster GitHub MCP server
  namespace: kagent
spec:
  description: GitHub, behind agentgateway
  protocol: STREAMABLE_HTTP
  url: http://mcp.agentgateway-system.svc.cluster.local:8080/github/mcp
  actorJwt:                                              # each call carries the session identity
    audiences: [github-mcp, kagent-agent-info]
    expirationSeconds: 900
```

## The template: behaviour, tools, skills

```yaml
apiVersion: api.kagent.dev/v1alpha3
kind: AgentTemplate
metadata:
  name: forge
  namespace: kagent
spec:
  description: Writes, runs and fixes code in its own sandboxed workspace.
  modelConfig:
    name: claude-coder
  systemPrompt: |
    You are a careful software engineer. Work in /data/workspace; run what you change.
  tools:
    - mcp:                                               # ✅ identity demo
        server: {kind: RemoteMCPServer, name: whoami}
    - mcp:                                               # 🔜
        server: {kind: RemoteMCPServer, name: github}
        tools:                                           # allow-list: nothing else is exposed
          - get_file_contents
          - search_code
          - list_pull_requests
          - create_pull_request
        requireApproval: true                            # a person approves each call
  skills:                                                # 🔜 team conventions as Agent Skills
    - name: our-pr-style
      source:
        git:
          url: https://github.com/<org>/agent-skills
          commit: <sha>                                  # pinned
        path: skills/pr-style
```

## The agent: who it is, where it runs, what it may reach

```yaml
apiVersion: api.kagent.dev/v1alpha3
kind: Agent
metadata:
  name: forge
  namespace: kagent
  labels:
    botabot.dev/kind: coding                             # ✅ tools decide by this, live
  annotations:
    botabot.dev/entra-agent-id: <agent identity client id>   # 🔜 Entra Agent ID mapping
spec:
  template:
    ref: {name: forge}
  harnessRef:
    name: claude-default                                 # ✅ Claude Code in gVisor
  egressPolicyRefs:
    - name: github-via-gateway                           # ✅
---
# ✅ GitHub only through agentgateway: the sandbox can't resolve github.com at all.
apiVersion: api.kagent.dev/v1alpha3
kind: EgressPolicy
metadata:
  name: github-via-gateway
  namespace: kagent
spec:
  destinations:
    - origin: http://git.agentgateway-system.svc.cluster.local:8080
```

The `git` gateway routes `/<org>/…` for allowed organizations only (anything else: `route not
found`) and adds that org's GitHub App token, minted hourly with contents and pull-request
access. The agent never holds a credential. Full manifests: `lab/cluster/github-access.yaml`.

## What each piece controls

| Concern | Where |
|---|---|
| Which model, via which gateway | `ModelConfig` |
| Which tools, which of their functions, approvals | `AgentTemplate.tools` |
| Who the agent is to tools | `actorJwt` on `RemoteMCPServer` / `ModelConfig` + `Agent` labels |
| What the sandbox can reach, with what credential | `EgressPolicy` (+ the harness's grants) |
| Which GitHub orgs and repos | `git` gateway routes + each org's GitHub App installation |
| Runtime and isolation | `Harness` (`claude-default`, gVisor) |
