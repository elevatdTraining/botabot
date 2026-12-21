# Event broker Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Linear and GitHub webhooks arrive as CloudEvents in a queue on AWS, an event broker in the EKS lab stores them, and Botabot shows them on an Events page from which the person can hand one to the assistant.

**Architecture:** A Rust Lambda behind a function URL verifies each webhook's signature and turns it into a CloudEvent (pure `verify`/`normalise` from a shared `connectors/events` crate), then sends it to SQS. The `event-broker` service in the lab long-polls SQS, dedupes on the event id into SQLite, and serves `GET /events` through the kagent gateway to `Botabot.Admin` tokens from the Botabot app only. Phase 1 (Tasks 0–8) needs no EKS; Phase 2 (Tasks 9–10) deploys the broker on the EKS lab.

**Tech Stack:** Rust 2024 (workspace in `Cargo.toml`), `hmac` + `sha2`, `rusqlite` (bundled), `axum` 0.8, `aws-config` + `aws-sdk-sqs` + `aws-sdk-secretsmanager` (rustls), `lambda_http`, `cargo-lambda` + `zig` (arm64 build), OpenTofu with the AWS provider, GPUI (the app), `ureq` (the app's HTTP client).

**Spec:** `docs/superpowers/specs/2026-12-18-event-broker-design.md`

## Global Constraints

- AWS account anvil (676607241783), region **us-east-2** only.
- No secret values in git, in tofu state, or in any log line. Tofu creates empty Secrets Manager secrets; values are set by hand with `aws secretsmanager put-secret-value`.
- Nothing on the internet may connect into the cluster: no Funnel, no public load balancer, no NodePort.
- The broker never starts sessions and never calls agents.
- Every event is a CloudEvents 1.0 JSON object; `id` is `<kind>:<provider delivery id>`; `type` is `dev.botabot.<kind>.<object>.<action>`; `botabotuntrusted` is always `true`.
- `data` holds only IDs, the object URL and a title of at most **200 characters**; raw payloads are never stored, logged or forwarded.
- Linear: `Linear-Signature` = hex HMAC-SHA256 of the raw body; reject if `webhookTimestamp` (ms) is more than **60 s** from now. GitHub: `X-Hub-Signature-256` = `sha256=<hex HMAC-SHA256>`.
- Receiver: body cap **1 MiB**; bad signature → **401**, bad payload → **400**, unknown path → **404**; reserved concurrency **10**; logs **14 days**.
- Queue `botabot-events`: standard, SSE on, retention **4 days** (345600 s), visibility timeout **60 s**, DLQ `botabot-events-dlq` after **5** receives.
- Broker: SQLite on a PVC, events kept **30 days**; `/events` only for `Botabot.Admin` tokens whose `azp` is the Botabot app's client ID (`botabot_client_id` in `lab/out/lab.json`).
- Rust connectors follow `connectors/meter`: `connector-core` logging/serve, distroless image, Dockerfile allowlist.
- `kubectl diff` before every apply; `tofu plan` shown to Sam before every `apply`.
- Commit by pathspec; messages end `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Don't push unless asked.
- Cargo through `nix develop -c sh -c '…'`; lab tools through `nix develop .#lab`.

## Review Focus

1. **The signing secret isn't set yet** (empty secret, or Secrets Manager unreachable): every request must be refused (401 or 503), never accepted because HMAC with an empty key "matches". → Task 4, `empty_secret_rejects_everything`.
2. **The same delivery arrives twice** (provider retry, SQS at-least-once, a replay into the queue): it is stored and shown once. → Task 6, `duplicate_id_is_stored_once`.
3. **Titles written to mislead** (2 000 characters, newlines, bidi overrides, zero-width characters, markdown links): stored as one clean line of at most 200 characters, shown as plain text. → Task 1, `title_is_cleaned_and_capped`; Task 7 renders it as text.
4. **A poison message on the queue** (not JSON, or not a valid CloudEvent): deleted and logged, and the messages after it still get through. → Task 6, `invalid_message_is_dropped_not_retried`.
5. **The lab was off for a long weekend** (hundreds of messages waiting): the broker drains them all on start, ten at a time, without the 60 s visibility timeout re-delivering a batch it's still storing. → Task 6, `backlog_drains_completely`.

---

## Phase 1: needs no EKS

### Task 0: Read the org's guardrails

The AWS-managed SCP and RCP decide whether a Lambda function URL with auth NONE is allowed, and whether anything in the design hits the data perimeter. Their text isn't in lyzrd-infra.

**Files:**
- Modify: `docs/superpowers/specs/2026-12-18-event-broker-design.md` (Constraints)

- [ ] **Step 1: Ask Sam to run, with AWS Platform Admins access in the management account:**

```sh
aws organizations list-policies --filter SERVICE_CONTROL_POLICY --query 'Policies[].[Id,Name]' --output text
aws organizations list-policies --filter RESOURCE_CONTROL_POLICY --query 'Policies[].[Id,Name]' --output text
aws organizations describe-policy --policy-id <each id> --query Policy.Content --output text
```

- [ ] **Step 2: Check the text for:** `lambda:CreateFunctionUrlConfig`, `lambda:FunctionUrlAuthType`, `lambda:InvokeFunctionUrl`, and RCP statements on `sqs:*` or `secretsmanager:*` that a Lambda execution role or an EKS Pod Identity role in the anvil account would fail.

- [ ] **Step 3: Record the result** as one Constraints line in the spec. If function URLs with auth NONE are denied, Task 5 uses an API Gateway HTTP API (one route `ANY /{proxy+}` to the same Lambda) instead; nothing else changes.

- [ ] **Step 4: Commit** `git add docs/superpowers/specs/2026-12-18-event-broker-design.md && git commit -m "Event broker spec: what the org guardrails allow"`

### Task 1: `connectors/events`: the CloudEvent type

**Files:**
- Create: `connectors/events/Cargo.toml`, `connectors/events/src/lib.rs`, `connectors/events/src/cloudevent.rs`, `connectors/events/src/title.rs`
- Modify: `Cargo.toml` (workspace `members`: add `"connectors/events"`)
- Test: `connectors/events/src/cloudevent.rs`, `connectors/events/src/title.rs` (unit tests in-module, as the other connectors do)

**Interfaces:**
- Produces:
  - `pub struct CloudEvent { pub specversion: String, pub id: String, pub source: String, pub r#type: String, pub subject: Option<String>, pub time: String, pub datacontenttype: String, pub data: EventData, pub botabotactorkind: String, pub botabotactorid: String, pub botabotactorname: String, pub botabotuntrusted: bool }` (serde, field names exactly as CloudEvents JSON)
  - `pub struct EventData { pub ids: BTreeMap<String, String>, pub url: Option<String>, pub title: Option<String> }`
  - `pub fn CloudEvent::new(kind: &str, delivery: &str, source: String, object: &str, action: &str, time: String) -> CloudEvent` (sets `specversion` `1.0`, `id` `<kind>:<delivery>`, `type` `dev.botabot.<kind>.<object>.<action>`, `datacontenttype` `application/json`, `botabotuntrusted` true)
  - `pub fn CloudEvent::validate(&self) -> Result<(), Invalid>`
  - `pub fn clean_title(raw: &str) -> String` (in `title.rs`)
  - `pub const MAX_TITLE_CHARS: usize = 200;`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn new_sets_id_type_and_untrusted() {
    let e = CloudEvent::new("linear", "d-1", "linear://org/o/team/t".into(), "issue", "created", "2026-12-21T10:00:00Z".into());
    assert_eq!(e.id, "linear:d-1");
    assert_eq!(e.r#type, "dev.botabot.linear.issue.created");
    assert_eq!(e.specversion, "1.0");
    assert!(e.botabotuntrusted);
}
#[test] fn json_round_trips_with_cloudevents_names() {
    let e = sample();
    let v: serde_json::Value = serde_json::to_value(&e).unwrap();
    assert_eq!(v["type"], "dev.botabot.linear.issue.created");
    assert_eq!(v["botabotuntrusted"], true);
    assert_eq!(serde_json::from_value::<CloudEvent>(v).unwrap(), e);
}
#[test] fn validate_rejects() {
    for bad in [with_id(""), with_id("noprefix"), with_type("linear.issue.created"), with_untrusted(false),
                with_title(&"x".repeat(201)), with_time("yesterday"), with_specversion("0.3")] {
        assert!(bad.validate().is_err(), "{bad:?}");
    }
}
#[test] fn title_is_cleaned_and_capped() {
    assert_eq!(clean_title("Fix login\nnow"), "Fix login now");
    assert_eq!(clean_title("a\u{202E}b\u{200B}c"), "abc");
    assert_eq!(clean_title(&"é".repeat(2000)).chars().count(), MAX_TITLE_CHARS);
    assert_eq!(clean_title("  [x](http://e.vil)  "), "[x](http://e.vil)"); // kept as text; the app never renders it
}
```

- [ ] **Step 2: Run** `nix develop -c sh -c 'cargo test -p events'`. Expected: FAIL, crate/functions missing.

- [ ] **Step 3: Implement.** `validate` checks: `specversion == "1.0"`, `id` matches `^[a-z]+:[A-Za-z0-9._-]{1,128}$`, `type` matches `^dev\.botabot\.[a-z]+\.[a-z_]+\.[a-z_]+$`, `time` parses as RFC 3339, `botabotuntrusted` is true, title ≤ 200 chars. `clean_title`: newlines and tabs → space, drop characters in Unicode categories Cc, Cf, Zl, Zp (use `unicode-general-category`, as `connectors/meter/src/title.rs` does), collapse runs of spaces, trim, cut to 200 characters.

- [ ] **Step 4: Run** the same command. Expected: PASS.

- [ ] **Step 5: Commit** `git add Cargo.toml Cargo.lock connectors/events && git commit -m "events: CloudEvent type, validation, title cleaning"`

### Task 2: The `EventSource` interface and Linear

**Files:**
- Create: `connectors/events/src/source.rs`, `connectors/events/src/linear.rs`, `connectors/events/tests/fixtures/linear-issue-create.json`, `linear-issue-update.json`, `linear-comment-create.json`, `linear-project-update.json`
- Modify: `connectors/events/src/lib.rs`, `connectors/events/Cargo.toml` (`hmac`, `sha2`, `hex`, `http` for `HeaderMap`)

**Interfaces:**
- Consumes: `CloudEvent::new`, `clean_title` (Task 1)
- Produces:
  - `pub trait EventSource { fn kind(&self) -> &'static str; fn verify(&self, headers: &http::HeaderMap, body: &[u8], now: SystemTime) -> Result<(), Rejected>; fn normalise(&self, headers: &http::HeaderMap, body: &[u8]) -> Result<Vec<CloudEvent>, Rejected>; }` (doc comment names `subscribe` and `poll` as the next methods, not built)
  - `pub enum Rejected { Signature, Stale, Malformed(String) }`
  - `pub struct Linear { secret: Vec<u8> }`, `Linear::new(secret: &[u8]) -> Result<Linear, Rejected>` (empty secret → `Err(Rejected::Signature)`)

- [ ] **Step 1: Save fixtures** from Linear's webhook docs (an `Issue` create and update, a `Comment` create, a `Project` update). Sign each in the test with a fixed test secret.

- [ ] **Step 2: Write the failing tests**

```rust
#[test] fn good_signature_and_fresh_timestamp_pass() { /* sign body with "s3cret", Linear-Signature hex, now = webhookTimestamp + 5s */ }
#[test] fn wrong_signature_is_rejected() { assert_eq!(l.verify(&h_bad, body, now), Err(Rejected::Signature)); }
#[test] fn missing_signature_is_rejected() { /* no header */ }
#[test] fn stale_timestamp_is_rejected() { /* now = webhookTimestamp + 61s → Rejected::Stale; − 61s also Stale */ }
#[test] fn empty_secret_cannot_be_built() { assert!(Linear::new(b"").is_err()); }
#[test] fn issue_create_normalises() {
    let e = &l.normalise(&h("Linear-Delivery", "d-1"), ISSUE_CREATE).unwrap()[0];
    assert_eq!(e.id, "linear:d-1");
    assert_eq!(e.r#type, "dev.botabot.linear.issue.created");
    assert_eq!(e.source, format!("linear://org/{ORG}/team/{TEAM}"));
    assert_eq!(e.subject.as_deref(), Some("BOT-28"));
    assert_eq!(e.data.ids["issue"], ISSUE_ID);
    assert_eq!(e.botabotactorkind, "user");
    assert!(e.validate().is_ok());
}
#[test] fn issue_update_and_comment_create_normalise() { /* types …issue.updated, …comment.created; comment subject is the parent issue identifier */ }
#[test] fn other_resources_and_removes_give_nothing() { /* Project update, Issue remove → Ok(vec![]) */ }
#[test] fn data_never_holds_the_body() { /* serialised event contains no description or comment body text from the fixture */ }
```

- [ ] **Step 3: Run** `nix develop -c sh -c 'cargo test -p events linear'`. Expected: FAIL.

- [ ] **Step 4: Implement** `Linear`. Compare signatures with `Mac::verify_slice` (constant time). Map Linear `action` `create`→`created`, `update`→`updated`; `type` `Issue`→`issue`, `Comment`→`comment`; anything else → empty vec. Actor kind: Linear `actor.type` `user`→`user`, else `app`.

- [ ] **Step 5: Run** the same command. Expected: PASS.

- [ ] **Step 6: Commit** `git add connectors/events Cargo.lock && git commit -m "events: EventSource interface, Linear verify and normalise"`

### Task 3: GitHub

**Files:**
- Create: `connectors/events/src/github.rs`, fixtures `github-issues-opened.json`, `github-pull_request-opened.json`, `github-pull_request-closed.json`, `github-push.json`, `github-ping.json`, `github-star.json`
- Modify: `connectors/events/src/lib.rs`

**Interfaces:**
- Consumes: `EventSource`, `Rejected` (Task 2)
- Produces: `pub struct GitHub`, `GitHub::new(secret: &[u8]) -> Result<GitHub, Rejected>`

- [ ] **Step 1: Write the failing tests**: signature good/wrong/missing/without `sha256=` prefix; empty secret can't be built; `issues`+`opened` → `dev.botabot.github.issues.opened`, subject `issues/<n>`, source `github://repo/<owner>/<repo>`; `pull_request` `opened`/`closed` → `…pull_request.opened`/`.closed`, subject `pull/<n>`, `data.ids["merged"]` `"true"|"false"` on closed; `push` → `…push.pushed`, subject the ref, `data.url` the compare URL, title the head commit's first line; `ping` and `star` → `Ok(vec![])`; `sender.type` `Bot` → actor kind `app`. No timestamp check: GitHub sends none, so replays are caught by the broker's dedupe (Task 6).

- [ ] **Step 2: Run** `nix develop -c sh -c 'cargo test -p events github'`. Expected: FAIL.

- [ ] **Step 3: Implement** `GitHub` from `X-GitHub-Event`, `X-GitHub-Delivery`, `X-Hub-Signature-256`.

- [ ] **Step 4: Run** the same command. Expected: PASS.

- [ ] **Step 5: Commit** `git add connectors/events && git commit -m "events: GitHub verify and normalise"`

### Task 4: The receiver Lambda

**Files:**
- Create: `connectors/event-receiver/Cargo.toml`, `src/main.rs`, `src/handler.rs`, `src/secrets.rs`
- Modify: `Cargo.toml` (workspace members), `flake.nix` (`labTools`: add `cargo-lambda`, `zig`, `awscli2`)

**Interfaces:**
- Consumes: `EventSource`, `Linear`, `GitHub`, `CloudEvent` (Tasks 1–3)
- Produces:
  - `pub async fn handle(path: &str, headers: &HeaderMap, body: &[u8], now: SystemTime, secrets: &dyn SecretSource, queue: &dyn EventQueue) -> u16` (the status code)
  - `pub trait SecretSource { async fn get(&self, kind: &str) -> Option<Vec<u8>>; }` (Secrets Manager impl caches 5 min; `None` for missing/empty/unreachable)
  - `pub trait EventQueue { async fn send(&self, e: &CloudEvent) -> anyhow::Result<()>; }` (SQS impl: `SendMessage`, body = event JSON)
  - Env: `QUEUE_URL`, `SECRET_LINEAR_ARN`, `SECRET_GITHUB_ARN`

- [ ] **Step 1: Write the failing tests** (fake `SecretSource` and `EventQueue`):

```rust
#[tokio::test] async fn signed_linear_issue_is_queued() { assert_eq!(handle("/linear", …).await, 200); assert_eq!(q.sent().len(), 1); }
#[tokio::test] async fn forged_is_401_and_queues_nothing() { /* 401, q empty */ }
#[tokio::test] async fn empty_secret_rejects_everything() { /* secrets.get → None; a request signed with an empty key → 401, q empty */ }
#[tokio::test] async fn unknown_path_is_404() { /* "/other", "/", "/linear/x" */ }
#[tokio::test] async fn oversize_body_is_413() { /* 1 MiB + 1 */ }
#[tokio::test] async fn malformed_signed_body_is_400() { /* signed "not json" */ }
#[tokio::test] async fn ignored_event_is_200_and_queues_nothing() { /* GitHub ping */ }
#[tokio::test] async fn queue_failure_is_500_so_the_provider_retries() {}
```

- [ ] **Step 2: Run** `nix develop -c sh -c 'cargo test -p event-receiver'`. Expected: FAIL.

- [ ] **Step 3: Implement** `handle`, then `main.rs` with `lambda_http::run`, building the AWS clients once. Log one line per request: path, status, event ids and types. Never the body, headers or secret.

- [ ] **Step 4: Run** the tests. Expected: PASS. Then `nix develop .#lab -c cargo lambda build --release --arm64 -p event-receiver --output-format zip`. Expected: `target/lambda/event-receiver/bootstrap.zip`.

- [ ] **Step 5: Commit** `git add Cargo.toml Cargo.lock flake.nix flake.lock connectors/event-receiver && git commit -m "event-receiver: Lambda that verifies webhooks and queues CloudEvents"`

### Task 5: AWS infrastructure in `lab/aws/events/`

**Files:**
- Create: `lab/aws/events/versions.tf` (`backend "s3" {}`, aws provider `~> 6.0`, region `us-east-2`), `main.tf`, `iam.tf`, `variables.tf`, `outputs.tf`, `backend.hcl.example`, `README.md`
- Modify: `.gitignore` (`/lab/aws/**/.terraform/`, `/lab/aws/**/backend.hcl`, `*.tfstate*`)

**Interfaces:**
- Consumes: `target/lambda/event-receiver/bootstrap.zip` (Task 4)
- Produces (outputs): `receiver_url`, `queue_url`, `queue_arn`, `secret_linear_arn`, `secret_github_arn`, `broker_role_arn`
- Variables: `eks_cluster_name` (string, default `""`; when empty, no Pod Identity association is created), `broker_service_account` (default `event-broker`), `broker_namespace` (default `events`)

- [ ] **Step 1: Write the tofu:**
  - SQS `botabot-events` and `botabot-events-dlq` with the Global Constraints' values, `sqs_managed_sse_enabled = true`.
  - `aws_secretsmanager_secret` `botabot-events/linear` and `botabot-events/github`, **no** `aws_secretsmanager_secret_version`.
  - Lambda `botabot-event-receiver`: `provided.al2023`, `arm64`, 128 MB, 10 s timeout, `reserved_concurrent_executions = 10`, env from Task 4, log group with 14-day retention.
  - `aws_lambda_function_url` with `authorization_type = "NONE"` (or API Gateway, per Task 0).
  - Receiver role: only `sqs:SendMessage` on the queue, `secretsmanager:GetSecretValue` on the two secrets, logs to its own group.
  - Broker role: trust `pods.eks.amazonaws.com` (`sts:AssumeRole`, `sts:TagSession`); only `sqs:ReceiveMessage`, `sqs:DeleteMessage`, `sqs:GetQueueAttributes` on the queue. `aws_eks_pod_identity_association` with `count = var.eks_cluster_name == "" ? 0 : 1`.

- [ ] **Step 2: Run** `nix develop .#lab -c sh -c 'cd lab/aws/events && tofu init -backend=false && tofu validate'`. Expected: `Success! The configuration is valid.`

- [ ] **Step 3: Ask Sam** to sign in (`aws sso login`), copy `backend.hcl.example` to `backend.hcl` (state bucket in shared-services, key `botabot/lab-aws-events.tfstate`), then run `tofu init -backend-config=backend.hcl && tofu plan`. Show Sam the plan.

- [ ] **Step 4: After Sam's OK,** `tofu apply`. Expected: the six outputs.

- [ ] **Step 5: Commit** `git add .gitignore lab/aws/events && git commit -m "lab/aws/events: receiver Lambda, SQS + DLQ, empty secrets, narrow IAM roles"`

### Task 6: The event broker service

**Files:**
- Create: `connectors/event-broker/Cargo.toml`, `src/main.rs`, `src/lib.rs`, `src/store.rs`, `src/consumer.rs`, `src/http.rs`, `Dockerfile`, `Dockerfile.dockerignore`
- Modify: `Cargo.toml` (workspace members)

**Interfaces:**
- Consumes: `CloudEvent`, `CloudEvent::validate` (Task 1)
- Produces:
  - `pub struct Store`; `Store::open(path: &Path) -> anyhow::Result<Store>`; `Store::insert(&self, e: &CloudEvent) -> anyhow::Result<bool>` (true if new); `Store::list(&self, since: Option<&str>, r#type: Option<&str>, limit: usize) -> anyhow::Result<Vec<CloudEvent>>` (newest first, `limit` capped at 200, default 50); `Store::get(&self, id: &str) -> anyhow::Result<Option<CloudEvent>>`; `Store::prune(&self, now: SystemTime) -> anyhow::Result<usize>` (older than 30 days)
  - `pub trait Queue { async fn receive(&self) -> anyhow::Result<Vec<Message>>; async fn delete(&self, receipt: &str) -> anyhow::Result<()>; }` with `pub struct Message { pub receipt: String, pub body: String }`; the SQS impl long-polls 20 s, 10 messages
  - `pub async fn drain_once(q: &dyn Queue, store: &Store) -> anyhow::Result<usize>` (messages handled)
  - `pub fn router(store: Arc<Store>) -> axum::Router`: `GET /events?since=&type=&limit=` → `{"events":[CloudEvent…]}`; `GET /events/{id}` → `CloudEvent` or 404; `GET /healthz` → 200
  - Env: `QUEUE_URL`, `DB_PATH` (default `/data/events.db`), `LISTEN` (default `0.0.0.0:8080`)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn duplicate_id_is_stored_once() { assert!(s.insert(&e).unwrap()); assert!(!s.insert(&e).unwrap()); assert_eq!(s.list(None,None,50).unwrap().len(), 1); }
#[test] fn list_is_newest_first_and_filters() { /* by type, by since, limit 0 → default 50, limit 999 → 200 */ }
#[test] fn prune_drops_older_than_30_days() {}
#[tokio::test] async fn invalid_message_is_dropped_not_retried() { /* fake queue: ["not json", invalid event, good event] → good stored, all three deleted */ }
#[tokio::test] async fn store_failure_leaves_message_on_queue() { /* read-only db → nothing deleted */ }
#[tokio::test] async fn backlog_drains_completely() { /* 250 messages → drain_once repeated until 0, 250 stored, 250 deleted, each batch deleted before the next receive */ }
#[tokio::test] async fn http_lists_and_gets() { /* /events, /events/<id>, unknown id 404, bad limit 400 */ }
```

- [ ] **Step 2: Run** `nix develop -c sh -c 'cargo test -p event-broker'`. Expected: FAIL.

- [ ] **Step 3: Implement.** Order per message: parse → validate → insert → delete (invalid: log id-less reason, delete). Main loop: `drain_once` forever with backoff on errors (1 s doubling to 60 s), `prune` hourly, `connector_core::serve` for HTTP with graceful shutdown. Dockerfile as `connectors/meter/Dockerfile`, distroless, user 65532.

- [ ] **Step 4: Run** the tests. Expected: PASS. Then `nix develop -c sh -c 'cargo clippy -p event-broker -p event-receiver -p events -- -D warnings'`. Expected: no warnings.

- [ ] **Step 5: Commit** `git add Cargo.toml Cargo.lock connectors/event-broker && git commit -m "event-broker: SQS consumer, SQLite store with dedupe, /events API"`

### Task 7: The Events page in Botabot

**Files:**
- Create: `src/backend/events.rs`, `src/events_view.rs`
- Modify: `src/backend/mod.rs`, `src/fleet.rs` (sidebar entry under Schedules at `src/fleet.rs:1536`, the page in `render`, an `eventing: bool` beside `scheduling`, demo flag)

**Interfaces:**
- Consumes: the broker's `/events` JSON (Task 6) through the kagent gateway URL the app already uses (`base_url`, `with_auth` in `src/backend/kagent.rs`)
- Produces:
  - `pub struct Event { pub id, pub r#type, pub source, pub subject: Option<String>, pub time, pub title: Option<String>, pub url: Option<String>, pub actor: String }` (deserialised from CloudEvent JSON; `actor` from `botabotactorname`)
  - `pub fn list_events(kagent_url: &str, token: Option<&str>) -> anyhow::Result<Option<Vec<Event>>>` (`Ok(None)` on 403/404: the page stays hidden)
  - `pub fn parse_events(status: u16, body: &str) -> anyhow::Result<Option<Vec<Event>>>`
  - `pub fn demo_events() -> Vec<Event>` (six: Linear issue created/updated, comment created, GitHub issue opened, PR closed, push)
  - `pub fn assistant_prompt(e: &Event) -> String`

- [ ] **Step 1: Write the failing tests** (in `src/backend/events.rs`): `parse_events` 200 with two events → both, fields mapped; 403 → `None`; 404 → `None`; 500 → `Err`; unknown extra fields ignored. `assistant_prompt` contains the type, subject and URL, puts the title inside a fenced block labelled untrusted, and contains no raw newline from the title.

- [ ] **Step 2: Run** `nix develop -c sh -c 'cargo test --features runtime-shaders -p botabot events'`. Expected: FAIL.

- [ ] **Step 3: Implement.** Page: newest first; each row shows a source mark (Linear / GitHub), the type's last two parts ("issue created"), subject, title as plain text (never markdown or a link), actor, relative time, and an "Open" link to `url`. Refresh every 30 s while the page is open. The sidebar entry appears only when the last `list_events` answered `Some` (or in demo mode). "Ask the assistant" on a row: start a new conversation with the default agent (as `new_conversation` does) and send `assistant_prompt(e)` as its first message. `BOTABOT_EVENTS_DEMO=1` shows `demo_events()` and no network.

- [ ] **Step 4: Run** the tests. Expected: PASS. Then launch `BOTABOT_EVENTS_DEMO=1 nix develop -c cargo run --features runtime-shaders` and check: the entry shows, six rows render, a 200-character title doesn't break the layout, "Ask the assistant" opens a conversation with the prompt.

- [ ] **Step 5: Commit** `git add src/backend/events.rs src/backend/mod.rs src/events_view.rs src/fleet.rs && git commit -m "Events page: list from the event broker, demo mode, ask the assistant"`

### Task 8: Connect Linear and GitHub, and the AWS-side checks

**Files:**
- Modify: `lab/isolation.sh` (new section `events (aws)`), `lab/aws/events/README.md` (setup steps)

**Interfaces:**
- Consumes: Task 5's outputs.

- [ ] **Step 1: Linear.** Sam creates the team **Events test** and a workspace webhook (Settings → API → Webhooks): URL `<receiver_url>/linear`, resource types Issue and Comment. Sam stores the signing secret: `aws secretsmanager put-secret-value --secret-id botabot-events/linear --secret-string '<secret>'` (not echoed, not in shell history: read it with `read -s`).

- [ ] **Step 2: GitHub.** Sam sets the elevatdTraining App's webhook URL to `<receiver_url>/github`, a new secret (stored the same way under `botabot-events/github`), and subscribes the App to Issues, Pull requests and Push. GitHub's "Redeliver" on the App's ping gives an immediate test.

- [ ] **Step 3: Add the AWS-side checks** to `lab/isolation.sh`, each printing `ok`/`FAIL` like the existing ones:
  - `events_forged`: POST a body with a wrong signature to `/linear` and `/github` → 401; `ApproximateNumberOfMessages` unchanged.
  - `events_replay`: a correctly signed Linear body (signed with a secret the check reads from Secrets Manager into a variable, never printed) with `webhookTimestamp` 5 minutes old → 401.
  - `events_unknown_path`: `/other` → 404.
  - `events_receiver_cannot_read`: `aws iam simulate-principal-policy` for the receiver role, `sqs:ReceiveMessage` on the queue → `implicitDeny`.
  - `events_consumer_narrow`: same for the broker role, `sqs:SendMessage` on the queue and `sqs:ReceiveMessage` on the DLQ → `implicitDeny`.

- [ ] **Step 4: Run** the section, then create one issue in Events test and check a message arrives: `aws sqs receive-message --queue-url <queue_url> --visibility-timeout 0` shows a `dev.botabot.linear.issue.created` body. Expected: all five `ok`, one message.

- [ ] **Step 5: Commit** `git add lab/isolation.sh lab/aws/events/README.md && git commit -m "Events: Linear and GitHub connected; AWS-side isolation checks"`

## Phase 2: needs the EKS lab

Start when the EKS lab exists (`~/anvil/infra/eks/`) with the VPC endpoints for SQS and Pod Identity and the Pod Identity agent (the brief's added sections), and Task 5 has been re-applied with `eks_cluster_name` set.

### Task 9: Deploy the broker

**Files:**
- Create: `lab/cluster/events.yaml`
- Modify: `lab/cluster/kagent-gateway.yaml` (a rule `events` for `/events` → `event-broker.events:8080`), `lab/cluster/README.md` (apply line with `envsubst` values)

**Interfaces:**
- Consumes: the broker image (Task 6) in ECR; `broker_role_arn`, `queue_url` (Task 5); `botabot_client_id`, `issuer`, `jwks_uri`, `server.client_id` from `lab/out/lab.json`.

- [ ] **Step 1: Write `events.yaml`**, as `lab/cluster/meter.yaml`: Namespace `events`; ServiceAccount `event-broker`; PVC 1 Gi; Deployment (1 replica, `Recreate`, image by digest, env `QUEUE_URL`, read-only root, non-root, no service-account token beyond what Pod Identity needs); Service `:8080`; NetworkPolicy: ingress only from the kagent gateway pods on 8080, egress only DNS, TCP 443 to the SQS VPC endpoint IPs, and the EKS Pod Identity agent at `169.254.170.23/32` TCP 80 (plus `[fd00:ec2::23]/128` if the cluster is IPv6), since credentials come from the agent, not the VPC endpoints; ReferenceGrant for the HTTPRoute.

  Also in the Deployment: env `AWS_REGION=us-east-2` set explicitly (IMDS is blocked, so nothing else supplies a region); pod `securityContext.fsGroup: 65532` so the PVC is writable by the image's user; an `emptyDir` mounted at `/tmp` (the root filesystem is read-only and SQLite spills temp files there).

- [ ] **Step 2: Add the gateway rule and its route-level policy:** an `AgentgatewayPolicy` targeting the `kagent` HTTPRoute's `events` section with the same JWT provider as `kagent-auth.yaml` and `matchExpressions: ['"Botabot.Admin" in jwt.roles && jwt.azp == "${BOTABOT_CLIENT_ID}"']`. It must hold whether agentgateway merges route and gateway policies or lets the route's replace the gateway's, which is why it repeats the JWT provider.

- [ ] **Step 3: Run** `envsubst < … | kubectl diff -f -` for both files and review, then apply. Expected: the broker pod Ready, its log shows the queue being polled, and events from Task 8 appear in `GET /events` through the gateway with Sam's token.

- [ ] **Step 4: Commit** `git add lab/cluster/events.yaml lab/cluster/kagent-gateway.yaml lab/cluster/README.md && git commit -m "Events in the lab: event-broker on EKS, /events through the kagent gateway (Admin, Botabot app only)"`

### Task 10: Cluster-side checks, end to end, docs

**Files:**
- Modify: `lab/isolation.sh` (section `events (cluster)`), `docs/wiki/Isolation.md`, `docs/wiki/Architecture.md`

- [ ] **Step 1: Add the checks:**
  - `events_no_inbound`: from a pod in another namespace and from an agent sandbox, connecting to `event-broker.events:8080` fails.
  - `events_broker_egress`: from the broker pod, IMDS (`169.254.169.254`), an internet host and the kagent controller are refused; the SQS endpoint answers.
  - `events_needs_admin`: `/events` with a `Botabot.User`-only token → 403; with no token → 401.
  - `events_not_for_agents`: `/events` with a token minted for an agent on Sam's behalf (the probe agent's path the delegate checks already use) → 403.
  - `events_end_to_end`: create an issue in Events test, poll `/events?type=dev.botabot.linear.issue.created` until it appears (≤ 2 minutes), then send the same SQS body again and check it's still listed once.
  - `events_dlq_empty`: an alarm or check on the dead-letter queue's `ApproximateNumberOfMessages` (zero expected). A persistent store error (full or unwritable PVC) leaves messages undeleted, and after 5 receives the whole backlog moves to the DLQ, so a non-zero depth must be noticed.
  - One real delivery of each remaining shape, compared field by field with the fixtures in `connectors/events`: Linear comment created and issue updated; GitHub issues opened, pull_request opened/closed and push. Fix the fixtures or the normaliser where a real delivery differs.

- [ ] **Step 2: Run** `MAIL_REQUIRE_LINK=1 lab/isolation.sh`. Expected: every existing check still passes, and all the `events_*` checks `ok`.

- [ ] **Step 3: Write up:** an "Events" section in `Isolation.md` (how, the checks table, the result with date), and the receiver → SQS → broker → gateway path in `Architecture.md`.

- [ ] **Step 4: Commit** `git add lab/isolation.sh docs/wiki/Isolation.md docs/wiki/Architecture.md && git commit -m "Events: cluster-side isolation checks, end to end, docs"`
