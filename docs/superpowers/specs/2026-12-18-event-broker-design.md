# Event broker: Linear and GitHub webhooks onto one standard event format

Tracks: BOT-28 (Embers: event-driven agents). Status: design, 2026-12-18.

## Intent

Embers (BOT-28) are agents that wake on events, not only on chat. An event can come from anywhere:
a Linear or GitHub webhook first, later a market-data message bus, Kafka, X, a news alert or another
agent. Sam's framing: translate every source onto **one standard event format**, so a connector
implements **one interface** and everything downstream (routing, embers, the app) only ever sees
that format.

This work builds the plumbing and proves it with two simple, real sources: **Linear, then GitHub**.
It deliberately stops before embers act on events by themselves: that needs the ember identity
design (BOT-28's open questions), and the plumbing shouldn't wait on it.

## Goals

1. A standard event format, used by every source and every consumer.
2. A connector interface for event sources: verify, normalise (and later subscribe and poll).
3. A public receiver for webhooks that holds no credential able to act on anything.
4. A durable queue between the internet and the lab, so events survive the lab being off at night.
5. An event broker in the lab that pulls from the queue, drops duplicates, stores events and serves
   them to Botabot.
6. Linear webhooks working end to end, then GitHub's.
7. An event list in Botabot, and a way for the person to hand an event to the assistant.
8. Isolation checks that prove the new public surface is as narrow as designed.

## Non-goals

- Embers, ember files, ember identities, automatic dispatch of events to agents. (BOT-28, next.)
- Message buses, Kafka, X, agent-to-agent events. The format and interface must fit them; building
  them is later.
- Creating webhooks at Linear or GitHub through their APIs (the interface's `subscribe`). The two
  webhooks here are set up once by hand.
- Polling adapters.
- Moving the lab to EKS (the infra agent's work, `~/Desktop/eks-lab-brief.md`); this work depends
  on it for deployment.

## Anti-goals (a failure even if it works)

- Anything on the internet able to connect into the cluster. The lab's rule stands: no Funnel, no
  public load balancer, nothing inbound.
- The public receiver holding a credential that can read or change anything at Linear, GitHub,
  Entra or in the cluster.
- An event payload treated as instructions, or flowing to an agent as trusted text.
- An event starting an agent session with nobody behind it. The broker never starts sessions in
  this work.
- Secrets (webhook signing secrets, AWS keys) in git, in tofu state, or in a log line.

## Constraints

- AWS: the anvil account (676607241783), **us-east-2** only (the org's guardrails). The org's data
  perimeter (`ManagedAccountResourceControlPolicy`, lyzrd-infra) makes S3, STS, KMS, SQS and others
  refuse principals outside the organization.
- The broker runs on the **EKS lab** (the infra agent's work, `~/Desktop/eks-lab-brief.md`). It is
  not deployed to the Azure kind lab.
- The lab VM is deallocated nightly (04:00 UTC). Events must wait, not be lost.
- The org's guardrails (read 2026-12-21, `aws organizations describe-policy`): only the region policy
  (`p-rdth2vkn`, us-east-2 open) is attached at the root. AWS's sign-up deny policies for compute,
  Lambda, SQS, Secrets Manager, EKS, ECR and Bedrock (`p-6q6od7qp`, `p-tz28bcp7`, `p-9td5qu35`,
  `p-jvoq7adv`) exist but are attached to nothing; attaching any of them to the anvil account or its
  OU would break this design (and the EKS lab). The data perimeter RCP refuses only principals
  outside the org (AWS services excepted), so the Lambda's and the broker's roles in anvil pass, and a
  Lambda function URL with auth NONE is allowed (Lambda isn't in the RCP).
- Rust for every service, built like the other connectors (`connectors/`, `connector-core`).
- Linear signs webhooks with HMAC-SHA256 of the raw body in `Linear-Signature`, gives a
  `Linear-Delivery` id and a `webhookTimestamp` in the body (reject if more than a minute off).
  GitHub signs with HMAC-SHA256 in `X-Hub-Signature-256` and gives `X-GitHub-Delivery`.
- Every new Kubernetes object goes through `kubectl diff` before apply. Isolation checks go in
  `lab/isolation.sh`, results in `docs/wiki/Isolation.md`.

## Approaches considered

| | How events reach the lab | For | Against |
|---|---|---|---|
| **A. Receiver in AWS, lab pulls (chosen)** | Linear/GitHub → public receiver on AWS (checks signatures) → SQS → broker in the lab pulls | Nothing connects into the cluster. The public part can't act on anything. Same shape on EKS and at a client. Events wait in the queue while the lab is off. | A new piece in the anvil account. The Azure lab needs a way to sign in to AWS until EKS. |
| B. Tailscale Funnel to a receiver pod | Linear/GitHub → Funnel → pod in the lab | About a day of work. | Breaks the "never use Funnel" rule; the internet connects into the cluster; events fail while the lab is off. |
| C. Polling only | The lab polls Linear and GitHub | No public endpoint. | Doesn't prove webhooks, which is the point. |

Sam chose A. On where the lab goes next, Sam said EC2 or EKS; we settled on EKS (kind on EC2 has the
same Entra federation problem with less to show for it). Sam first chose to start on the Azure lab,
then (2026-12-19) decided **embers need the lab on EKS first**: the broker is deployed to the EKS lab
only, and signs in to AWS with EKS Pod Identity. There is no Azure-lab path and no AWS access key.

What doesn't wait for EKS: the `connectors/events` crate, the receiver and queue in AWS, the broker's
code and tests, and the Botabot Events page (with its demo mode). Only deploying the broker into the
cluster, and the checks that need it, wait.

## Design

```
Linear ─┐                       AWS (anvil, us-east-2)                       lab cluster
        ├─HTTPS─▶ receiver (Lambda, function URL) ──SendMessage──▶ SQS ◀──Receive/Delete── event-broker
GitHub ─┘          verify signature + replay window                 (4-day retention)    dedupe, store,
                   normalise → CloudEvent                                                  serve /events
                   drop anything that fails                                                     ▲
                                                                     Botabot ──Entra──▶ kagent gateway
```

### 1. The standard event format: CloudEvents 1.0

Decided here (my call, below): events are **CloudEvents 1.0**, the CNCF standard. It already has
bindings for HTTP, Kafka, AMQP and NATS, which is exactly the "translate any source" goal, and its
fields are the ones we'd invent anyway.

Fields we use:

| Field | Example | Notes |
|---|---|---|
| `specversion` | `1.0` | |
| `id` | `linear:7f3c…` | `<source kind>:<provider delivery id>`. The dedupe key. |
| `source` | `linear://org/<org-id>/team/<team-id>`, `github://repo/elevatdTraining/botabot` | Where it happened, as a URI. |
| `type` | `dev.botabot.linear.issue.created`, `dev.botabot.github.pull_request.opened` | Reverse-DNS, `<source>.<object>.<action>`. |
| `subject` | `BOT-28`, `pull/42` | The object's human id. |
| `time` | provider's event time | RFC 3339. |
| `datacontenttype` | `application/json` | |
| `data` | see below | Small and IDs first. |
| `botabotactorkind`, `botabotactorid`, `botabotactorname` (extensions) | `user`, `9f9a…`, `Sam Hamilton` | Who did it at the provider. Used later to drop an ember's own events. Three string attributes, because CloudEvents extension values must be scalars (string, boolean, integer, URI, timestamp), not objects. |
| `botabotuntrusted` (extension) | `true` | Always true for external sources. Consumers must treat `data` text as data. |

`data` is deliberately small: the object's IDs, its URL, and a **title capped at 200 characters**.
No bodies, no comments' text, no diffs. Anything an agent needs, it re-reads through the normal
connector as a person (BOT-28's rule: never trust the payload). Raw provider payloads are never
stored or forwarded.

The format lives in a new crate, `connectors/events` (types, validation, serde, the `id` and `type`
rules), used by the receiver, the broker and later every source.

### 2. The connector interface

In `connectors/events`:

```rust
pub trait EventSource {
    /// Path segment at the receiver: /linear, /github.
    const KIND: &'static str;
    /// Check signature and replay window on the raw request. No network.
    fn verify(&self, headers: &HeaderMap, body: &[u8], now: SystemTime) -> Result<(), Rejected>;
    /// The provider payload → zero or more CloudEvents. Unknown event types → zero (not an error).
    fn normalise(&self, headers: &HeaderMap, body: &[u8]) -> Result<Vec<CloudEvent>, Rejected>;
}
```

`verify` and `normalise` are pure (no I/O), so they are unit-tested with recorded provider payloads
and run inside the receiver. `subscribe` (create/renew webhooks at the provider) and `poll` are
named in the doc comment as the next two methods and not built now.

First event types:

- **Linear:** `issue.created`, `issue.updated`, `comment.created`. (Linear's `Issue` and `Comment`
  webhook resource types, actions `create`/`update`.)
- **GitHub:** `issues.opened`, `pull_request.opened`, `pull_request.closed`, `push`. Everything else
  is dropped, `ping` answered 200.

### 3. The receiver (AWS)

- One Rust Lambda (arm64, `cargo lambda`), behind a **Lambda function URL** (auth type NONE; the
  signature is the auth). Paths `/linear` and `/github`; anything else 404.
- For each request: size cap (1 MiB), `verify`, `normalise`, `SendMessage` each event to SQS, reply
  200. Verification failure → 401 and nothing queued; normalise failure → 400. Never echo input.
- Signing secrets in **AWS Secrets Manager**, one per source, created by hand (tofu creates the
  empty secret and the policy, never the value). Cached for 5 minutes.
- Its IAM role may only `secretsmanager:GetSecretValue` on those two secrets, `sqs:SendMessage` on
  the one queue, and write its own logs. Nothing else: it can't read the queue.
- Reserved concurrency capped (10) so a flood can't run up cost; CloudWatch logs 14 days, no
  payloads logged (event id, type, source and the verify result only).

### 4. The queue

- One SQS **standard** queue, `botabot-events`, SSE on, retention **4 days** (covers the lab being
  off for a long weekend), visibility timeout 60 s, a dead-letter queue after 5 receives.
- Standard, not FIFO: delivery is at least once and order isn't guaranteed either way (providers
  retry and reorder). The broker dedupes on CloudEvent `id`.

### 5. The event broker (lab)

A new Rust service, `connectors/event-broker`, namespace `events`, one replica.

- **Pulls:** long-polls SQS, validates each message as a CloudEvent (`connectors/events`), drops
  invalid ones to the log, stores, then deletes from the queue. Store before delete, so a crash
  re-delivers rather than loses.
- **Stores:** SQLite on a small PVC. Table of events keyed by `id` (insert-or-ignore is the dedupe),
  kept 30 days.
- **Serves** `GET /events?since=&type=&limit=` and `GET /events/<id>`, through the **kagent
  gateway** with the same Entra checks as `/usage` (signature, issuer, audience, Botabot.User role).
  Visibility for now: tokens with the **`Botabot.Admin` role** see all events; others get 403. Server
  API tokens carry `roles` but no `groups` claim, so the role is used rather than adding a groups
  claim to every token. **Only the Botabot app's own tokens are accepted** (`azp` = the Botabot
  desktop app's client ID): the kagent gateway also accepts tokens minted on a person's behalf for
  agents, and an agent must not pull event titles into its context with nobody behind the request.
  (My calls, below: per-subscription visibility arrives with embers.)
- **No session creation, no agent calls, no outbound except to AWS.** NetworkPolicy: ingress only
  from the kagent gateway; egress to DNS, and TCP 443 only to the VPC's interface endpoints for SQS
  and EKS Pod Identity (private IPs in the lab VPC, so the NetworkPolicy can name them exactly). No
  IMDS, no internet. If the EKS stack doesn't provide those endpoints, fall back to public 443 with no
  IMDS or private ranges, as for `git-broker`; the IAM role limits it to one queue either way. (My
  call.)

**How the broker signs in to AWS:** EKS Pod Identity on the broker's service account → an IAM role
with `sqs:ReceiveMessage`, `sqs:DeleteMessage`, `sqs:GetQueueAttributes` on that queue only. No key.

### 6. Botabot

- An **Events** page, next to Schedules: newest first, each row source icon, type, subject, title
  (as plain text, never rendered as markdown or links), actor, time, and a link to the object at
  Linear or GitHub. Refreshes every 30 s while open. Shown only if `/events` answers (operators).
- On a row, **"Ask the assistant"** starts a new assistant conversation owned by the person, with
  the event's type, subject and URL as the first message, quoted as untrusted. This proves an agent
  can act on an event with a person behind it, without any new identity path.
- A `BOTABOT_EVENTS_DEMO=1` mode with built-in sample events, for UI work without the lab.

### 7. The two sources, set up by hand

- **Linear:** a workspace webhook (Settings → API → Webhooks) for resource types Issue and Comment,
  URL `<function URL>/linear`; its signing secret into Secrets Manager.
- **GitHub:** the existing elevatdTraining GitHub App's webhook pointed at `<function URL>/github`
  with a new secret, subscribed to Issues, Pull requests, Push. (The BubbleTimeCapsule App waits for
  its missing OAuth secret anyway.)

### 8. Where the AWS code lives

`lab/aws/events/` in this repo (tofu: Lambda, function URL, SQS + DLQ, secrets, IAM roles), with an
S3 backend in the anvil account's state bucket under its own key. Not in `~/anvil`, where another
session is working; it can move when Anvil owns the platform edge (BOT-6).

### 9. Isolation checks (new, in `lab/isolation.sh`)

- `events_forged`: a Linear and a GitHub request with a wrong signature → 401, queue depth unchanged.
- `events_replay`: a correctly signed Linear request with a `webhookTimestamp` 5 minutes old → 401.
- `events_unknown_path`: `/other` → 404.
- `events_receiver_cannot_read`: the receiver's role can't `ReceiveMessage` (IAM policy simulator).
- `events_consumer_narrow`: the broker's role can't `SendMessage`, or touch any other queue.
- `events_no_inbound`: the `events` namespace has no Service reachable except from the kagent gateway
  (a pod in another namespace and a sandbox both fail to connect).
- `events_broker_egress`: from the broker pod, IMDS, the internet and other cluster services are
  refused; the SQS endpoint answers.
- `events_needs_admin`: `/events` with a `Botabot.User`-only token → 403; without a token → 401.
- `events_not_for_agents`: `/events` with a token minted for an agent on a person's behalf → 403.
- `events_end_to_end`: a real Linear issue created in a test team appears in `/events` within 2
  minutes, once, even after the same delivery is replayed into the queue.

## Calls I made (Sam to check)

- **CloudEvents 1.0** as the standard format, with `botabot*` extensions (actor kind, id, name; untrusted).
- `data` carries IDs, URL and a 200-character title only; raw payloads are never stored.
- **Lambda function URL** rather than API Gateway: one fewer piece; signatures are the auth.
- **SQS standard + dedupe** in the broker, rather than FIFO.
- **SQLite on a PVC** for the broker's store, 30 days.
- **`Botabot.Admin`-only** event list, and only the Botabot app's own tokens (`azp`), until embers
  bring per-subscription visibility.
- Broker egress only to the VPC's SQS and Pod Identity endpoints (fallback: like `git-broker`).
- **First step of the plan:** read the org's AWS-managed SCP and RCP text (`aws organizations
  describe-policy`), since they decide whether a public Lambda function URL is allowed (else API
  Gateway) and whether federated sign-in passes the STS perimeter.
- The person-started **"Ask the assistant"** button instead of automatic dispatch.
- AWS tofu in **`lab/aws/events/`** here, not in `~/anvil`.

## Questions for Sam

1. ~~How the Azure lab signs in to AWS~~: answered 2026-12-19, EKS first, Pod Identity, no key.
2. ~~Webhook scope~~: answered 2026-12-19. A Linear workspace webhook (every team) is fine, and a
   test team "Events test" may be created for `events_end_to_end`. The elevatdTraining GitHub App's
   webhook is unused today, so pointing it at the receiver breaks nothing.

## Left to the builder

- Crate layout inside `connectors/events` and `connectors/event-broker`; the Lambda's build in the
  nix dev shell.
- Exact SQLite schema, the long-poll loop, retry and backoff.
- The Events page layout within the description above.
- Recording test payloads (from Linear's and GitHub's docs, or a first real delivery).
