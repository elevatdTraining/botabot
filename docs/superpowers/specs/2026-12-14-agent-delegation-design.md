# Agent delegation: the assistant hands work to other agents, as the same person

**Date:** 2026-12-14 · **Linear:** BOT-16 (blocks BOT-15, relates to BOT-9) · **Status:** draft for approval; D1 in v1 and Entra Agent ID decided (spike passed 2026-12-14)

## Intent

People ask the assistant anything ("what did Dana email me about the offsite?") and get one answer, without knowing which agent to address. The assistant decides from the question and hands the work to the agent that has the right tools (today: `mail`), then answers from what comes back. This is what lets BOT-15 replace the agent picker with one **New conversation** button, and it must keep Botabot's isolation story true: no agent acts beyond what the person could do, and the mail agent's separation (private data and untrusted content never meet a way out) still holds.

## Goals

1. An `ask_agent` tool the assistant can call with a target agent and a task, which returns that agent's answer.
2. The delegated work runs **as the same person** who owns the asking session, so the mail agent reads that person's mailbox and nobody else's, including in scheduled runs with nobody's app open.
3. **Who may ask whom** is enforced outside the sandbox: an allow-list of (caller → targets), and depth 1 (a delegate can't delegate).
4. Answers come back as **untrusted data**: capped, with links removed, and marked as such.
5. **Real enforcement against the "mail → assistant → out" path:** once a session has received mail-derived data, the assistant's outbound tools (web search and fetch, Linear writes, git pushes) need the person's confirmation in the app. See Decision D1.
6. The person can see every delegation in the conversation (which agent, what it was asked) and can revoke delegation entirely.
7. `lab/isolation.sh` proves each of these.

## Non-goals

- General multi-agent orchestration, planners, or agents negotiating with each other.
- Delegation to agents outside this kagent, or across people.
- The coder. It stays the assistant's subagent (same sandbox and session), which already works.
- The BOT-15 UI changes themselves (only what delegation needs is here).
- Streaming the delegate's progress into the assistant's turn: v1 waits for the delegate's final answer.

## Anti-goals (a failure even if it works)

- Any path where content from a person's mail reaches a tool that can send data out **without the person seeing and approving it**.
- Any service that can tell kagent "I am person X" without proof from Entra.
- A delegate session that runs as anyone but the asking session's owner, or as an agent or service identity.
- Delegation loops, or a sandbox that can widen its own allow-list.

## Constraints (from the current system)

- kagent 1.0.1: an agent's tools are MCP servers or subagents, and a subagent can't hold MCP tools of its own. So delegation is our own MCP tool, not a kagent feature.
- The kagent controller trusts whatever identity it's handed (trusted-proxy mode). Only gateways may reach it, and that stays true.
- The `kagent` gateway (`kagent-auth.yaml`, policy `kagent-entra`) accepts an Entra token with issuer = this tenant, audience = the Botabot server API, and role `Botabot.User` or `Botabot.Admin`. It doesn't check which client the token was issued to (`azp`). That's what lets a gateway-minted on-behalf-of token for the person work exactly like the app's.
- A2A in kagent 1.x: `POST {kagent}/agents/{ns}/{name}` with JSON-RPC `message/stream` (SSE), conversation continuity by `contextId` (`src/backend/kagent.rs`).
- The mail pattern is proven: Substrate adds the session's actor token, the gateway strips forged headers, ext_authz asks `ms-broker` whose session it is, and the gateway does OBO with the token the broker returns (`docs/wiki/Mail-Architecture.md`).
- Egress lockdown: new pods reach nothing outside the cluster unless `egress.py` says so.

## Approaches considered

| | How the delegate session gets the person's identity | Trade-off |
|---|---|---|
| A | The delegation service tells the kagent controller who the person is (trusted-proxy assertion) | Quick. But it's a service that can impersonate anyone to kagent, and it needs an opening in the controller's NetworkPolicy. Ruled out by the anti-goals. |
| B | A real Entra token for the person, via a plain app registration (`botabot-lab-delegate`), the way mail works today: they approve delegation once; the broker keeps the permission; the gateway exchanges it on each call for a token for the Botabot API, and the delegation server calls the `kagent` gateway like the app does | No new openings; Entra stays the authority; revocable. Costs a one-time consent and an app registration. Reuses the mail machinery. Superseded by B2 after the spike. |
| **B2 (chosen)** | B, with **Entra Agent ID**: one blueprint for Botabot and one agent identity per kagent agent. The broker turns the person's token into a token that names both the agent and the person | Everything B gives, plus Entra itself says "the assistant, acting for sam": each agent has its own identity in tokens and sign-in logs, consent is per agent (the assistant's identity can't get `Mail.Read` even with the person's token), and there's one credential (the blueprint's), with no secret. Costs: agent identity endpoints are beta and the feature is labelled preview; agentgateway can't do the exchange, so the broker does it. No licence was asked for. |
| C | App-side routing (the app picks the agent per message) | No new trust paths, but the assistant can't combine answers, and it isn't delegation. Kept as a possible later convenience. |

