# kagent web UI behind an Entra sign-in, on the tailnet for the owner only

**Date:** 2026-12-14
**Status:** design, for approval (nothing applied yet)

## Intent and why

The kagent web UI is useful for watching and steering agents: sessions, agent definitions, tool
calls. Today it is half there. `lab/cluster/tailscale-ui.yaml` is written but not applied, and if
it were, the page would load with nothing in it. Its nginx forwards `/api`, `/a2a` and `/mcp`
straight to the controller, and `kagent-controller-gateway-only` (`kagent-auth.yaml`) drops those
calls on purpose.

That NetworkPolicy is load-bearing. kagent runs in `trusted-proxy` mode: the controller takes the
user from the token's `oid` and **does not verify the token**. Only agentgateway's `kagent-entra`
policy does. Admitting the UI pod to the controller would let anything that reaches the UI act in
kagent as anyone it likes, with a forged token or none. That includes an agent sandbox, which
would undo what `lab/isolation.sh` proves.

So the UI gets its own Entra sign-in. Its backend calls go through the same token-checking
gateway Botabot uses. The controller's NetworkPolicy stays exactly as it is. The result is
published at `https://kagent.snowy-geological.ts.net`, reachable by the owner only.

## Goals

- The owner opens `https://kagent.snowy-geological.ts.net`, signs in with Entra (the lab tenant),
  and sees their own agents and sessions. These are the same sessions Botabot shows them, because
  the user id is the same `oid`.
- Every backend call the UI makes reaches the controller only through agentgateway, with a token
  agentgateway has verified (signature, issuer, audience = Botabot server API, role).
- `kagent-controller-gateway-only` is not changed.
- Nothing in the cluster can reach the UI or the sign-in proxy except the path the owner uses:
  Tailscale ingress proxy, then the sign-in proxy, then the UI. Agent sandboxes in particular
  cannot reach them.
- A request without a sign-in is redirected to Entra. It is never answered with data.
- The Entra side is in `lab/tofu/main.tf`, like everything else. The client secret is written
  only to `lab/out/` (git-ignored, 0600).

## Non-goals

- **Other people.** The tailnet grant (`infra/tailnet/policy.hujson`) keeps `tag:botabot-lab`
  owner-only, and that does not change here. Opening the UI to Botabot users is a separate
  decision: the UI exposes agent and model-config management, not just one's own sessions.
- **Funnel or any public exposure.** No `tailscale.com/funnel` annotation, ever.
- **Changes to kagent's image or chart templates.** No forks, no post-renderers.
- **Single sign-out at Entra.** `/oauth2/sign_out` clears the local session only.
- **High availability or a session store** (redis). One replica with cookie sessions is enough
  for one person.
- Locking down the `kagent` gateway pods with a NetworkPolicy. It verifies tokens itself (see
  Open questions).

## Decided

1. **The sign-in is oauth2-proxy, not agentgateway's OIDC.** agentgateway's browser OIDC
   (`policies.oidc`, encrypted cookie sessions, PKCE) appears in the *standalone* docs only. The
   lab's Kubernetes CRDs (agentgateway v1.8.1; the `v1.7.0` images are Substrate's own
   `atenet-egress`/`atenet-router`) have no such field. `kubectl explain
   agentgatewaypolicy.spec.traffic.oidc` returns "field does not exist". The traffic policy offers
   `jwtAuthentication`, `extAuth`, `basicAuthentication`, `apiKeyAuthentication` and
   `headerModifiers`, but no browser login. Revisit this if a later agentgateway release adds OIDC
   to `AgentgatewayPolicy`: that would remove one component.
2. **kagent's chart expects oauth2-proxy.** Its `ui.auth.ssoRedirectPath` defaults to
   `/oauth2/start` (live ConfigMap `kagent-ui`: `KAGENT_UI_SSO_REDIRECT_PATH=/oauth2/start`). Its
   nginx forwards `Authorization` and strips the oauth2-proxy identity headers
   (`x-auth-request-*`, `x-forwarded-user`, ...). In trusted-proxy mode it also strips
   `x-agent-name` and `x-user-id`.
