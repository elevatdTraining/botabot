# ms-broker

Lets the `mail` agent read the signed-in person's own mail without the sandbox, the gateway's
config or the mail connector ever holding that person's long-lived credential. It does two jobs:

1. **Linking, once per person** (`:8080`, reached only through the Entra-checked `kagent`
   gateway). The broker runs auth code + PKCE against the `botabot-lab-mail` app itself, so the
   refresh token goes from Entra straight to the broker. It keeps one Kubernetes Secret per person
   in its own namespace.
2. **ext_authz for the `mail` gateway, on every tool call** (`:8081`, reached only by the `mail`
   gateway). It takes the session's actor token, asks kagent which person created the session,
   and returns that person's access token for the mail app in `x-user-assertion`. The gateway
   then exchanges it for a Graph `Mail.Read` token (OBO).

Design: `docs/wiki/Mail-Architecture.md`. Plan: `docs/superpowers/plans/2026-12-14-mail-over-graph.md`
(Tasks 4 and 5). The identity lookup is a port of `lab/git-broker/identity.go`.

## Code

- `src/identity.rs`: actor token -> kagent `ResolveAgentIdentity` -> session and agent ->
  `ListSessions` -> the creator -> their Entra oid (only creators signed in with our issuer).
  gRPC-Web, with the few protobuf messages encoded by hand. Answers are cached per actor token
  until it expires, at most 5 minutes; creators are cached per session.
- `src/entra.rs`: RS256 Entra tokens checked against the tenant's JWKS (issuer, audience, `exp`,
  `nbf`, `oid`, a required role). Unknown key ids refetch the JWKS at most once a minute.
- `src/store.rs`: links as Secrets `mail-link-<first 20 hex of sha256(oid)>`, labelled
  `botabot.dev/link: mail`, through the API server with the pod's service-account token and CA. A
  Secret whose stored oid isn't the one asked for is refused.
- `src/link.rs`: the link routes. `src/authz.rs`: ext_authz. `src/lib.rs`: settings, the token
  endpoint client, the per-person token slots. `src/main.rs`: the two listeners.

## Routes

On `:8080` (through the `kagent` gateway; all but the callback need a Botabot sign-in, audience
`ENTRA_AUDIENCE`, role `Botabot.User`, verified again here):

| Route | Answer |
|---|---|
| `POST /mail/link` | `{"url": <Entra authorize URL>}`: the mail app, `response_type=code`, `redirect_uri=CALLBACK_URL`, `scope=<MAIL_SCOPE> offline_access openid`, a fresh `state`, an S256 `code_challenge`, `prompt=select_account`. The state is single use, lives 10 minutes and is bound to the caller's oid. |
| `GET /mail/callback?code&state` | No Entra token (a browser redirect has none); guarded by the state. Redeems the code (client secret + PKCE verifier), verifies the access token (audience `MAIL_CLIENT_ID`, role `Botabot.Mail`) and stores the refresh token **only if its oid is the oid that started the link**. 200 "Mail linked. You can close this tab."; 403 "You signed in as a different account than the one linking." (nothing stored); 400 for an unknown, used or expired state. |
| `GET /mail/status` | `{"linked": false}` or `{"linked": true, "upn": ..., "linked_at": ...}` |
| `POST /mail/unlink` | 204; deletes the link and the cached token. |
| `GET /healthz` | 204 |

On `:8081`, any method and path (the gateway forwards only `Authorization`):

| Case | Answer |
|---|---|
| the session's creator has a working link | 200, `x-user-assertion: <mail-app access token>` |
| no actor token, or kagent doesn't accept it | 401 `{"error":"no session identity on this request"}` |
| the session wasn't created by a person signed in with our Entra ID | 403 |
| the session's agent isn't a mail agent (`MAIL_AGENTS`) | 403 `{"error":"agent <ns/name> may not read mail"}`; checked before any token is minted |
| the person hasn't linked mail | 403 `{"error":"<oid> hasn't linked mail: run lab/mail-link.sh or use Link mail in Botabot"}` |
| the refresh token stopped working (`invalid_grant`, `interaction_required`, `consent_required`) | 403 `{"error":"your mail link has expired: link your mail again in Botabot"}` |
| the person lost the `Botabot.Mail` role | 403 |
| kagent, Entra or the API server can't be reached | 502 |

Access tokens are cached per person until 5 minutes before they expire. A refresh runs under that
person's lock, so concurrent calls make one refresh, and a rotated refresh token is saved before
the lock is released. The refreshed token must name the same oid, or it is refused. Link, unlink
and refresh for one person are serialized the same way, so an unlink can't be undone by a refresh
in flight.

Every decision writes one line: `audit person=<oid> session=<id> agent=<ns/name> decision=<...>`.
No line ever holds a token, a refresh token, a code, a verifier or the client secret (a test
captures every crate's logs at trace level and checks).

## Environment

| Variable | |
|---|---|
| `KAGENT_URL` | default `http://kagent-controller.kagent.svc.cluster.local:8083` |
| `KAGENT_TOKEN_FILE` | the broker's kagent credential (audience `kagent-invocation`), default `/var/run/secrets/kagent/token`; reread on each use |
| `ENTRA_ISSUER`, `ENTRA_JWKS_URI`, `ENTRA_AUDIENCE` | the Botabot sign-in (as git-broker) |
| `MAIL_TENANT_ID`, `MAIL_CLIENT_ID`, `MAIL_CLIENT_SECRET`, `MAIL_SCOPE`, `CALLBACK_URL` | from `lab/out/mail.env`; the secret is trimmed, and a missing or blank one stops the broker at startup |
| `STORE_NAMESPACE` | where links live; default the pod's own namespace |
| `TOKEN_BASE_URL` | test override for `https://login.microsoftonline.com` (may be `http`) |
| `MAIL_AGENTS` | the agents (`namespace/name`, comma-separated) whose sessions may get a mail token; default `kagent/mail,kagent/mail-probe`. The actor token's audience is shared with whoami-mcp and the git gateway, so this keeps a person's mail token from any agent with a way to send data out |
| `LINK_ADDR`, `AUTHZ_ADDR` | default `0.0.0.0:8080`, `0.0.0.0:8081` |
| `RUST_LOG` | default `info` |

The pod needs a Role with `secrets: get, create, update, delete` in its namespace, and the
projected `kagent-invocation` token, as `lab/cluster/git-broker.yaml` has.

## Test

    cargo test -p ms-broker

The tests run against a fake kagent (gRPC-Web), a fake Entra (token endpoint and JWKS, with its
own RSA key) and a fake API server, all local axum stubs.

## Build and load (on the lab VM)

The build context is the repo root, because the crate is a workspace member;
`Dockerfile.dockerignore` limits it to `connectors/core`, `connectors/ms-broker` and the other
members' `Cargo.toml`.

    docker build -f connectors/ms-broker/Dockerfile -t botabot/ms-broker:0.1 . && kind load docker-image --name botabot-lab botabot/ms-broker:0.1
