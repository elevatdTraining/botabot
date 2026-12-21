# Botabot server

Stage 1 of the Botabot server ([#1](https://github.com/elevatdTraining/botabot/issues/1)). So far it only
signs people in. The app needs just this server's URL: it reads `/.well-known/botabot` to learn
how to sign in (an OIDC authorization-code + PKCE flow, as a public client), then sends the
access token as `Authorization: Bearer` on every call.

| Endpoint | Auth | Returns |
| --- | --- | --- |
| `GET /healthz` | none | `ok` |
| `GET /.well-known/botabot` | none | `{version, issuer, authority_host, tenant_id, client_id, scope}` for the app's sign-in |
| `GET /me` | bearer | `{oid, tid, name, username, roles}`; 401 for a bad token, 403 without the role |

Each token is checked for its signature (against the tenant's published keys, refetched when
Entra rotates them), its issuer, its audience (this server's API), its expiry, its tenant and,
optionally, an app role.

## Configuration

| Variable | Meaning |
| --- | --- |
| `BOTABOT_TENANT_ID` | Entra tenant id |
| `BOTABOT_SERVER_CLIENT_ID` | the server API's application id (the token audience) |
| `BOTABOT_DESKTOP_CLIENT_ID` | the app's public client id |
| `BOTABOT_SERVER_SCOPE` | optional; default `api://<server>/access_as_user` |
| `BOTABOT_REQUIRED_ROLE` | optional app role, e.g. `Botabot.User` |
| `BOTABOT_LISTEN` | optional; default `127.0.0.1:8787` |

`lab/tofu` creates both app registrations, the `Botabot.User` and `Botabot.Admin` roles, and
writes these values to `lab/out/server.env`:

```sh
set -a; . lab/out/server.env; set +a
cargo run -p botabot-server
```

Then, in the app, open **Settings → Server**, enter `http://localhost:8787`, and choose
**Connect and sign in**.
