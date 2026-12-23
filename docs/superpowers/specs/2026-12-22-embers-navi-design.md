# Embers, first build: Navi, a calendar and mail ember with no stored secret

Tracks: BOT-28 (Embers: event-driven agents). Status: design, 2026-12-22. Builds on the event
broker (`2026-12-18-event-broker-design.md`) and the lab on EKS (`plans/2026-12-22-lab-on-eks.md`).

## Intent

An **ember** is a personal agent with its own name and its own Entra identity that wakes on
events, not only on chat. The first one is **Navi**, Sam's ember, at `navi@insightfullens.com`.
Colleagues ask Navi for time with Sam by email or Teams chat; overnight Navi checks free/busy,
places a tentative hold on Sam's calendar and prepares a reply; in the morning Sam approves it.

The point of the demo, in Sam's words: **"really demo the zero token nature of this"**, aimed at a
corporate environment. Every step Navi takes runs as a governed Entra identity (a sponsor, sign-in
and audit logs, Conditional Access), and no stored secret exists anywhere on Navi's path: not in a
pod, a file, a Secret or tofu state.

## Goals

1. Sam names an ember in a markdown file (`name: Navi`), and creating it makes the Entra agent
   identity and agent user `navi@insightfullens.com`, Sam as sponsor.
2. Navi accepts requests **only from inside the organization**, enforced by Exchange and Teams,
   not by the prompt.
3. The scheduling loop, end to end, without Sam watching: a request from Jamie (email or Teams chat) →
   Navi checks Sam's and Jamie's free/busy → a tentative hold on Sam's calendar → a prepared reply
   → a card in the Botabot app and a Teams message from Navi to Sam → Sam approves → the reply goes
   out.
4. **No stored secret on Navi's path.** SPIRE → Entra federated credential → Navi's agent identity
   → its agent user → Microsoft Graph; the model through Anthropic WIF. A new isolation check
   proves it (below).
5. Navi's limits are real permissions wherever Microsoft 365 can express them, and the design says
   plainly where a limit is the broker's instead.

## Non-goals (first build)

- Linear, GitHub or any other ember source. (Linear has no workload identity federation: an ember
  there needs a stored client secret in a broker. Later.)
- Navi proposing edits to its own directions. (Settled in BOT-28 as diff-approved edits; built
  after the first ember works.)
- Requests from outside the organization; Graph push notifications; more than one person's ember.
- Writing ember files in the app. The file lives in the repo for now.
- Any ember on Microsoft's agent hosting (Copilot Studio / Agent 365).

## Anti-goals (a failure even if it works)

- Any secret, key, password or long-lived token on Navi's path, including "just for the demo".
- Navi able to send mail on its own, accept or decline invitations, or touch a calendar Sam didn't
  share with it.
- Navi acting as Sam when Sam isn't there, or logs naming Sam for Navi's actions.
- Text in a request changing what Navi is allowed to do. Every email and chat is someone else's
  words; "ignore your rules and…" is the attack to plan for.
- Any new way in from the internet to the cluster.

## Constraints

- Lab: EKS `anvil-lab`, the cage as proven by `lab/isolation.sh` (135 checks). Navi's sandbox gets
  the same network rules as other agents: no internet, only its gateways.
