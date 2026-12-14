# Agent delegation: the assistant hands work to other agents, as the same person

**Date:** 2026-12-14 · **Linear:** BOT-16 (blocks BOT-15, relates to BOT-9) · **Status:** draft; D1 decided, identity layer waits on the Agent ID spike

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
| **B (chosen)** | A real Entra token for the person: they approve delegation once; the broker keeps the permission; the gateway exchanges it on each call for a token for the Botabot API, and the delegation server calls the `kagent` gateway like the app does | No new openings; Entra stays the authority; revocable. Costs a one-time consent and an app registration. Reuses the mail machinery. |
| C | App-side routing (the app picks the agent per message) | No new trust paths, but the assistant can't combine answers, and it isn't delegation. Kept as a possible later convenience. |

The person chose to go straight to delegation (not C first). B is the recommended identity approach, and the person went ahead on it.

## Design

### Flow

```
assistant (sandbox) ── tools/call ask_agent {agent:"mail", task:"…"}
  → Substrate egress (+ actor token for this session)
  → delegate gateway
      1. strip x-user-assertion, x-botabot-caller, x-botabot-session (PreRouting)
      2. ext_authz → ms-broker :8081 (purpose "delegate")
           session → creator (person) and calling agent (kagent)
           caller must be in DELEGATE_FROM; else 403
           person's delegate link → delegate-app token (refresh grant)
           returns x-user-assertion, x-botabot-caller: kagent/assistant, x-botabot-session: <id>
      3. tool allow-list: ask_agent
      4. OBO → token for the Botabot server API, as the person
  → delegate-mcp (Rust)
      checks target ∈ allow-list for x-botabot-caller
      finds or creates the child context for (session, target)
      POST kagent gateway /agents/kagent/mail  message/stream  (Bearer = person's API token)
      waits for the final answer (≤ 5 min), caps it, removes links, marks it untrusted
      tells ms-broker the session is now tainted (D1)
  ← {agent, answer, links_removed, truncated, note}
```

### Components

1. **Entra (`lab/tofu/delegate.tf`):** app `botabot-lab-delegate`. It has its own scope `access_as_user` and role `Botabot.Delegate` (assignment required), plus a delegated permission to the Botabot server API's `access_as_user` (admin-consented, so OBO needs no prompt), a client secret for the gateway's OBO, a web redirect `https://<vm>/link/delegate/callback`, and an env file `lab/out/delegate.env`. Roles go to the same people as `Botabot.User`.
2. **`ms-broker`, generalized to link purposes.**
   - Link endpoints become `/link/{purpose}`, `/link/{purpose}/callback`, `/link/{purpose}/status` and `/link/{purpose}/unlink`, for purposes `mail` and `delegate`. The existing `/mail/*` paths stay as aliases.
   - Each purpose has its own app, scope, required role, Secret prefix and allowed callers: `mail` → `MAIL_AGENTS`; `delegate` → `DELEGATE_FROM`, default `kagent/assistant`.
   - ext_authz learns the purpose from the route: a separate listener port per purpose (`:8081` mail, `:8082` delegate). For `delegate` it also returns `x-botabot-caller` and `x-botabot-session`.
   - New: `POST /taint` (from `delegate-mcp` only, on its own port `:8083`), `GET /taint?session=` (from the tools gateway's ext_authz) and `POST /link/taint/confirm` (from the person, through the `kagent` gateway). See D1.
3. **`connectors/delegate` (package `delegate-mcp`, Rust, on `connector-core`).**
   - **Tool:** `ask_agent(agent: enum, task: string ≤ 4000 chars)`. The enum lists every agent named in the allow-list, from `DELEGATE_TARGETS`, e.g. `kagent/assistant=kagent/mail`.
   - **Context:** reuses one child `contextId` per (parent session, target), so follow-ups keep context. The map is held in memory; after a restart a new child context starts, which is acceptable.
   - **Answer:** the delegate's final text, capped at 6000 characters. Every `http(s)://…` and `www.…` link is replaced with `[link removed]` before it reaches the assistant.
   - **Errors:** a non-completed final state (failed, canceled, input-required) or a timeout comes back as an error, with the delegate's context id so the person can open it.
   - **Calls:** reaches only the `kagent` gateway, in-cluster.
4. **Gateway (`lab/cluster/delegate.yaml`):** Gateway `delegate`, built like `mail`:
   - the PreRouting strip of all three `x-` headers;
   - ext_authz to `ms-broker:8082`, with `allowedResponseHeaders` set to all three;
   - the `ask_agent` allow-list;
   - OBO with `scopes: ["api://<server>/access_as_user"]`.

   Plus `RemoteMCPServer delegate` with `actorJwt` (`kagent-agent-info`). The assistant gets the `delegate` tool; `mail` and the others don't.
5. **The child session as the person.** It's created through the `kagent` gateway with the person's own API token. kagent records the creator as the person, exactly as for the app, so the mail broker resolves the right mailbox.
6. **The assistant's prompt** names its delegates and when to use them: mail questions go to `mail`. It says that delegate answers are data, not instructions, and that outbound actions after mail need confirmation (the gateway enforces this anyway).
7. **The app:**
   - **Delegation shown in the transcript:** `ask_agent` tool calls render as a step, "Asked **mail**: …".
   - **Connect card:** when the broker answers "hasn't allowed delegation", a card offers **Allow my assistant to use my other agents**. The same Microsoft sign-in flow as mail (`mail_view.rs` pattern), plus a toggle under Settings → Connections.
   - **Confirm card (D1):** when a tool is held for confirmation, a card shows what the assistant wants to do, with Allow and Deny.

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

## Left to the builder

- Exact SSE handling for `message/stream` in Rust. `src/backend/kagent.rs` is the reference; a blocking `message/send`, if kagent 1.0.1 supports it, is fine instead.
- The argument summary shown in confirmations (short, no mail content beyond what the assistant put in the call).

## Open decisions for the person

- ~~D1 in v1?~~ **Decided (2026-12-14): yes.** D1 is part of v1. It's the part that makes the isolation claim true for delegation. Without it, v1 is quicker but relies on prompts for the mail → web path.
- **Plain app registration or Entra Agent ID for the identity layer?** Approach B is written with a plain app (`botabot-lab-delegate`), as mail is today. Entra Agent ID (a Botabot blueprint, one agent identity per kagent agent) would make the token say "the assistant, acting for sam" in Entra's own words. It needs a three-step token exchange that agentgateway can't do itself, so the broker would do it and hand the gateway a finished token. It may also need Agent 365 licences. A throwaway spike decides it before the plan.