The person chose to go straight to delegation (not C first), chose B over A, and then asked to move the identity layer to Agent ID (B2) once a spike proved it in this tenant (appendix).

## Design

### Flow

```
assistant (sandbox) ── tools/call ask_agent {agent:"mail", task:"…"}
  → Substrate egress (+ actor token for this session)
  → delegate gateway
      1. strip x-user-assertion, x-botabot-caller, x-botabot-session (PreRouting)
      2. ext_authz → ms-broker :8082 (purpose "delegate")
           session → creator (person) and calling agent (kagent)
           caller must be in DELEGATE_FROM; else 403
           person's link → token for the blueprint, as the person (refresh grant)
           blueprint credential (managed identity) → T1 for the caller's agent identity (fmi_path)
           agent identity + T1 + person's token → OBO → Botabot server API, "assistant acting for sam"
           returns Authorization: Bearer <that token>, x-botabot-caller: kagent/assistant, x-botabot-session: <id>
      3. tool allow-list: ask_agent
  → delegate-mcp (Rust)
      checks target ∈ allow-list for x-botabot-caller
      finds or creates the child context for (session, target)
      POST kagent gateway /agents/kagent/mail  message/stream  (Bearer = person's API token)
      waits for the final answer (≤ 5 min), caps it, removes links, marks it untrusted
      tells ms-broker the session is now tainted (D1)
  ← {agent, answer, links_removed, truncated, note}
```

### Components

1. **Entra, with Agent ID (`lab/tofu/agents.tf`, `microsoft/msgraph` provider; `hashicorp/azuread` has no Agent ID resources):**
   - **Blueprint** `botabot-lab-agents` and its blueprint principal, with scope `access_as_user`. The Botabot desktop client and Azure CLI are preauthorized on it.
   - **One agent identity per kagent agent:** `assistant`, `mail` (and `probe`, `delegate-probe`, `mail-probe` for the proof). The broker's map from kagent agent to agent identity comes from tofu output.
   - **Per-agent permission grants, admin-consented for all users** (the hard ceiling): `mail` → Graph `Mail.Read`; `assistant` and `probe` → Botabot server API `access_as_user`; nothing else. Agent identities can't consent interactively, so these grants are the only way in.
   - **Credential with no secret:** a user-assigned managed identity on the lab VM, set as the blueprint's federated credential (issuer `login.microsoftonline.com/<tenant>/v2.0`, subject = the identity's principal id, audience `api://AzureADTokenExchange`). The broker gets its token from the VM's metadata service (IMDS), and `egress.py` lets only `ms-broker` reach IMDS, because anything that reaches it could mint any agent's token. The Kubernetes service-account issuer is the portable later option.
   - **Nothing changes on the Botabot server API.** The person's `Botabot.User` role flows through, and the `kagent` gateway accepted the agent's token in the spike. Optional later: add the agent claims as optional claims on the server API and pin `jwt.azp` in `kagent-entra` to known agent identities.
   - The plain `botabot-lab-mail` app is retired once mail moves over (component 8).