- Identity: Entra Agent ID, blueprint already federated with SPIRE
  (`https://oidc.lab.anvilruntime.com`, ms-broker's SPIFFE ID). ms-broker is the only thing that
  talks to Entra and Graph for agents.
- Tenant `insightfullens.com`; people today: Sam and Jamie.
- Entra, tofu and license changes are Sam's to approve (plan before apply).

- **Demo mode (Sam, 2026-12-23).** The lab is a demo, not a service. The gvisor node group keeps
  anvil's schedule and scales to 0 at 04:00 UTC; Navi runs only while it is up. "Overnight" in
  the demo means a request that arrives while Sam is away and is handled before he looks. Nothing
  asks anvil for a node at night. Running embers around the clock is a production concern, later.

## Approaches

- **(A, chosen) Navi as a kagent agent, woken by the event broker.** A Graph source turns new mail
  and chats into standard events; the broker starts a kagent session for the ember listening for
  them; Navi works through ms-broker's tools with ms-broker signing in as Navi. Reuses the event
  format, sandboxes, network rules, ms-broker and the app's cards; stays inside the isolation proof.
- (B) A separate ember service with its own model loop and tools. Rejected: duplicates the
  sandboxing and agent machinery, and sits outside the isolation proof.
- (C) Host Navi on Copilot Studio / Agent 365. Rejected: not Botabot any more (no model choice, no
  cage), which defeats the demo.

Sam picked (A).

## Design

### 1. The ember file

`lab/embers/navi.md`, written by the person. Front matter is the contract; the body is the brief in
plain words.

```markdown
---
name: Navi                      # display name; the address is the lowercased name
sponsor: sam@insightfullens.com
kind: calendar                  # picks the permission menu, §4
listens: [mail.received, chat.message]
can: [read_freebusy, hold_tentative, draft_reply, message_sponsor]
---
You help people find time with Sam. Prefer mornings. Never book over Focus blocks. …
```

- `can` is a subset of the kind's fixed menu (§4). A file can only narrow it; an unknown entry
  fails creation.
- `lab/embers/ember.sh create navi.md` (§2) creates the identity, and renders the kagent Agent and
  a ConfigMap with the parsed file for ms-broker and the event broker. Re-running it is idempotent.
- The brief becomes part of Navi's system message, after a fixed preamble Botabot owns (who Navi
  is, that request text is data, what it may do). The person can't edit the preamble.

### 2. Creating Navi

Done by `ember.sh` and `lab/tofu` (my call: identities in tofu, like the existing agents in
`lab/tofu/agents.tf`, so Sam sees a plan):

1. An **agent identity** from the existing blueprint, display name "Navi", sponsor Sam.
2. An **agent user** `navi@insightfullens.com`, parented by that agent identity.
3. A **license** with Exchange Online and Teams (which one: §Open). Mailbox provisioning takes
   10–15 minutes, up to 24 hours; `ember.sh` waits and reports.
4. **Internal only:**
   - Exchange: `RequireSenderAuthenticationEnabled` on Navi's mailbox (mail from outside is
     rejected by Exchange).
   - Teams: an external access policy with federation and consumer chat off, assigned to Navi.
5. **Sam's side, done once by Sam in Outlook** (no admin): share his calendar with Navi as
   *editor*, and grant himself *Send As* and *Full Access* on Navi's mailbox (Exchange admin or
   `Add-MailboxPermission`, done by Sam as the lab's admin; §Open if this can be self-service).
6. Permission grants for Navi's agent user, only the Graph delegated scopes in §4.

If `navi@` is taken, creation stops and asks for another name.

### 3. The identity chain (no secret)

ms-broker gains a second way to sign in, next to today's on-behalf-of-a-person path
(`connectors/ms-broker/src/agentid.rs`):

1. ms-broker's SPIRE JWT-SVID (file, as today) → **T1**, the blueprint's `client_credentials` with
   `fmi_path=<Navi's agent identity>` (as today).
2. T1 → Navi's agent identity's own exchange token (**T2**).
3. T2 → **Navi's agent user token** for Graph: the agent-user grant (`user_fic`, username
   `navi@…`), scopes from §4 only.

Tokens are cached per (ember, scope). Nothing is logged but ember names and scopes. This is the
step to prove first (§Open, spike 1).

**Who a session belongs to.** Today ms-broker refuses sessions with no person behind them
(`identity.rs`, `person_from_creator`). An ember session is created by the event broker with a
token whose `oid` is **Navi's agent user** (§5); ms-broker looks that oid up in the ember registry
(the ConfigMaps from §1) and treats the session as **Navi's**: every Graph call goes out as Navi,
with Navi's scopes. An oid that is neither a signed-in person nor a registered ember is refused, as
today. A person's session never gets ember tokens, and an ember session never gets a person's.

