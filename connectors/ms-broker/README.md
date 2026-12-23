# ms-broker

The Microsoft 365 broker. Each person connects Microsoft 365 once, to Botabot's Entra Agent ID
blueprint, and the broker turns that one link into a token for **one agent acting for that
person**, for one purpose. The sandbox, the gateways' config and the connectors never hold the
person's long-lived credential, or even their own token: only the agent's. It does three jobs:

1. **Linking, once per person** (`:8080`, reached only through the Entra-checked `kagent`
   gateway). The broker runs auth code + PKCE itself, with the link app (`botabot-lab-link`) as
   the client and its SPIRE JWT-SVID as the link app's credential (no secret). The
   blueprint can't be an authorization-code client (AADSTS82018), so the link app asks for the
   blueprint's scope, `api://<blueprint>/access_as_user`. The refresh token goes from Entra
   straight to the broker, which keeps one Kubernetes Secret per person in its own namespace.
2. **ext_authz, one listener per purpose** (`:8081` for the `mail` gateway, `:8082` for the
   `delegate` gateway). It takes the session's actor token, asks kagent which person created the
   session and which agent runs it, refreshes the person's token for the blueprint, and does the
   three-step Agent ID exchange (blueprint T1 with `fmi_path`, then OBO as the agent's identity) for
   the purpose's scope. It returns `authorization: Bearer <agent token>`.
3. **Taint and confirmations** (D1): `:8083` for `delegate-mcp` and `git-broker`, `:8084` for the
   tools gateway's ext_authz, and the person's confirmations on `:8080` (`src/taint.rs`). D2's
   batches (`request_approval`): `POST /approval` and `GET /approval/<id>?session=&wait=` on
   `:8083`; the person answers a batch with `POST /link/taint/confirm {batch, allow}`.

Design: `docs/superpowers/specs/2026-12-14-agent-delegation-design.md` (and, for the mail
gateway, `docs/wiki/Mail-Architecture.md`). The identity lookup is a port of
`lab/git-broker/identity.go`. The link flow follows `lab/agentid-link-check.sh`, which proved it
against the tenant.

## Code

- `src/identity.rs`: actor token -> kagent `ResolveAgentIdentity` -> session and agent ->
  `ListSessions` -> the creator -> their Entra oid (only creators signed in with our issuer).
  gRPC-Web, with the few protobuf messages encoded by hand. Answers are cached per actor token
  until it expires, at most 5 minutes; creators are cached per session.
- `src/entra.rs`: RS256 Entra tokens checked against the tenant's JWKS (issuer, audience, `exp`,
  `nbf`, `oid`, a required role when there is one). Unknown key ids refetch the JWKS at most once a
  minute.
- `src/agentid.rs`: the credential (the JWT-SVID file), T1 per agent identity, the agent token per (person,
  agent, scope); single-flight for each.
- `src/store.rs`: links as Secrets `m365-link-<first 20 hex of sha256(oid)>`, labelled
  `botabot.dev/link: m365`, through the API server with the pod's service-account token and CA. A
  Secret whose stored oid isn't the one asked for is refused. Links from before Agent ID
  (`mail-link-*`) are never read: people link again.
- `src/link.rs`: the link routes and the confirmation routes. `src/authz.rs`: ext_authz for both
  purposes. `src/lib.rs`: settings, `Purpose`, the token endpoint client, the per-person token
  slots. `src/main.rs`: the five listeners, and `ember-check`.
- `src/ember.rs`: the embers (agents with an agent user of their own, like Navi,
  `navi@insightfullens.com`) and their sign-in, with no stored secret: T1 (as above), then T2 (the
  agent identity's own `client_credentials`, T1 as its assertion, for
  `api://AzureADTokenExchange/.default`), then `user_fic` (T1 as the client's assertion, T2 as
  `user_federated_identity_credential`, `username=<the agent user's UPN>`). T1 and T2 are cached
  per agent identity, the agent user's token per (ember, scope).

## Purposes