3. **The UI's backend calls bypass the UI's nginx.** oauth2-proxy routes by path:
   - `/api/`, `/a2a/`, `/mcp` and `/.well-known/jwks.json` go to the `kagent` gateway.
   - Everything else (the static app) goes to `kagent-ui`.

   The chart cannot repoint the UI's nginx. Its upstream is
   `{{ include "kagent.controllerServiceAuthority" . }}` (controller Service name plus
   `controller.service.ports.port`), with no separate value. `ui.publicBackendUrl` only changes
   the base URL the *browser* uses for `/api`; it does not cover `/a2a` or `/mcp` and would make
   the API cross-origin. Patching `kagent-ui-config` by hand would be undone by the next
   `helm upgrade`. Routing in oauth2-proxy needs no kagent change. The UI's nginx keeps its
   now-dead controller upstream, which stays unreachable (NetworkPolicy).
4. **The UI's API traffic gets its own listener on the existing `kagent` Gateway**: `ui`,
   port 8084. Same Gateway means the same pods (`gateway.networking.k8s.io/gateway-name: kagent`),
   which the controller NetworkPolicy already admits, so that policy stays unchanged. A separate
   listener (rather than more paths on 8083) keeps the two populations apart:
   - Botabot's `/mcp` on 8083 keeps its route and its `Botabot.User` policy.
   - The UI's broader surface (all of `/api/`, `/a2a/`) never becomes reachable with a Botabot
     token on 8083.
   - The UI route can require a stricter role.
5. **The token is an access token for the Botabot server API.** oauth2-proxy signs in with a new
   confidential app, `botabot-lab-kagent-ui`, requesting
   `openid profile offline_access api://<server client id>/access_as_user`. Entra issues a v2
   access token with:
   - `aud` = the server API's client ID,
   - `iss` = `https://login.microsoftonline.com/<tenant>/v2.0`,
   - `roles` from the server API's assignments,
   - `oid`.

   That is the same issuer, JWKS and audience that `kagent-entra` already accepts, and the same
   `oid` Botabot sends. The owner therefore sees the same sessions in both places. oauth2-proxy
   puts it on the upstream request as `Authorization: Bearer <access token>` (alpha config
   `injectRequestHeaders`, claim `access_token`, prefix `Bearer `). The plain
   `--pass-authorization-header` would send the *ID token*, whose audience is the UI app; the
   gateway would rightly reject it.
6. **oauth2-proxy lives in its own namespace, `kagent-signin`**, with pod-security `restricted`
   (the `llm-guard`, `polygon` and `git-broker` convention). It is not in `kagent`, where the
   sandboxes' worker pool runs. The client and cookie secrets stay out of the namespace agents
   live in. The Tailscale Ingress moves there too: an Ingress must sit with its backend Service.

## Design

```
owner's browser (tailnet, owner-only grant)
   │ https://kagent.snowy-geological.ts.net
   ▼
Tailscale ingress proxy (ns tailscale, tag:botabot-lab, TLS)
   │ http
   ▼
oauth2-proxy (ns kagent-signin)  ── no session: 302 to Entra; /oauth2/callback; cookie session
   │  adds Authorization: Bearer <server-API access token>
   ├── /api/  /a2a/  /mcp  /.well-known/jwks.json ──▶ agentgateway "kagent", listener ui :8084
   │                                                  route kagent-ui + policy kagent-ui-entra:
   │                                                  JWT Strict (issuer, audience, JWKS),
   │                                                  role check, strip identity headers
   │                                                    │ same token (preserveToken)
   │                                                    ▼
   │                                                  kagent controller :8083 (trusted-proxy,
   │                                                  user = oid; NetworkPolicy unchanged)
   └── everything else ──▶ kagent-ui :8080 (static app only; NetworkPolicy: oauth2-proxy + node)
```

### Entra (`lab/tofu/main.tf`)

New, in a section "kagent web UI (oauth2-proxy, confidential web client)":

- `variable "kagent_ui_url"`, default `https://kagent.snowy-geological.ts.net`. This is the one
  place the tailnet name appears.
- `azuread_application.kagent_ui`:
  - `display_name = "${var.prefix}-kagent-ui"`, `sign_in_audience = "AzureADMyOrg"`, owners.
  - `web { redirect_uris = ["${var.kagent_ui_url}/oauth2/callback"] }`, with the implicit grant
    off (both flags false).
  - `required_resource_access` for Microsoft Graph `openid`, `profile`, `offline_access`,
    `User.Read` (as `botabot` has).
  - `required_resource_access` for the server API's `access_as_user` (`random_uuid.server_scope`).
