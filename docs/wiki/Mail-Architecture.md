# Mail over Graph: architecture

**Status:** live, 2026-12-14, on Entra Agent ID (BOT-16): the mail agent reads mail as its own agent identity, for the person. Build plans: `docs/superpowers/plans/2026-12-14-mail-over-graph.md` and `2026-12-14-agent-delegation.md`. A PDF of this page is in `docs/wiki/Mail-Architecture.pdf`.

A dedicated `mail` agent reads the signed-in person's own Outlook mail. It can only read, only that person's mailbox, and nothing in its sandbox ever holds a credential. Other agents (the assistant, `probe`) reach it only through `ask_agent` (see `docs/superpowers/specs/2026-12-14-agent-delegation-design.md`).

## The pieces

```mermaid
flowchart LR
  classDef ext fill:#eef3ff,stroke:#5470c6,color:#1b2a4e
  classDef gw fill:#fff4e0,stroke:#d48806,color:#3d2600
  classDef ours fill:#e8f7ee,stroke:#2f9e5b,color:#0f3d22
  classDef sbx fill:#fdecec,stroke:#c94a4a,color:#4a1010

  subgraph Mac["Your Mac"]
    App["Botabot app"]
    Link["Connect Microsoft 365<br/>(app or mail-link.sh)<br/>+ browser"]
  end

  subgraph VM["anvil-lab (EKS) · Tailscale only"]
    KGW["kagent gateway<br/>(Entra-checked)"]:::gw
    subgraph KA["kagent"]
      Ctl["kagent<br/>controller"]
      Agent["mail agent<br/>(gVisor sandbox)"]:::sbx
      Egress["Substrate<br/>egress"]
    end
    MGW["mail gateway"]:::gw
    subgraph MAIL["mail"]
      Broker["ms-broker"]:::ours
      Conn["mail-mcp"]:::ours
    end
  end

  subgraph Cloud["Microsoft"]
    Entra["Entra ID"]:::ext
    Graph["Graph"]:::ext
    Box[("mailboxes")]:::ext
  end

  App -- 1 --> KGW
  KGW --> Ctl --> Agent
  Link -- 2 --> KGW -- 2 --> Broker
  Link -. 3 .-> Entra
  Agent -- 4 --> Egress -- 4 --> MGW
  MGW -- 5 --> Broker
  Broker -- 6 --> Ctl
  Broker -- 7 --> Entra
  MGW -- 8 --> Conn -- 9 --> Graph --> Box
```