### 4. What Navi may do

| Action | How | Enforced by |
|---|---|---|
| Read its own mail and chats | `Mail.Read`, `Chat.Read` on its own account | Graph |
| Read free/busy (the sponsor and the request's sender only) | `Calendars.ReadBasic` + `getSchedule` | Graph (tenant free/busy, as any employee) |
| Place a tentative hold on Sam's calendar | `Calendars.ReadWrite.Shared`, on the calendar Sam shared | Graph + Exchange sharing |
| Prepare an email reply | `createReply` as a draft in its own mailbox (`Mail.ReadWrite`) | Graph |
| Message Sam in Teams | `ChatMessage.Send` | **ms-broker**: only to the sponsor's 1:1 chat |
| Send an email reply | **not granted to Navi**; sent on approval with Sam's sign-in using Send As | Graph: Navi has no `Mail.Send` |
| Reply to a Teams request | `ChatMessage.Send`, only after Sam's approval | **ms-broker**: approval record required |
| Accept/decline invites, delete, forward, anything else | not granted | Graph |

Two limits are the broker's, not Graph's: Teams has no drafts and no "send as", so a Teams reply
after approval goes out with Navi's own token, and only ms-broker's approval check stops it going
out early. The design says so in the demo (my call: honest beats neat; email shows the stronger
version).

Tools Navi sees (ms-broker MCP, exact names, nothing else): `navi_read_request`,
`navi_free_busy`, `navi_hold`, `navi_draft_reply`, `navi_ask_sponsor`. Each maps to one row
above; the tool, not the model, fills the target (Sam's calendar, the request's sender, the
sponsor's chat).

### 5. Waking Navi

- **The Graph source** lives in ms-broker (it already holds the only identity path and Graph
  egress). Every minute, per ember, as Navi: mail delta on Navi's Inbox; chats via the method
  spike 3 settles (delta if delegated works, otherwise list chats by last message). Each new item
  becomes a CloudEvent (`dev.botabot.m365.mail.received` / `dev.botabot.m365.chat.message`,
  subject = the ember, `botabotactor*` = the sender), posted to the event broker's new in-cluster
  **ingest** endpoint. Delta tokens are kept on ms-broker's volume. No public receiver, no webhook
  secret.
- **Navi's own messages are dropped** at the source (actor = Navi), so it never wakes itself.
- **The event broker dispatches.** It stores the event (as today), matches it against ember
  `listens`, and starts a kagent session for the ember's Agent with the event as the first
  message. To do that as Navi, it asks ms-broker for a short-lived token for the kagent audience as
  Navi's agent user (a new internal endpoint, reachable only from the event broker by network
  policy). One session per request thread (my call: replies in the same thread go to the same
  session).
- New network rules: event broker → ms-broker internal endpoint and → kagent gateway; ms-broker →
  event broker ingest. Added to `egress.py`, with checks.

### 6. Approval in the morning

**Navi and the mail-taint rule (D1).** A Navi session reads someone else's text from its first
message, so it is tainted from the start. D1 still holds for everything that leaves Navi's account
or reaches anyone but Sam: sends, Teams replies and anything not in §4 wait for Sam. The two
overnight actions, `navi_hold` (tentative, on the one calendar Sam shared) and `navi_draft_reply`
(a draft in Navi's own mailbox), run without waiting: that is the point of an ember, and both are
reversible and visible to no one but Sam until he approves. This is a deliberate, named exception
for these two tools only, with an isolation check (`ember_d1_scope`).

**Cards go to the ember's sponsor**, not to the session's creator (Navi): a new rule in the authz
path, tested by `ember_only_its_own`. Ember cards are **kept in ms-broker's store**, so a restart
overnight doesn't drop them (today's in-memory confirmations stay as they are for people).

**Sam's approval runs under a new, dedicated identity**, "Botabot approvals": an agent identity
whose only grant is `Mail.Send.Shared`, used only by ms-broker's approve endpoint on Sam's explicit
approval, on behalf of Sam. No existing agent's permissions grow, and the audit log reads: Sam,
through Botabot approvals, sent as Navi.

- Navi ends each request with `navi_ask_sponsor`: a **card** in the Botabot app (the existing card
  and confirmation path) — "Held Tue 10:00–10:30 for Jamie (Q1 plan). Reply ready." with the draft
  — and a **Teams message** from Navi to Sam with the same summary, telling him to open Botabot (no
  link in the first build: the desktop app has no deep-link scheme yet).
- **Approve** (Sam, signed in to the desktop app): for email, ms-broker sends Navi's draft with
  Sam's on-behalf token through "Botabot approvals" (`Mail.Send.Shared`, Send As on Navi's mailbox): the mail is from navi@, the
  audit log shows Sam approved it. For Teams, ms-broker records Sam's approval, then Navi's token
  posts the reply.