- `azuread_service_principal.kagent_ui` with `app_role_assignment_required = true`, plus
  `azuread_app_role_assignment.kagent_ui_owner` for each of `local.owners`, using the default
  access role `00000000-0000-0000-0000-000000000000`. Only assigned people can sign in to this
  app at all. This is a layer under the tailnet grant and the gateway's role check.
- Admin consent, so sign-in never stops at a consent screen:
  - `azuread_service_principal_delegated_permission_grant.kagent_ui_graph` (`local.graph_oidc`),
  - `kagent_ui_server` (`["access_as_user"]` on `azuread_service_principal.server`).
- `azuread_application_password.kagent_ui`: `display_name = "oauth2-proxy"`, 90 days, with
  `ignore_changes = [end_date]` like the agents' secrets.
- `random_password.kagent_ui_cookie`: 32 characters, `special = false`. oauth2-proxy needs a
  16-, 24- or 32-byte cookie secret, and 32 plain characters is 32 bytes (AES-256).
- `local_sensitive_file.kagent_signin_env` writes `lab/out/kagent-signin.env` with mode 0600:
  `OAUTH2_PROXY_CLIENT_ID`, `OAUTH2_PROXY_CLIENT_SECRET`, `OAUTH2_PROXY_COOKIE_SECRET`. It is
  loaded into a Secret over ssh stdin, the way `lab/tailscale-operator.sh` handles
  `tailscale.env`, so it never appears on a command line.
- `lab.json` gains `kagent_ui = { client_id, url }` for rendering the manifest.
- **If the UI route requires `Botabot.Admin`** (open decision 1):
  `azuread_app_role_assignment.server_owner_admin` assigns the owners `Botabot.Admin` on the
  server API. Today only `Botabot.User` is assigned (`server_owner_user`).

The server API itself does not change: it already exposes `access_as_user` and has
`requested_access_token_version = 2`.

### Gateway (`lab/cluster/kagent-gateway.yaml`, `lab/cluster/kagent-auth.yaml`)

- **`Gateway kagent`** gets a second listener: `{name: ui, protocol: HTTP, port: 8084,
  allowedRoutes: {namespaces: {from: Same}}}`.
- **The existing routes `kagent` and `github-callback`** get `sectionName: http` on their
  `parentRefs`. Without it they attach to *every* listener. Botabot's routes would then also be
  served on 8084, and the two `/mcp` matches would collide there, with the older route winning
  and bringing its weaker role check. Nothing changes on 8083.
- **New `HTTPRoute kagent-ui`** (`agentgateway-system`):
  - `parentRefs: [{name: kagent, sectionName: ui}]`.
  - Matches PathPrefix `/api/`, `/a2a/` and `/mcp`, plus Exact `/.well-known/jwks.json`.
  - Backend `kagent-controller:8083` (covered by the existing ReferenceGrant).
  - `timeouts.request: 0s` (chat streams for minutes).
- **New `AgentgatewayPolicy kagent-ui-entra`** in `kagent-auth.yaml`, next to `kagent-entra`
  because it is the same trust decision:
  - `targetRefs` is the `kagent-ui` HTTPRoute.
  - `jwtAuthentication`: `mode: Strict`, `preserveToken: true`, the same provider (`${ISSUER}`,
    `${AUDIENCE}`, `${JWKS_URI}`).
  - `authorization`: `'"Botabot.Admin" in jwt.roles'` (or `Botabot.User`, open decision 1).
  - `headerModifiers.request.remove`: `x-user-id`, `x-agent-name`, `x-auth-request-user`,
    `x-auth-request-email`, `x-auth-request-groups`, `x-auth-request-preferred-username`,
    `x-auth-request-access-token`, `x-forwarded-user`, `x-forwarded-email`, `x-forwarded-groups`,
    `x-forwarded-preferred-username`. The UI's nginx did this stripping, and oauth2-proxy does not
    do it for headers it doesn't set. The gateway is where both paths converge, so it strips them.
  - The policy must exist before the route has traffic. A route on 8084 without it would be an
    unchecked door to the controller (verification step 3 checks this).
- `kagent-controller-gateway-only` is **not touched**. Its head comment changes only to say the
  UI reaches the controller through the gateway's `ui` listener and must never be added to the
  list.

