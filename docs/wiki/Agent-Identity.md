# Agent identity

Three identities ride along with every prompt:

| Who | Identity | Proven by | Status |
|---|---|---|---|
| The person | Entra user + `Botabot.User` role | Entra sign-in (OIDC + PKCE) | ✅ server / 🔜 at the gateway |
| The agent session | Substrate actor JWT | Substrate's signer, checked by kagent | ✅ |
| The cluster | Kubernetes service account | Anthropic WIF | ✅ |
| The agent, in Entra | Entra **agent identity** | Entra Agent ID | ✅ |

## In the cluster: actor identity ✅

```mermaid
sequenceDiagram
    participant SB as Agent sandbox
    participant EG as Substrate egress gateway
    participant T as MCP server
    participant KC as kagent AgentIdentityService
    SB->>EG: tools/call (no real credential)
    EG->>T: + Bearer actor JWT<br/>sub = actor/{ns}/session-…
    T->>KC: ResolveAgentIdentity(token)
    KC-->>T: agent ns/name, labels (live),<br/>session, config revision
    T-->>SB: answer decided by identity
```

- Turned on per tool server or model: `actorJwt: {audiences: [...]}`.
- The agent never sees the token, so it can't copy or forge it.
- The token names the **session**; kagent maps it to the **agent**, checking signature, session binding and that the agent still exists.
- Labels are read live: relabelling an agent changes what tools allow on the next call.

## In Entra: Agent ID ✅

Built and live (BOT-16, 2026-12-14). One blueprint, `botabot-lab-agents`, and one agent identity
each for `kagent/assistant`, `kagent/mail`, `kagent/probe`, `kagent/delegate-probe` and
`kagent/mail-probe` (`lab/tofu/agents.tf`). The blueprint's credential is `ms-broker`'s SPIRE
JWT-SVID on anvil-lab (`spiffe://lab.anvilruntime.com/ns/mail/sa/ms-broker`, issuer
`https://oidc.lab.anvilruntime.com`), a federated credential, so no secret exists anywhere. (On
the retired Azure VM it was the VM's managed identity, through IMDS.) The blueprint can't be an auth-code client (AADSTS82018), so a separate
link app, `botabot-lab-link` (`lab/tofu/link.tf`), handles the one-time "Connect Microsoft 365"
sign-in. `ms-broker` does the exchange below and hands gateways a finished token; the agent
only ever sees a placeholder. What uses it: mail (`docs/wiki/Mail-Architecture.md`) and agent
delegation, where `ask_agent` passes the caller's own Agent ID token to kagent
(`docs/superpowers/specs/2026-12-14-agent-delegation-design.md`). The sections below describe
the design as built.

Each kagent agent gets an Entra **agent identity**, created from one **agent identity blueprint**
for Botabot. Microsoft services (Graph, WorkIQ) then see *which agent*, and optionally *for whom*.

```mermaid
flowchart TB
    bp[Agent identity blueprint<br/>holds the only credential] --> ai1[Agent identity<br/>kagent/forge]
    bp --> ai2[Agent identity<br/>kagent/k8s-helper]
    fic[Federated credential:<br/>cluster's OIDC issuer] --> bp
```

### Getting a token for an agent (no secret)

```mermaid
sequenceDiagram
    participant SB as Agent sandbox
    participant EG as Egress gateway / broker
    participant KC as kagent
    participant E as Entra token endpoint
    participant G as Microsoft API
    SB->>EG: call Graph (placeholder)
    EG->>KC: actor JWT → which agent?
    KC-->>EG: kagent/forge → agent identity client id
    EG->>E: 1. blueprint: client_credentials<br/>assertion = cluster token<br/>scope = api://AzureADTokenExchange/.default<br/>fmi_path = agent identity
    E-->>EG: T1
    EG->>E: 2. agent identity: client_assertion = T1<br/>scope = Graph
    E-->>EG: agent's token
    EG->>G: call as kagent/forge
```

### Acting for a user (mail, delegation; WorkIQ and files next)

Three steps in `ms-broker`: T1 from the blueprint (with `fmi_path`), then the person's link token redeemed on behalf of the agent identity (`requested_token_use=on_behalf_of`). The result names the agent (`azp`) and the person (`oid`).

```mermaid
flowchart LR
    u[User signs in<br/>to Botabot] --> tc[User token<br/>aud = blueprint]
    tc --> obo[Step 2 + user token<br/>on_behalf_of]
    t1[T1 from blueprint] --> obo
    obo --> tok[Token: agent kagent/forge<br/>acting for user]
```

### What it takes

| Need | How |
|---|---|
| Agent ID in the tenant | Blueprint + one agent identity per kagent agent (admin roles; currently preview) |
| Mapping | kagent agent → agent identity client id (e.g. an annotation on the Agent) |
| Credential with no secret | Blueprint federated credential trusting the cluster's OIDC issuer; Entra must reach the issuer's public keys (EKS: public already; lab: publish them) |
| Exchange outside the sandbox | A broker at the gateway does both token steps; the agent sees only a placeholder |
| User delegation | Botabot requests a user token for the blueprint and hands it to the broker for the session |
| Consent | Delegated permissions pre-authorized on the blueprint (agent identities can't run interactive consent) |

**Still open:** which further Microsoft APIs (WorkIQ, files) and permissions to add after mail.

References: Microsoft Learn: [Agent identities](https://learn.microsoft.com/en-us/entra/agent-id/agent-identities),
[On-behalf-of flow](https://learn.microsoft.com/en-us/entra/agent-id/agent-on-behalf-of-oauth-flow),
[Blueprint credentials](https://learn.microsoft.com/en-us/entra/agent-id/manage-agent-blueprint).