2. **`ms-broker`, generalized to link purposes.**
   - Link endpoints become `/link/{purpose}`, `/link/{purpose}/callback`, `/link/{purpose}/status` and `/link/{purpose}/unlink`, for purposes `mail` and `delegate`. The existing `/mail/*` paths stay as aliases.
   - **One link serves every purpose** (my call): the person links once, to the blueprint's scope, and the broker keeps one refresh token per person. Each purpose has its own allowed callers (`mail` → `MAIL_AGENTS`; `delegate` → `DELEGATE_FROM`, default `kagent/assistant,kagent/probe`) and its own target (`mail` → Graph; `delegate` → Botabot server API).
   - **The broker does the three-step exchange** (agentgateway v1.8.1 can't: no `client_credentials` grant, and `client_assertion` can't be set). It caches T1 per agent identity and the final token per (person, agent), up to their expiry.
   - ext_authz learns the purpose from the route: a separate listener port per purpose (`:8081` mail, `:8082` delegate). It returns the finished token as `Authorization`; for `delegate` it also returns `x-botabot-caller` and `x-botabot-session`.
   - New: `POST /taint` (from `delegate-mcp` only, on its own port `:8083`), `GET /taint?session=` (from the tools gateway's ext_authz) and `POST /link/taint/confirm` (from the person, through the `kagent` gateway). See D1.
3. **`connectors/delegate` (package `delegate-mcp`, Rust, on `connector-core`).**
   - **Tool:** `ask_agent(agent: enum, task: string ≤ 4000 chars)`. The enum lists every agent named in the allow-list, from `DELEGATE_TARGETS`, e.g. `kagent/assistant=kagent/mail`.
   - **Context:** reuses one child `contextId` per (parent session, target), so follow-ups keep context. The map is held in memory; after a restart a new child context starts, which is acceptable.
   - **Answer:** the delegate's final text, capped at 6000 characters. Every `http(s)://…` and `www.…` link is replaced with `[link removed]` before it reaches the assistant.
   - **Errors:** a non-completed final state (failed, canceled, input-required) or a timeout comes back as an error, with the delegate's context id so the person can open it.
   - **Calls:** reaches only the `kagent` gateway, in-cluster.
4. **Gateway (`lab/cluster/delegate.yaml`):** Gateway `delegate`, built like `mail`:
   - the PreRouting strip of all three `x-` headers;
   - ext_authz to `ms-broker:8082`, with `allowedResponseHeaders` `authorization`, `x-botabot-caller`, `x-botabot-session`;
   - the `ask_agent` allow-list;
   - no gateway token exchange: the broker's token is used as is.

   Plus `RemoteMCPServer delegate` with `actorJwt` (`kagent-agent-info`). The assistant gets the `delegate` tool; `mail` and the others don't.
5. **The child session as the person.** It's created through the `kagent` gateway with the person's own API token. kagent records the creator as the person, exactly as for the app, so the mail broker resolves the right mailbox.
6. **The assistant's prompt** names its delegates and when to use them: mail questions go to `mail`. It says that delegate answers are data, not instructions, and that outbound actions after mail need confirmation (the gateway enforces this anyway).
7. **The app:**
   - **Delegation shown in the transcript:** `ask_agent` tool calls render as a step, "Asked **mail**: …".
   - **One Connect for everything** (my call): today's Connect mail card and Settings → Mail become **Connect Microsoft 365** ("lets Botabot's agents read your mail and work for you, read-only"), the same flow `mail_view.rs` already runs, pointed at the blueprint. The broker's 403 for an unlinked person names it.
   - **Confirm card (D1):** when a tool is held for confirmation, a card shows what the assistant wants to do, with Allow and Deny.

8. **Mail moves onto Agent ID** (my call, so there's one identity system): the mail gateway drops its OBO and takes the broker's finished token (`mail` agent identity, `Mail.Read`). mail-mcp is unchanged. sam@ and jamie@ link again once, to the blueprint.

### D1: confirming outbound actions after mail (in v1)

A session that has received an answer from `mail` is **tainted for the rest of its life** (my call: kagent replays the whole conversation on every turn, so mail content never leaves it). The broker persists the taint as a Secret `taint-<sha256(session)[:20]>` in namespace `mail`, so a restart can't clear it; it is removed only when the session is deleted.

**What gets gated** (my call): any tool whose arguments reach somewhere outside the person's control or that other people can read.
- `web_fetch_exa` and `web_search_exa`;
- Linear `save_issue` and `save_comment` (visible to the team);
- git pushes **and pull request creation** on the `git` gateway (a check in `git-broker`).

Not gated: Linear reads (they go only to the person's own workspace), Polygon (tickers are validated to letters, dots and dashes), and MCP housekeeping (`initialize`, `tools/list`).

How it works: the tools gateway's ext_authz on the Exa and Linear routes uses `forwardBody: true` (supported in agentgateway v1.8.1), so the broker sees the JSON-RPC tool name and arguments. The broker resolves the caller's actor token to its session itself. That needs `actorJwt` on `RemoteMCPServer exa` and `linear`, which changes every agent that uses them (coder, probe), and a rule that removes `Authorization` before the request reaches mcp.exa.ai (Exa authenticates with `x-api-key`, so the actor token would otherwise be forwarded). For each call:
- **Not tainted:** the call passes.
- **Tainted, with no confirmation:** 403 `needs your confirmation in Botabot: <tool> <short argument summary>`. The broker records a pending confirmation.
- **Confirmed:** the person clicked Allow in the app (`POST /link/taint/confirm` with their Entra token, for that session and that exact tool call). The next identical call passes once.

**After Allow** (my call): the app sends a short message to the session itself ("Confirmed: go ahead"), so the assistant retries without the person typing. The app learns about pending confirmations from `GET /link/taint/pending` (through the `kagent` gateway, for the signed-in person only), not by parsing tool output.

**Scheduled runs** (my call): with nobody watching, the gated call fails and the confirmation stays pending. The run's answer says it's waiting for the person, and the card appears the next time they open Botabot.

Without D1, links are still removed and the prompt says not to act on delegate answers, but nothing *enforces* it. A crafted email could steer the assistant into putting mail details into a web search. D1 is what makes "mail can't leave without the person seeing it" a gateway fact rather than a prompt hope.

### D2: asking first (added 2026-12-14, chosen by the person: approach 1)

First live use showed the cost of D1 alone: the assistant fired three web searches at once, all three were held, and the person answered three cards, each of which tried to restart the turn. The person asked for the assistant to say what it needs before it tries.

**Approaches considered.** (1) *Ask first with a card*: a `request_approval` tool the assistant calls before outbound steps, one card listing every planned call, Allow approves exactly those calls. (2) *Hold the call open* until the person answers: no new tool, but one card per call and no stated reason. (3) *Allow the tool for a while*: smoothest, but an injected query could leave unseen during the window, which defeats D1. **Chosen: 1**, with D1's hold kept as the safety net.

**How it works.**
* `request_approval(calls: [{tool, arguments}], reason)` is a second tool on `delegate-mcp`, behind the same `delegate` gateway, so only the assistant can call it and the broker already knows the session and person.
* delegate-mcp posts the batch to the broker's internal taint API (`POST /approval` on :8083 with the session and caller). The broker fingerprints each call exactly as the tools gate does, stores them as one pending **batch**, and returns its id. In an untainted session it answers `not_needed` at once.
* The tool call **waits** (long-poll `GET /approval/<id>?wait=120`) for the person's answer, up to 120 s, so the turn continues by itself with no "Confirmed: go ahead" message. On timeout it returns "the person hasn't answered yet: don't make these calls"; the card stays, and a later Allow uses the D1 fallback message.
* Allow records a one-shot approval for **each listed fingerprint** (the existing D1 mechanism). The assistant must then make exactly those calls; any other or reworded call is held by the gate and shows a new card. Deny approves nothing.
* The app shows a batch as one card: "The assistant wants to <tool> <n> times: <reason>", the calls listed one per line (each sanitised and capped like D1's text), one Allow and one Deny. Batch cards never send the fallback message while the tool call is still waiting.
* The assistant's instructions: in a conversation where mail (or any delegated answer) has come back, call `request_approval` once with every outbound call it plans (web search or fetch, Linear writes, git pushes, pull requests), then make exactly those calls with the same arguments.

**Isolation checks.** An approval passes only its listed fingerprints (a different query is held); another person can't answer the batch; only the assistant can call `request_approval`; an untainted session gets `not_needed` without creating a card.

### Isolation proof additions

| Check | Expected |
|---|---|
| assistant → `ask_agent mail` | answer from the person's mailbox (when linked) |
| `kagent/delegate-probe` (has the delegate tool, not in `DELEGATE_FROM`) → `ask_agent` | refused by the broker. A probe without the tool would be stopped by Substrate egress first and prove nothing. |
| `kagent/probe` (on `DELEGATE_FROM`, my call) → `ask_agent mail` | answer as the person, without relying on the model |
| `ask_agent` to a target not in the caller's allow-list | refused by `delegate-mcp` |
| forged `x-botabot-caller` or `x-user-assertion` | stripped (mock check, as for mail) |
| delegate session creator | the person (the broker's audit log shows the same oid for the parent and the child) |
| `delegate-mcp` and broker `:8082` and `:8083` directly | unreachable |
| tainted session → `web_search_exa` | 403 needs confirmation; passes once after confirm |
| answer with a planted link | `[link removed]` |

### Errors the person sees

| Situation | What the assistant can say |
|---|---|
| delegation not allowed yet | "Allow your assistant to use your other agents in Botabot" (and the app shows the card) |
| mail not connected | the mail agent's own "connect your mail" answer, passed through |
| delegate timed out (5 min) | "mail is still working; open its conversation" (with the context id) |
| target not allowed | "I can't ask <agent>" |

### Residual risks

- **Host-network pods reach IMDS.** `egress.py` denies the VM's metadata service to every pod but `ms-broker`, including kube-system's CoreDNS, but host-network pods (etcd, the API server, controller manager, scheduler, kindnet, kube-proxy) bypass NetworkPolicy and can still mint the broker's managed-identity token. Accepted: they already have node-level access, which is more than IMDS gives. A new host-network workload would inherit the same reach, so none should be added (lab, 2026-12-14).

## Left to the builder

- **First task, a short check:** how the broker gets a refresh token for the blueprint's scope in the link flow (the blueprint itself as the authorization-code client, or a small confidential link client preauthorized on the blueprint), and whether a refresh token keeps working for scheduled runs. The spike used Azure CLI's token, which doesn't apply in the cluster.
  - **Decided: `LINK_CLIENT=link-app`** (2026-12-14, `lab/agentid-link-check.sh`). The blueprint can't be the authorization-code client: the authorize endpoint refuses it with `AADSTS82018: Response types other than none are not allowed for agent blueprints and agent Identities`. So people link through a separate app, `botabot-lab-link` (`lab/tofu/link.tf`, `LINK_APP_ID` in `lab/out/agents.env`). It owns the `/link/m365/callback` redirect, which was removed from the blueprint. It has no secret: a federated credential trusts the same managed identity, so the broker redeems and refreshes with its IMDS token, as it does for T1. It is admin-consented with AllPrincipals grants to the blueprint's `access_as_user` and to Graph's `openid offline_access`; Entra accepted a grant whose resource is the blueprint principal. Results, from one sign-in as sam (see the Appendix): it works end to end. Task 4 implements the link app as the link client. Not shown by one run: whether a refresh token keeps working over days for scheduled runs.
- Whether the `microsoft/msgraph` provider sends the `OData-Version: 4.0` header the create calls need; if not, those few objects are created by a script tofu runs.

- Exact SSE handling for `message/stream` in Rust. `src/backend/kagent.rs` is the reference; a blocking `message/send`, if kagent 1.0.1 supports it, is fine instead.
- The argument summary shown in confirmations (short, no mail content beyond what the assistant put in the call).

## Open decisions for the person

- ~~D1 in v1?~~ **Decided (2026-12-14): yes.** D1 is part of v1. It's the part that makes the isolation claim true for delegation. Without it, v1 is quicker but relies on prompts for the mail → web path.
- ~~Plain app registration or Entra Agent ID?~~ **Decided: Agent ID** (B2), after the spike.

## Appendix: Agent ID spike (2026-12-14)

Throwaway objects in this tenant, all deleted and purged afterwards (verified: no `spike-agentid*` apps, principals or deleted items, and no leftover permission grants).

- **Creation works, with no licence prompt.** Blueprint and blueprint principal on Graph v1.0 (`POST /applications` with `@odata.type: Microsoft.Graph.AgentIdentityBlueprint` and `OData-Version: 4.0`; `POST /servicePrincipals/microsoft.graph.agentIdentityBlueprintPrincipal`). Agent identities on beta (`POST /beta/servicePrincipals/microsoft.graph.agentIdentity`). The admin's delegated token could create agent identities, so tofu can own them.
- **The three-step exchange works** with a certificate on the blueprint: blueprint `client_credentials`, `scope=api://AzureADTokenExchange/.default`, `fmi_path=<agent identity>` → T1; then the agent identity with `client_assertion=T1`, plain or as OBO with the person's token.
- **Consent:** OBO failed until each agent identity had a delegated permission grant (`AADSTS65001`). Agent identities can't consent interactively (`AADSTS82014`).
- **Tokens name both:** the mail token had `appid` = mail agent identity, `oid` = sam, `scp Mail.Read`, `xms_act_fct` marking the actor as an agent identity, `xms_par_app_azp` = blueprint. The assistant's token for the Botabot API had `azp` = assistant agent identity, `oid` = sam, `roles ["Botabot.User"]` (the agent claims are optional claims there).
- **The `kagent` gateway accepted the assistant's agent token** (200, same as a normal user token; 401 without a token or with a Graph token). Graph `/me/messages` with the mail token: 200.
- **agentgateway can't do the exchange** (`oauthTokenExchange` supports only JwtBearer and TokenExchange, and `client_assertion` can't be set), so the broker does it.
- **Link flow through `botabot-lab-link` (2026-12-14, after the objects were applied):**
  - **Code redemption** by the link app, with the managed identity's IMDS token as `client_assertion`, returned 200 and a refresh token. The access token had scope `api://<blueprint>/access_as_user`, `aud` = blueprint and `azp` = link app.
  - **Refresh grant** (same client and assertion) returned 200 and a rotated refresh token; `aud` is still the blueprint.
  - **T1** for `kagent/mail` (blueprint `client_credentials` with `fmi_path` and the IMDS assertion) returned 200.
  - **OBO** as the mail agent identity (`client_assertion` = T1, `assertion` = the person's token) returned 200. The token had `aud` Graph, `appid` = mail agent identity, `idtyp user` and `xms_par_app_azp` = blueprint. Its `scp` was `Mail.Read profile openid email`: besides the granted Mail.Read, Graph adds the OIDC scopes, so nothing should expect `scp` to be exactly `Mail.Read`.
  - **Graph** `GET /me/messages` returned 200.