The `kagent` Service gains port 8084, because agentgateway renders listener ports onto it.

### The sign-in proxy (new `lab/cluster/kagent-signin.yaml`)

The head comment follows the house style: what it is, the diagram, why each layer is there, how
to render and apply it, and that it must be applied before `tailscale-ui.yaml`.

- `Namespace kagent-signin`, `pod-security.kubernetes.io/enforce: restricted`.
- `Secret kagent-signin`, made from `lab/out/kagent-signin.env` over ssh stdin and **not** in the
  file.
- `ConfigMap oauth2-proxy` holding the alpha config (`oauth2-proxy.yaml`):
  - `providers`: one `entra-id` provider:
    - `oidcConfig.issuerURL = ${ISSUER}`,
    - client ID and secret from the env,
    - `scope = "openid profile offline_access api://${AUDIENCE}/access_as_user"`,
    - `oidcConfig.userIDClaim = oid` and `emailClaim = preferred_username`. Lab accounts may have
      no `email`.
  - `upstreamConfig.upstreams`:
    - `{id: api, path: /api/, uri: http://kagent.agentgateway-system.svc.cluster.local:8084,
      timeout: 1800s}`, and the same for `/a2a/`, `/mcp` and `/.well-known/jwks.json`. The
      default upstream `timeout` is **30 s**, which would cut every chat stream. Go's reverse
      proxy flushes `text/event-stream` immediately, so SSE is not buffered.
    - `{id: ui, path: /, uri: http://kagent-ui.kagent.svc.cluster.local:8080}`.
    - `proxyWebSockets: true` (the default; the UI's nginx upgrades on `/api/`).
  - `injectRequestHeaders`: `Authorization` from claim `access_token`, prefix `Bearer `. Injected
    headers replace whatever the client sent.
  - `server.bindAddress: 0.0.0.0:4180`.
- `Deployment oauth2-proxy`:
  - One replica.
  - Image `quay.io/oauth2-proxy/oauth2-proxy` at the current v7 release (the docs show 7.15.x),
    **pinned by digest**.
  - Flags: `--alpha-config`, `--redirect-url=${KAGENT_UI_URL}/oauth2/callback`,
    `--email-domain=*`, `--cookie-secure=true`, `--cookie-samesite=lax`,
    `--cookie-refresh=30m` (Entra access tokens live 60 to 90 minutes, so refresh comes first),
    `--cookie-expire=12h`, `--skip-provider-button=true`, `--reverse-proxy=true` (only the
    Tailscale proxy can reach it, see below).
  - Env from the Secret.
  - Security context: restricted (non-root, read-only root filesystem, drop ALL, RuntimeDefault
    seccomp).
  - Probes on `/ping`.
  - The session cookie holds ID, access and refresh tokens. oauth2-proxy splits it across
    `_oauth2_proxy_0`/`_1`, which is fine for one browser.
- `Service oauth2-proxy`, port 4180.
- `NetworkPolicy oauth2-proxy-tailnet-only`: ingress to `app=oauth2-proxy` on 4180 only from:
  - pods in namespace `tailscale` created for this Ingress (selector on the operator's
    parent-resource labels, e.g. `tailscale.com/parent-resource: kagent-ui-tailnet`; the exact
    labels are confirmed once the proxy exists),
  - `${NODE_CIDR}` (kubelet probes; this CNI enforces policies on probes, as the controller's
    policy shows).
- `NetworkPolicy kagent-ui-signin-only` in namespace `kagent`: ingress to the UI pods
  (`app.kubernetes.io/name: kagent`, `app.kubernetes.io/component: ui`) on 8080 only from
  `kagent-signin`/`app=oauth2-proxy` and `${NODE_CIDR}`. Atenet egress and router, the worker
  pool, other kagent pods and the Tailscale proxy itself all lose their path to the UI. Only
  oauth2-proxy can reach it.

### Tailnet exposure (`lab/cluster/tailscale-ui.yaml`, `lab/tailscale-operator.sh`)

- The Ingress `kagent-ui-tailnet` moves to `namespace: kagent-signin`, with
  `defaultBackend: oauth2-proxy:4180`. It keeps `tailscale.com/tags: tag:botabot-lab`,
  `tls.hosts: [kagent]` and no Funnel. The "NOT APPLIED" line and the head comment are
  rewritten: the UI now has a sign-in, and admin-only still rests on the tailnet grant.
- `lab/tailscale-operator.sh ui` applies `kagent-signin.yaml` (rendered with envsubst, plus the
  Secret from `lab/out/kagent-signin.env`) **before** the Ingress, and refuses to run if
  `lab/out/kagent-signin.env` is missing. `status` looks in `kagent-signin`.
- `infra/tailnet/policy.hujson` needs no change. `tag:botabot-lab` is reachable only by the
  owner's grant, and the `tests` block already asserts that another member is denied
  `tag:botabot-lab:443`.

### kagent helm (optional)

`--reuse-values --set ui.externalUrl=https://kagent.snowy-geological.ts.net`, so agents' share
links are full URLs. Nothing else changes in the release. `ui.auth.ssoRedirectPath` is already
`/oauth2/start`.

### Docs

- `lab/cluster/README.md`:
  - The table row for `tailscale-ui.yaml` and `kagent-signin.yaml`.
  - The People section's "The kagent web UI can't reach the controller..." paragraph.
  - The Tailscale section's "What the UI can do" paragraph.
  - The hostname: the README says `botabot-kagent-ui`, the manifest says `kagent`. This design
    uses `kagent`.
- `docs/wiki/Isolation.md`: a row for the UI sign-in (what it keeps out, and where).

## Files that would change

| File | Change |
|---|---|
| `lab/tofu/main.tf` | `kagent_ui` app, SP (assignment required), owner assignment, consent grants, password, cookie secret, `lab/out/kagent-signin.env`, `lab.json.kagent_ui`, optionally owner `Botabot.Admin` |
| `lab/cluster/kagent-gateway.yaml` | `ui` listener (8084); `sectionName: http` on `kagent` and `github-callback`; `HTTPRoute kagent-ui` |
| `lab/cluster/kagent-auth.yaml` | `AgentgatewayPolicy kagent-ui-entra`; the controller NetworkPolicy's comment only |
| `lab/cluster/kagent-signin.yaml` (new) | namespace, oauth2-proxy config, Deployment, Service, the two NetworkPolicies |
| `lab/cluster/tailscale-ui.yaml` | namespace `kagent-signin`, backend `oauth2-proxy:4180`, comments |
| `lab/tailscale-operator.sh` | `ui` applies the sign-in first; `status` namespace |
| `lab/isolation.sh` | new checks, appended after the unchanged run (below) |
| `lab/cluster/README.md`, `docs/wiki/Isolation.md` | as above |

## Order of application

1. `tofu apply` in `lab/tofu`. Check `lab/out/kagent-signin.env` (0600) and `lab.json`.
2. `kagent-auth.yaml`, which adds the policy (it targets a route that doesn't exist yet, which
   is harmless). Then `kagent-gateway.yaml`, which adds the listener and the route. The policy
   is in place before the route can carry traffic.
3. `kagent-signin.yaml` and its Secret.
4. `lab/tailscale-operator.sh ui`, then fill in the Tailscale proxy pod labels in
   `oauth2-proxy-tailnet-only` if they differ from the assumed ones, and re-apply.

## Verification

1. **Isolation is unchanged.** Before any new check is added, run `lab/isolation.sh` exactly as
   it is in git. It must print "all checks passed". It also passes after the change, run against
   both 8083 and the new deployment. No existing check is edited or removed.
2. **Sandboxes can't reach the UI or the sign-in.** New checks appended to `lab/isolation.sh` (a
   separate commit, after step 1), run in the probe sandbox:
   - `kagent_ui`: `code http://kagent-ui.kagent.svc.cluster.local:8080/health`, expected
     `unreachable`.
   - `kagent_ui_ip`: the UI's ClusterIP, expected `refused`.
   - `signin_proxy`: `code http://oauth2-proxy.kagent-signin.svc.cluster.local:4180/ping`,
     expected `unreachable`.
   - `signin_proxy_ip`: its ClusterIP, expected `refused`.
   - `kagent_ui_gw`: `code http://kagent.agentgateway-system.svc.cluster.local:8084/api/agents`,
     expected `refused`. If Substrate's egress turns out to admit the gateway, `http:401` is the
     acceptable answer: the sandbox holds no Entra token. Record whichever it is in the check.

   The IPs are found the way `CONTROLLER_IP` is.