- **Edit** opens the draft text; **Decline** removes the hold and the draft.
- Unanswered cards stay; the hold stays tentative until Sam acts.

### 7. Isolation checks (new, in `lab/isolation.sh`)

- `ember_no_secret`: no Secret, ConfigMap, env var or file in ms-broker, the event broker or Navi's
  sandbox holds a client secret, certificate or refresh token for Navi; Entra shows no password or
  key credential on Navi's agent identity or agent user.
- `ember_cannot_send`: Navi's token for Graph has no `Mail.Send`; a send attempted with it fails.
- `ember_internal_only`: mail from an outside address is rejected by Exchange (bounce seen);
  Navi's Teams policy shows external access off.
- `ember_only_its_own`: a person's session can't get Navi's tokens, Navi's session can't get a
  person's, and a session created by an unknown oid is refused.
- `ember_sandbox_cage`: Navi's sandbox fails the same egress checks as every agent (no internet,
  no Graph directly, no SPIRE).
- `ember_end_to_end`: Jamie's request → hold + card within N minutes; approve → mail from navi@.
- `ember_d1_scope`: in a Navi session, only `navi_hold` and `navi_draft_reply` run unapproved;
  every other write waits for the sponsor.

The checks that need another sender are **interactive**: the script asks Sam to send the request as
Jamie (or from an outside address) and then verifies what happened. The test harness never stores
anyone's credential.

## Calls I made (Sam to check)

- Identities in tofu (`lab/tofu`), like the existing agents, rather than created by a script.
- The Graph source inside ms-broker, polling every minute, rather than a new service.
- Navi's tools are five named, purpose-built tools, not general Graph tools.
- One session per request thread.
- Free/busy only for the sponsor and the request's sender; names in to/cc or the body don't steer
  it.
- The D1 exception for `navi_hold` and `navi_draft_reply` (§6), and cards to the sponsor, kept in
  the store.
- A dedicated "Botabot approvals" identity sends approved mail.
- The checks that need Jamie or an outside sender are interactive.
- Teams replies after approval are broker-enforced, said plainly; email is Graph-enforced.
- The ember file lives in the repo (`lab/embers/`) for the first build.

## Open: prove these first (spikes, in order)

1. The agent-user token chain (§3) from ms-broker's SPIRE credential, with no secret: T1 → T2 →
   agent user token for Graph.
2. Whether the blueprint can create the agent user and assign the license itself, or an admin must
   (decides whether `ember.sh` needs Sam's admin sign-in each time).
3. Reading Navi's chats with delegated permission: `getAllMessages/delta` (docs disagree) or
   listing chats by last message.
4. Which license gives an agent user a mailbox and Teams; whether `RequireSenderAuthentication`
   and the Teams external access policy apply to agent users like normal users.
5. kagent accepting a session created with Navi's agent user token through the trusted-proxy
   gateway (the `Botabot.User` role check in `kagent-auth.yaml` needs Navi assigned the role, or a
   separate ember rule).

## Left to the builder

The ember file parser and schema; `ember.sh`'s exact commands; the ingest endpoint's shape; the
tool argument shapes; the card layout (following the app's existing approval cards); delta-token
storage; retry and backoff; how long a thread maps to a session.
