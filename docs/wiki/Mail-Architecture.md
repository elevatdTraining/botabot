# Mail over Graph: architecture

**Status:** design, 2026-12-14. Build plan: `docs/superpowers/plans/2026-12-14-mail-over-graph.md`. A PDF of this page is in `docs/wiki/Mail-Architecture.pdf`.

A dedicated `mail` agent reads the signed-in person's own Outlook mail. It can only read, only that person's mailbox, and nothing in its sandbox ever holds a credential.

## The pieces

```mermaid
flowchart LR
  classDef ext fill:#eef3ff,stroke:#5470c6,color:#1b2a4e
  classDef gw fill:#fff4e0,stroke:#d48806,color:#3d2600
  classDef ours fill:#e8f7ee,stroke:#2f9e5b,color:#0f3d22
  classDef sbx fill:#fdecec,stroke:#c94a4a,color:#4a1010

  subgraph Mac["Your Mac"]
    App["Botabot app"]
    Link["mail-link.sh<br/>+ browser"]
  end

  subgraph VM["botabot-lab VM · kind · Tailscale only"]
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
  MGW -- 8 --> Entra
  MGW -- 9 --> Conn -- 10 --> Graph --> Box
```

1. You chat with the `mail` agent from the Botabot app, signed in with Entra.
2. Once per person: link your mailbox through the kagent gateway to `ms-broker`.
3. You sign in to Entra in the browser (auth code + PKCE); the broker keeps your refresh token.
4. The agent's tool call leaves the sandbox through Substrate egress, which adds the session's actor token, to the `mail` gateway.
5. The gateway strips any `x-user-assertion` and asks the broker (ext_authz) whose session this is.
6. The broker asks kagent which person created the session.
7. The broker uses that person's refresh token to get a mail-app token, and hands it to the gateway.
8. The gateway checks the tool against the allow-list, then exchanges the mail-app token for a Graph `Mail.Read` token (OBO).
9. The gateway calls `mail-mcp` with only the Graph token.
10. `mail-mcp` reads `/me/...` from Graph and returns capped plain text, marked untrusted.

| Piece | Holds | Can reach |
|---|---|---|
| `mail` agent sandbox | nothing secret (a placeholder header at most) | the `mail` gateway only; no internet, no DNS for Microsoft |
| Substrate egress | signs a short-lived actor token for the session | the `mail` gateway origin |
| `mail` gateway | the mail app's client secret (for OBO); exchanged Graph tokens, cached per person | the broker's `:8081`, `mail-mcp`, `login.microsoftonline.com` |
| `ms-broker` | each person's refresh token for the mail app (Kubernetes Secrets in `mail`) | kagent, `login.microsoftonline.com` |
| `mail-mcp` | nothing: it uses the Graph token on each request and forgets it | `graph.microsoft.com` |

## Linking a mailbox (once per person)

```mermaid
sequenceDiagram
  autonumber
  actor P as Person (sam@)
  participant S as mail-link.sh / Botabot
  participant K as kagent gateway
  participant B as ms-broker :8080
  participant E as Entra ID
  P->>S: link my mail
  S->>K: POST /mail/link (Botabot token)
  K->>B: token checked by the gateway
  B->>B: verify again, note oid, make state + PKCE (10 min, single use)
  B-->>S: authorize URL
  S->>E: browser opens the URL, person signs in
  E->>K: GET /mail/callback?code&state (tailnet URL)
  K->>B: no Entra token, guarded by state
  B->>E: redeem code (client secret + PKCE verifier)
  E-->>B: mail-app access token + refresh token
  B->>B: token oid must equal the oid that started the link, role Botabot.Mail
  B->>B: store refresh token as Secret mail-link-<hash(oid)>
  B-->>P: "Mail linked. You can close this tab."
```

Signing in as a different account than the one that started the link stores nothing (step 12), which closes the account-binding gap the git-broker review found.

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
  B->>E: refresh grant for that person (cached until 5 min before expiry)
  E-->>B: mail-app access token
  B-->>G: 200 + x-user-assertion: <mail-app token>
  G->>G: allow-list: list_messages, get_message, search_messages
  G->>E: OBO (jwt-bearer) → scope Graph Mail.Read (cached per person)
  E-->>G: Graph token, Mail.Read only
  G->>C: Authorization: Bearer <Graph token> (no x-user-assertion)
  C->>M: GET /v1.0/me/mailFolders/inbox/messages?$top≤25
  M-->>C: messages
  C-->>A: plain text, capped, marked untrusted
```

When it fails, the agent is told what to do: an unlinked person gets "hasn't linked mail"; an expired link gets "link your mail again"; a tool outside the allow-list gets "unknown resource".

## Read-only and one-person-only, layer by layer

| Layer | What it stops | Enforced by |
|---|---|---|
| Consent | any token that can send, move or delete mail | Entra: `botabot-lab-mail` is consented for delegated `Mail.Read offline_access openid User.Read` only, no application permissions |
| Delegated scope | reading anyone else's mailbox | Graph: delegated `Mail.Read` covers only the signed-in user's mailbox |
| Tool surface | write, send, attachment or other-user calls | `mail-mcp` has no such tools and no user, mailbox or URL argument; IDs and search text are validated |
| Gateway allow-list | tools the server offers but we haven't approved (`list_folders`) | `mail` gateway `mcp.authorization` |
| Identity | an agent acting for the wrong person | the broker maps session → creator via kagent, and uses only that person's refresh token |
| Forgery | a caller supplying its own assertion | the gateway strips `x-user-assertion` before ext_authz |
| Network | skipping the gateway, or mail leaving the sandbox | NetworkPolicies (only the `mail` gateway reaches `mail-mcp` and broker `:8081`); egress lockdown; the `mail` agent has no other tools and no egress grants |
| Content | prompt injection in email | bodies as capped plain text marked untrusted; the agent's prompt; nothing to send data out with |

`lab/isolation.sh` checks each of these (plan Task 10).

## Gateway OBO spike (agentgateway v1.8.1, 2026-12-14)

The chain was proven in a throwaway namespace with a mock broker and a mock token endpoint:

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
