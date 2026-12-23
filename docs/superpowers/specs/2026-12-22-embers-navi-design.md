# Embers, first build: Navi, a calendar and mail ember with no stored secret

Tracks: BOT-28 (Embers: event-driven agents). Status: design, 2026-12-22; **revision 2,
2026-12-23** (the pinned assistant, both inboxes, replies from the supervisor). Builds on the event
broker (`2026-12-18-event-broker-design.md`) and the lab on EKS (`plans/2026-12-22-lab-on-eks.md`).

## Revision 2 (Sam, 2026-12-23): what changed and why

- **One assistant per person, in a pinned conversation.** There is no separate Embers page. Each
  person has one assistant, pinned at the top of the app. They ask it things ("what's my schedule
  today?", "did my boss email me?"), and the ember's own work appears in the same conversation as
  cards. Sam's assistant is called Navi.
- **Requests come from both places:** mail and chats sent to `navi@`, and internal mail in Sam's
  own Inbox, which Sam shares with Navi read-only.
- **Every reply comes from the supervisor, never from the agent** (Sam: in a regulated industry an
  agent mailbox sending business mail is the wrong answer). Navi never writes to anyone but Sam.
  When Sam approves, the reply goes out from Sam's own mailbox or Teams account, so it is a normal
  communication of his, under his retention and supervision, with his approval on record. Sam
  asked that switching to "from Navi" stays possible later; it is a contained change (§6).

## Intent

An **ember** is a person's own assistant: it has a name and its own Entra identity, and it wakes
on events as well as answering in chat. The first one is **Navi**, Sam's, at
`navi@insightfullens.com`. Sam talks to Navi in a conversation pinned at the top of the app.
Colleagues ask for time with Sam by writing to Navi, or by writing to Sam; while Sam is away Navi
checks free/busy, places a tentative hold on Sam's calendar and prepares a reply; when Sam is back
he approves it in the pinned conversation and the reply goes out **from Sam**.

The point of the demo, in Sam's words: **"really demo the zero token nature of this"**, aimed at a
corporate environment. Every step Navi takes runs as a governed Entra identity (a sponsor, sign-in
and audit logs, Conditional Access), and no stored secret exists anywhere on Navi's path: not in a
pod, a file, a Secret or tofu state.

## Goals

1. Sam names an ember in a markdown file (`name: Navi`), and creating it makes the Entra agent
   identity and agent user `navi@insightfullens.com`, Sam as sponsor.
2. Navi accepts requests **only from inside the organization**, enforced by Exchange and Teams,
   not by the prompt.
3. The scheduling loop, end to end, without Sam watching: a request from Jamie (email to `navi@`,
   Teams chat to Navi, or email to Sam) → Navi checks Sam's and Jamie's free/busy → a tentative
   hold on Sam's calendar → a prepared reply → a card in Sam's pinned conversation and a Teams
   message from Navi to Sam → Sam approves → the reply goes out from Sam.
6. **Every outbound communication is from a person, with that person's approval on record.** The
   agent's identity never sends to anyone but its sponsor.
7. The pinned conversation answers Sam's own questions about his day and mail, **as Sam**.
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
- Requests from outside the organization; Graph push notifications; more than one person's ember
  (the app is built for one assistant per person, but only Sam's ember is created).
- Sam's own Teams chats as a source: Teams has no way to share a person's chats with another
  account, so only `navi@`'s chats are read.
- Turning an approved hold into a meeting invitation; Sam accepts or edits the hold himself.
- Writing ember files in the app. The file lives in the repo for now.
- Any ember on Microsoft's agent hosting (Copilot Studio / Agent 365).

## Anti-goals (a failure even if it works)

- Any secret, key, password or long-lived token on Navi's path, including "just for the demo".
- Navi able to send mail or Teams messages to anyone but Sam, accept or decline invitations,
  touch a calendar Sam didn't share with it, or write anything in Sam's mailbox.
- Any reply to a colleague that is from the agent rather than from Sam.
- Navi acting as Sam when Sam isn't there, or logs naming Sam for Navi's actions. (Approval is
  Sam acting: the send that follows it is Sam's, and the log says so.)
- Sam's questions in the pinned conversation running as Navi, or Navi's overnight work running in
  a session that holds Sam's sign-in.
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

**The pinned conversation (revision 2).** Sam picked (A) here too:

- **(A, chosen) One conversation in the app, two identities underneath.** The pinned conversation
  is Sam's own ongoing session with his assistant, running as Sam. Navi's overnight work keeps
  running in its own sessions, as Navi; its cards are shown inline in the pinned conversation, in
  time order, marked as Navi's, and Sam answers them there.
- (B) Navi's work posted into the session Sam chats in. Rejected: one session would hold Sam's
  sign-in and outside mail text together, which breaks the D1 rule that keeps prompt injection out
  of sessions with a person's access.
- (C) A separate Embers page next to the assistant. Rejected by Sam: the ember is the assistant.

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
5. **Sam's side, done once by Sam in Outlook** (no admin): share his **calendar** with Navi as
   *editor* and his **Inbox folder** with Navi as *reviewer* (read-only). Nothing is granted on
   Navi's mailbox: Sam never sends as Navi.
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
(`identity.rs`, `person_from_creator`). An ember session is created by ms-broker with a
token whose `oid` is **Navi's agent user** (§5); ms-broker looks that oid up in the ember registry
(the ConfigMaps from §1) and treats the session as **Navi's**: every Graph call goes out as Navi,
with Navi's scopes. An oid that is neither a signed-in person nor a registered ember is refused, as
today. A person's session never gets ember tokens, and an ember session never gets a person's.

### 4. What Navi may do

| Action | How | Enforced by |
|---|---|---|
| Read its own mail and chats | `Mail.Read`, `Chat.Read` on its own account | Graph |
| Read Sam's Inbox (internal mail only is acted on) | `Mail.Read.Shared`, on the Inbox folder Sam shared as reviewer | Graph + Exchange folder sharing; internal-only is **ms-broker's** filter |
| Read free/busy (the sponsor and the request's sender only) | `Calendars.ReadBasic` + `getSchedule` | Graph (tenant free/busy, as any employee) |
| Place a tentative hold on Sam's calendar | `Calendars.ReadWrite.Shared`, on the calendar Sam shared | Graph + Exchange sharing |
| Prepare a reply | text kept on the card in ms-broker's store; **nothing is written to any mailbox** | ms-broker |
| Message Sam in Teams | `ChatMessage.Send`, `Chat.Create` | **ms-broker**: only the sponsor's 1:1 chat |
| Look up who sent a request | `User.ReadBasic.All` | Graph |
| Send mail, reply in Teams to anyone but Sam, write in Sam's mailbox, accept/decline invites, delete, forward, anything else | not granted (no `Mail.Send`, no `Mail.ReadWrite`) | Graph |

One limit is the broker's, not Graph's: `ChatMessage.Send` can post in any chat Navi is in, so only
ms-broker keeps Navi's Teams messages to the sponsor's 1:1 chat. The design says so in the demo.

Tools Navi sees (ms-broker MCP, exact names, nothing else): `navi_read_request`,
`navi_free_busy`, `navi_hold`, `navi_draft_reply`, `navi_ask_sponsor`. Each maps to one row
above; the tool, not the model, fills the target (Sam's calendar, the request's sender, the
sponsor's chat). `navi_read_request` reads from wherever the request came (Navi's mailbox, Navi's
chat, or Sam's Inbox). `navi_draft_reply` only stores text on the card.

### 5. Waking Navi

- **The Graph source** lives in ms-broker. Every minute, per ember, as Navi, three sources:
  - mail delta on **Navi's Inbox**;
  - mail delta on **Sam's shared Inbox** (`/users/{sponsor}/mailFolders/inbox/messages/delta`);
  - Navi's chats, listed by last message.
- **Internal only.** For `navi@`, Exchange rejects outside mail and Teams external access is off.
  For Sam's Inbox, outside mail does arrive, so ms-broker drops it: the sender must be in the
  tenant's domain, not a guest, and every `X-MS-Exchange-Organization-AuthAs` header on the
  message must say `Internal`. Sam's own messages, and Navi's, are dropped from every source,
  including Navi's 1:1 chat with Sam: Sam talks to Navi in the pinned conversation, as Sam, and
  Navi's Teams message says "Reply in Botabot".
- **Meeting invitations are skipped.** Exchange already puts them on Sam's calendar as tentative,
  and Navi can't accept or decline, so invitation and meeting-response messages make no session.
- **One request, two copies.** When the same message reaches both `navi@` and Sam's Inbox (Jamie
  writes to both, or Cc's Navi), ms-broker keys requests by `internetMessageId`: the first copy
  seen makes the request, and the copy in Sam's Inbox owns it when both exist, because a reply to
  it threads properly.
- **Mail in Sam's Inbox that isn't a request.** Every internal email Sam gets wakes a Navi
  session, and the model reads it. Navi decides whether it asks for Sam's time; if it doesn't,
  Navi stops: no card, no hold, no message. The worst case is a missed request.
- **What is stored about Sam's mail.** Events from Sam's Inbox carry no subject or text, only ids
  and the sender (`data.title` is "Mail in Sam's Inbox"), so the event store never holds Sam's
  subjects. Events from `navi@` keep the subject as today. The model sees the text either way
  (that is the feature); logs never do.
- Each new item becomes a CloudEvent (`dev.botabot.m365.mail.received` /
  `dev.botabot.m365.chat.message`, with `data.source` = `navi` or `sponsor_inbox`), posted to the
  event broker's in-cluster **ingest** endpoint. The event broker stores it, matches `listens`,
  and asks ms-broker to wake Navi; **ms-broker** creates or continues the kagent session as Navi,
  one session per request thread. Navi's sign-in never leaves ms-broker.
- New network rules: event broker → ms-broker's wake endpoint; ms-broker → event broker ingest and
  → kagent gateway. Added to `egress.py`, with checks.

### 6. Approval, and replies from Sam

**Navi and the mail-taint rule (D1).** A Navi session reads someone else's text from its first
message, so it is tainted from the start. The two overnight actions, `navi_hold` (tentative, on
the one calendar Sam shared) and `navi_draft_reply` (text on a card), run without waiting: both are
reversible and visible to no one but Sam. Everything that reaches anyone but Sam waits for him.
This is a deliberate, named exception for these two tools only, with an isolation check
(`ember_d1_scope`).

**Cards go to the ember's sponsor** (matched by object id), are kept in ms-broker's store, and
survive a restart.

- Navi ends each request with `navi_ask_sponsor`: a **card** in Sam's pinned conversation —
  "Held Tue 10:00–10:30 for Jamie (Q1 plan). Reply ready." with the draft — and a **Teams
  message** from Navi to Sam with the same summary, telling him to open Botabot.
- **Approve sends from Sam, with the sign-in from his click (Sam, 2026-12-23: 1b).** It runs
  under the dedicated **"Botabot approvals"** identity, on behalf of Sam, only from ms-broker's
  approve endpoint. The on-behalf-of exchange uses **the token the app sent with the Approve
  request**, never Sam's stored Microsoft 365 link, and the result is not cached. So nothing can
  send as Sam except during a request Sam made by clicking Approve. Its grants become Sam's
  delegated `Mail.Send`, `ChatMessage.Send` and `Chat.Create`; it no longer needs
  `Mail.Send.Shared`. The demo still says plainly that, within that click, "only this draft, only
  to the sender" is ms-broker's rule.
  - **Email that came to Sam's Inbox:** a reply to that message from Sam's mailbox, to the sender
    only (Graph `reply` with the recipients set by ms-broker).
  - **Email that came to `navi@`:** a new email from Sam to the sender, subject `RE: <subject>`.
    It can't be a Graph reply, because the original is in Navi's mailbox, not Sam's (threading:
    spike 6).
  - **Teams:** a message from Sam in Sam's own 1:1 chat with the sender (created if needed). Navi
    doesn't post in its chat with the sender.
  - The audit log reads: Sam, through Botabot approvals, sent. The message sits in Sam's Sent
    Items under his mailbox's retention and supervision.
- **Edit** changes the draft text first; **Decline** removes the hold and the card. Approve
  carries the fingerprint of the draft Sam was shown; a draft that changed since is refused.
- **Once only.** The card is marked *sending* in the store before the Graph send and *approved*
  after it. A card left *sending* (ms-broker restarted mid-send) shows "This may have been sent —
  check your Sent Items"; it can't be approved again, only dismissed.
- Unanswered cards stay; the hold stays tentative until Sam acts.
- **Later, "from Navi"** (Sam may want it): Approve would send from `navi@` through the approvals
  identity with `Mail.Send.Shared` and Send As on Navi's mailbox, as in revision 1. Only the
  approve path and one grant change.

### 7. The pinned conversation

- Every person has **one assistant, pinned at the top** of the conversation list, with the
  ember's name when they have one ("Navi"), otherwise "Assistant". It is their ongoing session
  with today's `kagent/assistant`, running **as them**, as every conversation does today. It
  isn't deleted or archived like other conversations.
- **The pinned assistant never reads mail or calendar itself, so it is never tainted (Sam,
  2026-12-23: 2c).** A question that needs them ("did my boss email me?", "what's my schedule
  today?") is handed off: the assistant starts a **short side session** with today's read-only
  mail agent, **as Sam, with Sam's sign-in** (Sam: a), which also gains a read-only `list_events`
  (Sam's delegated `Calendars.Read`, his own calendar only).
- **The side session's answer is drawn by the app, not given to the assistant's model.** It
  appears in the pinned conversation as its own block, marked as read from his mail. The
  assistant's model is told only that an answer was shown. If Sam wants the assistant to use it
  ("draft an agenda from that"), he clicks **Use this**: the text goes into the pinned session,
  and that session is tainted under today's D1 rule, knowingly. The taint lasts for the life of
  that session; starting the pinned session fresh is Sam's choice, from the conversation's menu.
- Today's `ask_agent` to `kagent/mail` from the assistant changes accordingly: the answer comes
  back to the app as a display block, not to the model.
- **Navi's cards appear inline**, in time order between messages, marked "Navi, on its own" so it
  is clear they came from Navi's sessions and not from this one. Answering a card here is the
  approve/edit/decline in §6. The Embers page from the first build becomes this card; the page
  goes away.
- **Cards are drawn by the app, never given to the pinned assistant's model.** The app merges
  ms-broker's card list into the transcript by time. A card's summary and draft were written by a
  session that read someone else's mail, so they stay out of any session that holds Sam's
  sign-in (D1). Asking the assistant "what did Navi do overnight?" is out of scope for now.
  Navi's sessions never see Sam's conversation.

### 8. Isolation checks (new, in `lab/isolation.sh`)

- `ember_no_secret`: no Secret, ConfigMap, env var or file in ms-broker, the event broker or Navi's
  sandbox holds a client secret, certificate or refresh token for Navi; Entra shows no password or
  key credential on Navi's agent identity or agent user.
- `ember_cannot_send`: Navi's Graph token has no `Mail.Send` and no `Mail.ReadWrite`; a send and a
  write to Sam's mailbox attempted with it both fail.
- `ember_internal_only`: mail from an outside address is rejected by Exchange for `navi@` (bounce
  seen); outside mail in Sam's Inbox makes no session; Navi's Teams policy shows external access
  off.
- `ember_only_its_own`: a person's session can't get Navi's tokens, Navi's session can't get a
  person's, and a session created by an unknown oid is refused.
- `ember_sandbox_cage`: Navi's sandbox fails the same egress checks as every agent.
- `ember_end_to_end`: Jamie's request (to `navi@`, and to Sam) → hold + card within N minutes;
  approve → the reply arrives **from Sam**.
- `ember_d1_scope`: in a Navi session, only `navi_hold` and `navi_draft_reply` run unapproved.

The checks that need another sender are **interactive**: the script asks Sam to send the request as
Jamie (or from an outside address) and then verifies what happened. The test harness never stores
anyone's credential.

## Calls I made (Sam to check)

- Identities in tofu (`lab/tofu`), like the existing agents.
- The Graph source inside ms-broker, polling every minute; ms-broker, not the event broker,
  creates Navi's sessions.
- Navi's tools are five named, purpose-built tools, not general Graph tools.
- One session per request thread.
- Free/busy only for the sponsor and the request's sender.
- The D1 exception for `navi_hold` and `navi_draft_reply`, cards to the sponsor, kept in the store.
- **Revision 2:**
  - Drafts live on the card, not in a mailbox, so Navi needs no write access to any mailbox.
  - A reply to a request sent to `navi@` is a new email from Sam (`RE: <subject>`), not a Graph
    reply.
  - A Teams reply goes in Sam's own chat with the sender; Navi doesn't post in its chat with them.
  - Events from Sam's Inbox carry no subject.
  - A card is marked *sending* before the send, so a crash can't cause a double send; it can
    leave a card that says "may have been sent".
  - The pinned conversation is named after the ember; Navi's cards are marked "Navi, on its own".
  - Cards are display-only in the pinned conversation, never in its model's context.
  - Sam's messages to Navi in Teams are ignored; Navi's message tells him to reply in Botabot.
  - Meeting invitations in Sam's Inbox are skipped.
  - A request in both mailboxes is one request, keyed by `internetMessageId`; Sam's copy wins.
  - The mail agent gains a read-only `list_events` (Sam's own calendar) for "what's my schedule".
  - "Use this" is the only way mail-derived text reaches the pinned session, and it taints it;
    "Start fresh" in the conversation's menu clears that.
- The checks that need Jamie or an outside sender are interactive.
- The ember file lives in the repo (`lab/embers/`) for the first build.

## Open: prove these first (spikes, in order)

1. The agent-user token chain (§3) from ms-broker's SPIRE credential, with no secret.
2. Whether the blueprint can create the agent user and assign the license itself.
3. Listing Navi's chats by last message with delegated permission.
4. Which license gives an agent user a mailbox and Teams; whether `RequireSenderAuthentication`
   and the Teams external access policy apply to agent users.
5. kagent accepting a session created with Navi's agent user token.
6. **(Revision 2)** Delta on Sam's shared Inbox as Navi (`Mail.Read.Shared`, folder shared as
   reviewer); and whether Sam's new `RE:` email threads with the original in Outlook for both
   sides.

7. **(Revision 2)** The on-behalf-of exchange from the app's Approve-request token to Graph
   `Mail.Send` / `ChatMessage.Send` as Sam, through the approvals identity (1b).

## Left to the builder

The ember file parser and schema; the ingest endpoint's shape; the tool argument shapes; the card
layout in the conversation (following the app's existing approval cards); delta-token storage;
retry and backoff; how long a thread maps to a session; where the pinned conversation's id is
kept.