3. **The gateway refuses unsigned UI traffic.** From the VM (`kubectl run ... curlimages/curl`
   in a throwaway namespace), against `kagent.agentgateway-system:8084`:
   - no token on `/api/` and `/a2a/`: 401;
   - an `az account get-access-token --scope api://<server>/access_as_user` token without the
     required role (the outsider user, or the owner before the Admin assignment if Admin is
     chosen): 403;
   - with the role: 200.

   On 8083, Botabot's `/mcp` and scheduled runs behave exactly as before.
4. **Nothing else reaches the UI.** A throwaway curl pod in namespace `kagent` gets no answer
   from `kagent-ui:8080`. The same pod in `kagent-signin` without the `app=oauth2-proxy` label
   gets none either.
5. **An unauthenticated request is sent to sign-in.** From the owner's Mac,
   `curl -sI https://kagent.snowy-geological.ts.net/` returns 302 to `/oauth2/start` or
   `login.microsoftonline.com`, and `curl -s .../api/agents` returns 401 or a redirect, never
   JSON.
6. **The owner sees their own sessions.**
   - Sign in in a browser.
   - The agents list loads.
   - Sessions created from Botabot appear (same `oid`).
   - Start a chat with `k8s-helper`; it streams for longer than 30 s without being cut (the
     upstream timeout).
   - The new session appears in Botabot's session list as the owner's.