| Purpose | Listener | Callers (session's agent) | Agent token scope |
|---|---|---|---|
| `mail` | `:8081` | `MAIL_AGENTS`, default `kagent/mail,kagent/mail-probe` | `https://graph.microsoft.com/Mail.Read`; `kagent/mail` (`CALENDAR_AGENTS`) also gets `Calendars.Read` |
| `delegate` | `:8082` | `DELEGATE_FROM`, default `kagent/assistant,kagent/probe` | `SERVER_SCOPE` |

The scope is fixed by the purpose in code; nothing in a request chooses it.

## Routes

On `:8080` (through the `kagent` gateway; all but the callback need a Botabot sign-in, audience
`ENTRA_AUDIENCE`, role `Botabot.User`, verified again here, issued to one of `PERSON_CLIENTS`: an
agent identity's on-behalf-of token names the person too and is refused with 403). The `/mail/link`, `/mail/callback`,
`/mail/status` and `/mail/unlink` paths are aliases of the `/link/m365` ones.

| Route | Answer |
|---|---|
| `POST /link/m365` | `{"url": <Entra authorize URL>}`: `client_id=LINK_APP_ID`, `response_type=code`, `redirect_uri=CALLBACK_URL`, `scope=api://<BLUEPRINT_APP_ID>/access_as_user offline_access openid`, a fresh `state`, an S256 `code_challenge`, `prompt=select_account`. The state is single use, lives 10 minutes and is bound to the caller's oid. |
| `GET /link/m365/callback?code&state` | No Entra token (a browser redirect has none); guarded by the state. Redeems the code as the link app (`client_assertion` = the broker's SPIRE JWT-SVID, plus the PKCE verifier), verifies the token (audience the blueprint, `<appId>` or `api://<appId>`) and stores the refresh token **only if its oid is the oid that started the link**. 200 "Microsoft 365 connected. You can close this tab."; 403 "You signed in as a different account than the one linking." (nothing stored); 400 for an unknown, used or expired state. |
| `GET /link/m365/status` | `{"linked": false}` or `{"linked": true, "upn": ..., "linked_at": ...}` |
| `POST /link/m365/unlink` | 204; deletes the link and the cached token. |
| `GET /link/taint/pending`, `POST /link/taint/confirm` | D1 confirmations and D2 batches (`src/taint.rs`). |
| `GET /link/taint/summary?context=<conversation id>` | `{"held": n, "allowed": n, "denied": n, "pending": n, "tainted": bool}`: the conversation's calls held for the person's OK, what they decided, and how many wait now; each real call counts once (held by the gate, on a `request_approval` card, or both). Counts are written in the background, never on a request's path. `held` may exceed `allowed + denied + pending` (holds dropped by a restart or after 24 h): show the numbers, don't derive one from the others. Counts live as number annotations (`botabot.dev/held`, `/allowed`, `/denied`) on the session's taint Secret, so they survive restarts; `pending` is the calls waiting in memory. Ownership: kagent's `get_session` through `KAGENT_GATEWAY_URL` with the caller's own token. Not theirs, unknown, or not an id (`[a-z0-9_-]`, lowercased, at most 128): `404 {"error":"not found"}`, as meter answers. Owned and never tainted: zeros, `tainted: false`. A delegated child's counts are its own conversation's; nothing is summed. |
| `GET /healthz` | 204 |

On `:8081` and `:8082`, any method and path (the gateway forwards only `Authorization`):

| Case | Answer |
|---|---|
| the session's creator has a working link, its agent is a caller of this purpose | 200, `authorization: Bearer <agent token>`; on `:8082` also `x-botabot-caller: <ns/agent>` and `x-botabot-session: <session>` |
| no actor token, or kagent doesn't accept it | 401 `{"error":"no session identity on this request"}` |
| the session wasn't created by a person signed in with our Entra ID | 403 |
| the session's agent isn't one of the purpose's callers | 403 `{"error":"<ns/agent> may not use <mail\|delegate>"}`; checked before any token is minted |
| the person hasn't linked | 403 `{"error":"the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot"}` (the app matches this) |
| the refresh token stopped working (`invalid_grant`, `interaction_required`, `consent_required`) | 403 `{"error":"the person's Microsoft 365 connection has expired: ask them to choose Connect Microsoft 365 in Botabot again"}` |
| the agent's OBO got a grant error (`invalid_grant`, `interaction_required`, `consent_required`; not AADSTS65001) | 403 `{"error":"Microsoft 365 refused this agent for the person: try Connect Microsoft 365 again; if that doesn't help, tell the lab's admin"}`; the audit line names Entra's code |
| the agent has no identity in `AGENT_IDS`, or its identity has no permission grant (AADSTS65001) | 403 `{"error":"this agent isn't set up for Microsoft 365 yet; tell the lab's admin"}` |
| kagent, Entra or the API server can't be reached, or the JWT-SVID file is missing or empty | 502 |

The person's token for the blueprint is cached per person until 5 minutes before it expires. A
refresh runs under that person's lock, so concurrent calls make one refresh, and the rotated
refresh token is saved before the lock is released (straight after Entra answers, before the
access token is verified: it continues the grant stored under that oid). The refreshed token must name the same oid,
or it is refused; the oid and the token then travel together into the exchange. A refresh in
flight finishes even when the gateway gives up on the call. Link, unlink and refresh for one
person are serialized the same way, so an unlink can't be undone by a refresh in flight. T1 is
cached per agent identity (and dropped only when Entra answers `invalid_client`); agent tokens are
cached per (person, agent, scope).

Every decision writes one line: `audit purpose=<mail|delegate> person=<oid> session=<id>
agent=<ns/name> decision=<...>`. No line ever holds a token, T1, the JWT-SVID, a refresh token,
a code or a verifier (a test captures every crate's logs at trace level and checks).

## Environment

Agent ID's settings come from `lab/out/agents.env` (`tofu apply` in `lab/tofu`). They work only
together: the broker refuses to start with any of them missing or blank.

| Variable | |
|---|---|
| `KAGENT_URL` | default `http://kagent-controller.kagent.svc.cluster.local:8083` |
| `KAGENT_GATEWAY_URL` | the `kagent` gateway, where `/link/taint/summary` asks whether a conversation is the caller's; default `http://kagent.agentgateway-system.svc.cluster.local:8083` |
| `KAGENT_TOKEN_FILE` | the broker's kagent credential (audience `kagent-invocation`), default `/var/run/secrets/kagent/token`; reread on each use |
| `ENTRA_ISSUER`, `ENTRA_JWKS_URI`, `ENTRA_AUDIENCE` | the Botabot sign-in (as git-broker); the person's blueprint token has the same issuer |
| `TENANT_ID` | the tenant, for the authorize and token endpoints (required) |
| `BLUEPRINT_APP_ID` | the Agent ID blueprint's appId: the link's scope is `api://<it>/access_as_user`, and T1's client (required) |
| `AGENT_IDS` | `namespace/name=<agent identity appId>`, comma-separated: each kagent agent's identity (required, at least one) |
| `BLUEPRINT_ASSERTION_FILE` | the file spiffe-helper keeps the broker's SPIRE JWT-SVID in (audience `api://AzureADTokenExchange`; `/run/spire/jwt/token` in `lab/cluster/mail.yaml`): the credential of the blueprint and of the link app, reread on every use (required) |
| `LINK_APP_ID` | the link app (`botabot-lab-link`), the authorization-code client (required) |
| `SERVER_SCOPE` | the Botabot server API's scope, `api://<server>/access_as_user`: the `delegate` token's scope (required; must be `api://<appId>/<scope name>`, one scope, no spaces) |
| `CALLBACK_URL` | `https://botabot.<tailnet>.ts.net/link/m365/callback` (the Tailscale Ingress, `lab/cluster/tailnet.yaml`), the link app's redirect URI (required, https) |
| `PERSON_CLIENTS` | the appIds a person's own sign-in comes from, comma-separated: the Botabot desktop app (`botabot_client_id` in `lab/out/lab.json`) and Azure CLI (`04b07795-8ddb-461a-bbee-02f9e1bf7b46`, for `lab/isolation.sh` and `lab/mail-link.sh`). The person-only routes refuse any other token's `azp`/`appid`; it may never name an agent identity or the blueprint (required) |
| `MAIL_AGENTS` | the `mail` purpose's callers; default `kagent/mail,kagent/mail-probe`. The actor token's audience is shared with other services, so this keeps a mail token from any agent with a way to send data out |
| `DELEGATE_FROM` | the `delegate` purpose's callers; default `kagent/assistant,kagent/probe` |
| `CHARTS_FROM` | the agents that may call a tool on the tools gateway's charts route (ext_authz asked on `/charts`, `lab/cluster/charts.yaml`): `show_chart`; default `kagent/assistant,kagent/forge` (the lab also sets it, `lab/cluster/mail.yaml`; the code default takes effect at the next ms-broker build). Never held after mail (not outbound) |
| `EMBER_IDS` | `<name>=<agent identity appId>:<agent user oid>:<sponsor oid>`, comma-separated (`lab/out/embers.env`, from `lab/tofu/embers.tf`): the embers. Each entry needs all three ids, or the broker won't start. The sponsor oid decides who may confirm the ember's held calls (matched against the sign-in's `oid`, never a UPN). Optional; blank is none |
| `EMBERS_DIR` | where the embers' ConfigMaps (`ember.py render`, key `ember.json`) are mounted as `<name>.json`; default `/etc/embers`. Every ember in `EMBER_IDS` must have one, or the broker won't start |
| `INGEST_URL` | the event broker's in-cluster ingest, where the embers' Graph source posts each new message's event; default `http://event-broker.events.svc.cluster.local:8081/ingest` |
| `STORE_NAMESPACE` | where links live; default the pod's own namespace |
| `TOKEN_BASE_URL` | test override for `https://login.microsoftonline.com` (may be `http`) |
| `GRAPH_BASE_URL` | test override for `https://graph.microsoft.com`, where the embers' tools call Graph (may be `http`) |
| `LINK_ADDR`, `AUTHZ_ADDR`, `DELEGATE_AUTHZ_ADDR`, `TAINT_ADDR`, `TOOLS_AUTHZ_ADDR`, `EMBER_TOOLS_ADDR`, `EMBER_WAKE_ADDR` | default `0.0.0.0:8080`, `:8081`, `:8082`, `:8083`, `:8084`, `:8085`, `:8086` |
| `RUST_LOG` | default `info` |

Gone with Agent ID: `MAIL_TENANT_ID`, `MAIL_CLIENT_ID`, `MAIL_CLIENT_SECRET`, `MAIL_SCOPE` (the
`botabot-lab-mail` app and its secret are no longer used by the broker).

The pod needs a Role with `secrets: get, create, update, delete` in its namespace, and the
projected `kagent-invocation` token, as `lab/cluster/git-broker.yaml` has. The embers' records
(requests, cards, threads' sessions, the source's delta link and chat marks: `ember-rec-*`
ConfigMaps labelled `botabot.dev/ember-rec`) need
`configmaps: get, list, create, update` there too.

## Embers' tools (`:8085`)

An ember's session (its creator is the ember's agent user, [`Broker::resolve`]) calls
`navi_read_request`, `navi_free_busy`, `navi_hold`, `navi_draft_reply` and `navi_ask_sponsor` here
over MCP (`/mcp`). Anything else gets 403 `not an ember session`. The ember's `can` narrows the
list. Every target comes from the session's request record and the ember, never from the tool's
arguments; Graph is called with the ember's own token, which stays in the broker. Nothing is sent
but the message to the sponsor's 1:1 chat; the sponsor approves the card in Botabot. See
`src/ember_tools.rs`.

## Waking an ember (the Graph source, and `:8086`)

Every minute, as each ember's agent user, the broker reads its Inbox delta
(`/me/mailFolders/inbox/messages/delta`) and its chats' latest messages (`/me/chats`, expanded by
`lastMessagePreview`). Each new message whose sender is in the ember's own domain, isn't a guest
and isn't the ember becomes an event (`dev.botabot.m365.mail.received` or
`dev.botabot.m365.chat.message`, id `m365:<ember>:<Graph message id>`, ids and subject only, never
the body) posted to `INGEST_URL`. The delta link and the chat marks move on only once their events
are posted. The event broker calls back `POST /ember/wake {ember, event}` on `EMBER_WAKE_ADDR`
(in-cluster, no auth: only the event broker may reach it, by network policy; the body is checked
against the ember registry). The wake finds the thread's kagent session, or creates one through
`KAGENT_GATEWAY_URL` (MCP `create_session` for `kagent/<ember>`) as the ember's agent user, with a
token for `api://<server>/.default` from `SERVER_SCOPE`; records the request; and sends `New request
<event id>. Call navi_read_request.` into the session (A2A `SendStreamingMessage`). A second message
in a thread goes to the same session, and works on the thread's Open card. See
`src/ember_source.rs`.

## Checking an ember's sign-in

    kubectl --context anvil-lab -n mail exec deploy/ms-broker -- /ms-broker ember-check navi [scope]

starts no listener: it signs in as the ember's agent user (scope default
`https://graph.microsoft.com/.default`) and prints `upn=… oid=… scp=… aud=…` from the token's
claims, never the token. It fails if the token's `oid` isn't the agent user `EMBER_IDS` names. On a
refusal it exits 1 with Entra's error code and AADSTS number, e.g. `invalid_grant (AADSTS700211)`
(never the description).

## Test

    cargo test -p ms-broker

The tests run against a fake kagent (gRPC-Web), a fake Entra (token endpoint for the link app,
T1 and OBO; JWKS with its own RSA key) and a fake API server, all local axum stubs.

## Build and deploy

CI builds the image (`.github/workflows/lab-images.yml`, context the repo root, because the crate
is a workspace member; `Dockerfile.dockerignore` limits it to `connectors/core`,
`connectors/ms-broker` and the other members' `Cargo.toml`) and pushes it to ECR;
`lab/cluster/pin-images.sh <commit-sha>` pins it by digest in `lab/cluster/mail.yaml`.