1. You chat with the `mail` agent from the Botabot app, signed in with Entra.
2. Once per person: "Connect Microsoft 365" goes through the kagent gateway to `ms-broker`.
3. You sign in to Entra in the browser (auth code + PKCE) as the link app `botabot-lab-link`; the broker keeps your refresh token. (The Agent ID blueprint can't be an auth-code client, AADSTS82018, so the link app is.)
4. The agent's tool call leaves the sandbox through Substrate egress, which adds the session's actor token, to the `mail` gateway.
5. The gateway strips any `x-user-assertion` and asks the broker (ext_authz) whose session this is.
6. The broker asks kagent which person created the session and which agent is calling.
7. The broker does the Agent ID exchange itself: its SPIRE JWT-SVID (`spiffe://lab.anvilruntime.com/ns/mail/sa/ms-broker`, federated on the blueprint) gets a blueprint token T1 with `fmi_path` naming the agent identity, then the broker redeems that person's link for a Graph token as that agent (on-behalf-of). It hands the gateway a finished Graph token.
8. The gateway checks the tool against the allow-list and calls `mail-mcp` with only that Graph token. It does no exchange of its own.
9. `mail-mcp` accepts only Graph-audience tokens, reads `/me/...` from Graph and returns capped plain text, marked untrusted.

| Piece | Holds | Can reach |
|---|---|---|
| `mail` agent sandbox | nothing secret (a placeholder header at most) | the `mail` gateway only; no internet, no DNS for Microsoft |
| Substrate egress | signs a short-lived actor token for the session | the `mail` gateway origin |
| `mail` gateway | no credential: the broker's finished Graph token passes through | the broker's `:8081`, `mail-mcp` |
| `ms-broker` | each person's refresh token for the link app (Kubernetes Secrets in `mail`); the only workload whose SPIRE JWT-SVID the blueprint trusts (the blueprint credential, no secret) | kagent, `login.microsoftonline.com`, SPIRE's Workload API (spiffe-helper sidecar) |
| `mail-mcp` | nothing: it uses the Graph token on each request and forgets it | `graph.microsoft.com` |

## Linking Microsoft 365 (once per person)

```mermaid
sequenceDiagram
  autonumber
  actor P as Person (sam@)
  participant S as Botabot / mail-link.sh
  participant K as kagent gateway
  participant B as ms-broker :8080
  participant E as Entra ID
  P->>S: link my mail
  S->>K: POST /link/m365 (Botabot token)
  K->>B: token checked by the gateway
  B->>B: verify again, note oid, make state + PKCE (10 min, single use)
  B-->>S: authorize URL
  S->>E: browser opens the URL, person signs in
  E->>K: GET /link/m365/callback?code&state (tailnet URL)
  K->>B: no Entra token, guarded by state
  B->>E: redeem code as the link app (managed-identity credential + PKCE verifier)
  E-->>B: access token (aud = blueprint) + refresh token
  B->>B: token oid must equal the oid that started the link
  B->>B: store refresh token as Secret mail-link-<hash(oid)>
  B-->>P: "Microsoft 365 connected. You can close this tab."
```

Signing in as a different account than the one that started the link stores nothing (step 11), which closes the account-binding gap the git-broker review found.

## Reading mail (every tool call)

```mermaid
sequenceDiagram
  autonumber
  participant A as mail agent (sandbox)
  participant X as Substrate egress
  participant G as mail gateway
  participant B as ms-broker :8081
  participant E as Entra ID
  participant C as mail-mcp
  participant M as Graph
  A->>X: tools/call list_messages (placeholder auth)
  X->>G: + Authorization: Bearer <actor token for this session>
  G->>G: PreRouting: drop any x-user-assertion the caller sent
  G->>B: ext_authz (Authorization only)
  B->>B: actor token → kagent: session, agent, creator oid
  B->>E: 1. SPIRE JWT-SVID → T1 for the blueprint, fmi_path = this agent identity
  B->>E: 2. agent identity + T1 + the person's link token (OBO), scope Graph Mail.Read
  E-->>B: Graph token as kagent/mail for that person (cached)
  B-->>G: 200 + Authorization: Bearer <Graph token>
  G->>G: allow-list: list_messages, get_message, search_messages
  G->>C: Authorization: Bearer <Graph token>
  C->>M: GET /v1.0/me/mailFolders/inbox/messages?$top≤25
  M-->>C: messages
  C-->>A: plain text, capped, marked untrusted
```

When it fails, the agent is told what to do: an unlinked person gets "hasn't connected Microsoft 365"; an expired link gets "connect again"; a tool outside the allow-list gets "unknown resource".

## Read-only and one-person-only, layer by layer

| Layer | What it stops | Enforced by |
|---|---|---|
| Consent | any token that can send, move or delete mail | Entra: only the `mail` and `mail-probe` agent identities hold a Graph grant, delegated `Mail.Read` (admin-consented); no application permissions. The old `botabot-lab-mail` app is deleted |
| Delegated scope | reading anyone else's mailbox | Graph: delegated `Mail.Read` covers only the signed-in user's mailbox |
| Tool surface | write, send, attachment or other-user calls | `mail-mcp` has no such tools and no user, mailbox or URL argument; IDs and search text are validated; it sends only Graph-audience tokens to Graph |
| Gateway allow-list | tools the server offers but we haven't approved (`list_folders`) | `mail` gateway `mcp.authorization` |
| Identity | an agent acting for the wrong person or as the wrong agent | the broker maps session → creator and calling agent via kagent, uses only that person's link, and exchanges as that agent's identity. Only `kagent/mail` and `kagent/mail-probe` get mail tokens |
| Forgery | a caller supplying its own assertion | the gateway strips `x-user-assertion` before ext_authz |
| Network | skipping the gateway, or mail leaving the sandbox | NetworkPolicies (only the `mail` gateway reaches `mail-mcp` and broker `:8081`); egress lockdown; the `mail` agent has no other tools and no egress grants |
| Content | prompt injection in email | bodies as capped plain text marked untrusted; the agent's prompt; nothing to send data out with |

`lab/isolation.sh` checks each of these; the delegation and confirmation checks are in `docs/wiki/Isolation.md`.

Other routes: the broker still serves the pre-Agent-ID `/mail/link`, `/mail/status`, `/mail/unlink` and `/mail/callback` paths as aliases of `/link/m365/...`. `/mail/callback` is not published: the `kagent` gateway has no route for it (`lab/cluster/kagent-gateway.yaml`); the aliases are legacy and can be removed.

## Gateway OBO spike (agentgateway v1.8.1, 2026-12-14)

Historical: the first design did the OBO exchange in the mail gateway. It now happens in `ms-broker` (Agent ID, three steps), and the gateway no longer exchanges anything. The spike's findings about ext_authz, header stripping and forgery still hold. The chain was proven in a throwaway namespace with a mock broker and a mock token endpoint:

- Route-level `extAuth` runs first; the backend's `auth.oauthTokenExchange` runs after it and sees headers ext_authz added.
- With `subjectToken.source.header`, the gateway strips that header before the backend. With `source.expression` it **leaks** to the backend: use `header`.
- Exchanged tokens are cached per subject token; failures are not cached.
- **Forgery:** if ext_authz answers 200 without the header, a client-sent `x-user-assertion` is exchanged. A Gateway-level `traffic.phase: PreRouting` `transformation.request.remove` closes it (route-level `headerModifiers` runs too late and deletes ext_authz's header).
- IdP errors are masked: 4xx → `400 invalid request`, 5xx or unreachable → `502`. The broker therefore reports link problems itself, before the exchange.
- `allowedRequestHeaders` replaces the default list (`Authorization` only), so list `authorization` explicitly.
- CEL literals in `additionalParams` need inner quotes: `'"on_behalf_of"'`.

The working YAML from the spike:

```yaml
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayBackend
metadata: {name: echo-obo, namespace: obo-spike}
spec:
  static: {host: echo.obo-spike.svc.cluster.local, port: 8080}
  policies:
    auth:
      oauthTokenExchange:
        grantType: JwtBearer
        backendRef: {kind: Service, name: token, port: 8080}   # or url: https://login.microsoftonline.com
        path: /tenant-id/oauth2/v2.0/token
        subjectToken:
          source:
            header: {name: x-user-assertion}
          tokenType: Jwt
        scopes: ["api://downstream/.default"]
        additionalParams:
          requested_token_use: '"on_behalf_of"'
        clientAuth:
          clientId: spike-client-id
          method: ClientSecretPost
          secretRef: {name: obo-client}           # key clientSecret
---
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata: {name: obo-extauth, namespace: obo-spike}
spec:
  targetRefs:
  - {group: gateway.networking.k8s.io, kind: HTTPRoute, name: obo}
  traffic:
    extAuth:
      backendRef: {kind: Service, name: authz, port: 8080}
      failureMode: FailClosed
      http:
        allowedRequestHeaders: [x-session]
        allowedResponseHeaders: [x-user-assertion]
---
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata: {name: obo-strip, namespace: obo-spike}
spec:
  targetRefs:
  - {group: gateway.networking.k8s.io, kind: Gateway, name: obo}
  traffic:
    phase: PreRouting
    transformation:
      request:
        remove: [x-user-assertion]
```