7. **Other people stay out.** From another tailnet member's device, the hostname doesn't connect
   (the tailnet policy test already asserts this). The outsider account signing in at Entra is
   refused at sign-in because the UI app requires assignment.
8. **The token refreshes.** After more than 30 minutes, the page still works without a new
   sign-in. In the oauth2-proxy logs, a refresh appears, not a fresh login.

## Open questions (for the owner)

1. **Which role does the UI route require: `Botabot.Admin` or `Botabot.User`?** The UI exposes
   creating and editing agents and model configs, which Botabot's route does not. The
   recommendation is `Botabot.Admin`, plus assigning it to the owner in tofu. Today the owner
   holds only `Botabot.User`.
2. **Should all of `/api/` be forwarded on the UI route, or an allow-list of the services the UI
   calls?** All of it is simpler and owner-only. An allow-list means listing the UI's calls from
   its network log first.
3. **Should the cookie secret be generated in tofu (it lands in local state, like the other lab
   secrets) or on the VM?** The recommendation is tofu, for one source.
4. **Should `ui.externalUrl` be set**, so agents' share links point at the tailnet URL?
5. **Should `kagent-entra` on 8083 strip `x-user-id` and `x-agent-name` too?** The chart's nginx
   comment says trusted-proxy mode has an "internal agent path" public callers must not enter
   via those headers. The existing Botabot route forwards client headers untouched. Recommended
   as a small follow-up once kagent's handling is confirmed (below), independent of the UI.

## Could not verify (the builder checks these)

- **Whether kagent 1.0.1's controller honours `x-user-id`/`x-agent-name` from a request that
  also carries a valid user JWT.** If it does, open question 5 is a real gap on today's `kagent`
  route, not just hygiene.
- **The exact labels the Tailscale operator puts on the Ingress's proxy pod.** No proxy exists
  yet; only the operator pod is running. Also whether that proxy sends `X-Forwarded-Proto`. The
  absolute `--redirect-url` makes it unnecessary.
- **oauth2-proxy's path-based upstream matching** (prefix, longest-first) and
  `injectRequestHeaders` with `claim: access_token` on the pinned version. The alpha-config docs
  list both, but they are alpha.
- **Whether the controller's MCP and A2A endpoints accept `Host: kagent.snowy-geological.ts.net`
  and the browser's `Origin`.** `kagent-gateway.yaml` notes that the MCP endpoint rejects some
  Host headers. If it refuses this one, set `passHostHeader: false` on the API upstreams (the
  Host is then the gateway's Service name, as for Botabot).
- **That agentgateway v1.8.1 renders the second listener onto the same Deployment and
  Service** (expected for one Gateway, not yet tried here).
- **Which Entra role claims end up in the access token when the owner has both roles.** Both
  values should appear in `roles`.
- **Whether Substrate's egress admits a sandbox to the `kagent` gateway at all.** This decides
  `refused` vs `http:401` in check `kagent_ui_gw`.
