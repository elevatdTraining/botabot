# Lab cluster: kagent 1.0 with keyless model access and agent identity

What runs on anvil-lab, the EKS cluster shared with anvil (kube context `anvil-lab`; anvil installs
kagent 1.0.1, Agent Substrate, agentgateway v1.8.1, SPIRE and the Tailscale operator), on top of
that platform. Until the cutover (2026-12-22) it ran on a kind cluster on an Azure VM; that path
is retired (Task 9 of `docs/superpowers/plans/2026-12-22-lab-on-eks.md`).

| File | What it adds |
|---|---|
| `anthropic-wif.yaml` | Model access with no API key: a refresher swaps a SPIRE JWT-SVID (audience `https://api.anthropic.com`, from a spiffe-helper sidecar) for a short-lived Anthropic token (Workload Identity Federation) and keeps it in a Secret for agentgateway. |
| `llm-gateway.yaml` | The `llm` agentgateway: Anthropic's API in its native format, authenticated with the WIF token. kagent's model configs point here with `actorJwt`, so each call carries the agent session's token, never a key. |
| `llm-actors.yaml` | Only agent sessions may call `llm`: every request must carry a Substrate-signed session token (audience `llm-gateway`) in `x-api-key`, checked against Substrate's JWKS. Any other pod gets 401. Copy Substrate's CA first (head comment). |
| `k8s-helper.yaml` | A kagent-runtime agent that answers questions about the cluster (label `botabot.dev/kind=operations`). |
| `forge.yaml` + `claude-forge.yaml` | Forge, the coding agent (renamed from `coder`; old conversations stay readable), on `claude-forge` (`claude-locked` plus Nix, offline, the lab's Attic cache its only substituter) (label `botabot.dev/kind=coding`), with whoami, Exa, Polygon and Linear: the assistant's delegate for code, scripts, queries, data and git (`ask_agent`), and the person's own in Claude Code mode. |
| `whoami-mcp.yaml` | An MCP server whose tools answer according to the calling agent's verified identity. |
| `kagent-gateway.yaml` | agentgateway in front of the kagent controller (A2A and MCP). |
| `kagent-auth.yaml` | Multi-user: Entra sign-in checked at that gateway, each person sees only their own sessions, and nothing else can reach the controller. |
| `kagent-runtime.yaml` | Sandboxes' only way to the kagent controller: a gateway forwarding just the runtime's gRPC API (`kagent.runtime.v1`). kagent hands it out as `runtimeDefaults.controlPlaneUrl` and `gatewayUrl` (helm, below). |
| `github-access.yaml` | Git access limited to two GitHub organizations, through a gateway that adds short-lived GitHub App tokens. |
| `claude-locked.yaml` | The `claude-locked` harness: kagent's Claude Code runtime plus managed settings that deny WebSearch and WebFetch, with Python (pandas), curl and jq added (`lab/harness/`). Agents use it instead of `claude-default`. |
| `claude-noshell.yaml` | The `claude-noshell` harness: the stock runtime (no Python, curl or jq) with managed settings that refuse any call no managed allow rule covers (dontAsk; allowed: the three mail tools), deny every built-in tool (shells, file reads and writes, subagents, skills, the web), load only the `mail` and `kagent_hitl` MCP servers and run no hooks (`lab/harness-noshell/`). For agents that need only their MCP tools: `mail`. |
| `claude-ember.yaml` | The `claude-ember` harness: built like `claude-noshell` (no built-in tools, dontAsk, no hooks), but its only allow rules are Navi's five ember tools (`mcp__ember__navi_*`) and only the `ember` and `kagent_hitl` MCP servers load (`lab/harness-ember/`). For the embers (Navi, rendered by `lab/embers/ember.py`). Neither it nor `claude-noshell` allows the other's tools. |
| `embers.yaml` | The tools gateway's `/ember/mcp` route: Navi's five tools (allow-list), to `ms-broker :8085`, keeping the actor token (the broker refuses anything but an ember's session). "Embers" below. |
| `claude-assistant.yaml` | The `claude-assistant` harness: the stock runtime with managed settings like `claude-noshell`'s, but allowing the assistant's own MCP tools (Exa, Polygon, Linear, delegate) and `AskUserQuestion`, loading only those MCP servers and `kagent_hitl`, and keeping kagent's loopback HTTP hooks (they park a question for the app's card) (`lab/harness-assistant/`). For `assistant`. |
| `llm-guard.yaml` | The model gateway refuses Anthropic's server-side tools (web search, web fetch, code execution): agentgateway asks `llm-guard` (`lab/llm-guard/`) about every model request, with its body, and fails closed. |
| `exa.yaml` | Web search and page reading through Exa only: agentgateway's `tools` gateway serves Exa's MCP server with the key added at the gateway, allows only `web_search_exa` and `web_fetch_exa`, and logs every call (`kubectl -n agentgateway-system logs deploy/tools`). In a session tainted by mail, both tools wait for the person's confirmation (ext_authz to `ms-broker :8084` with the request body; Linear's writes too; that ext_authz is fail-closed, so Exa and Linear reads depend on `ms-broker` being up). `lab/tools-gateway-check.sh` proves the header rules against mocks: Exa never sees `authorization`, Linear sees only its key, Polygon never sees a caller's token. Needs the `exa-api-key` Secret (see the file). |
| `polygon.yaml` + `connectors/polygon/` | US market data through Polygon only: our own MCP wrapper (`connectors/polygon/`, Rust, built and `kind`-loaded like `llm-guard`) holds the key in its pod env and calls `api.polygon.io`; the `tools` gateway allows four read-only tools and logs every call. Needs the `polygon-api-key` Secret (see the file). |
| `linear.yaml` | Creating, updating, commenting on and reading Linear issues: the `tools` gateway serves Linear's hosted MCP (`mcp.linear.app`) with the user's key added at the gateway as a `Bearer` token, allows only the tools it names exactly (`CreateIssue`, `UpdateIssue`, `PostComment`, and Linear's `Get*`/`List*` reads and `RetrieveEntities`, each by name; after mail ms-broker holds every Linear call but those reads), and refuses deletes/admin, search, file readers and any tool Linear adds later. Needs the `linear-api-key` Secret (see the file). |
| `mail.yaml` + `connectors/mail/`, `connectors/ms-broker/` | Reading the signed-in person's own Outlook mail, read-only (`docs/wiki/Mail-Architecture.md`), on Entra Agent ID: namespace `mail` with `mail-mcp` (Graph, no credential of its own) and `ms-broker` (each person connects Microsoft 365 once; the broker turns that into one agent's own token for that person, and keeps D1's taint and confirmations), and the `mail` gateway (strip, ext_authz returning the mail agent's Graph token, allow-list of three tools; no token exchange of its own). The `mail` agent runs on `claude-noshell` (no built-in tools: no shell, no file reads or writes); `mail-probe` keeps `claude-locked`'s shell for the isolation proof. Needs the `ms-broker` Secret from `lab/out/agents.env` and `lab/out/embers.env` (see the file), and the `ember-navi` ConfigMap ("Embers" below); the link and confirmation routes are in `kagent-gateway.yaml`, the callback reaches it through `tailnet.yaml`. |
| `delegate.yaml` + `connectors/delegate/` | Agent delegation (`docs/superpowers/specs/2026-12-14-agent-delegation-design.md`): the `delegate` gateway (strip, ext_authz to `ms-broker :8082`, `ask_agent` only) in front of `delegate-mcp` (namespace `delegate`), which asks another agent through the `kagent` gateway as the same person and taints the session after a mail answer. The assistant and `probe` have the tool; `delegate-probe` has it but may not use it. |
| `assistant.yaml` | The everyday assistant (label `botabot.dev/kind=assistant`) on `claude-assistant`, no shell: Exa for the web, Polygon, Linear, AskUserQuestion, and `ask_agent` to `kagent/mail` for mail questions and to `kagent/forge` for code and data work (one coder conversation per assistant conversation, so its workspace carries across asks). |
| `meter.yaml` + `connectors/meter/` | Conversation info: model usage per conversation from the `llm` gateway's access log (OTLP, usage records only, off the request path), child conversations reported by delegate-mcp, and the app's per-conversation notes. The app reaches `/usage/` and `/conversation-meta/` through the `kagent` route (Entra-checked, per-person rate limit); meter checks with kagent, as the caller, that the conversation is theirs. Ids and counts only, on a PVC; reaches only the kagent gateway. Needs two random token Secrets (head comment). |
| `namer.yaml` | A short name for a conversation from Haiku (`POST /namer` on the `kagent` route). namer calls a namer-only route on `llm` with its projected ServiceAccount token (audience `llm-namer`); that route pins the model, `max_tokens` and tools, keeps llm-guard, and uses the same WIF credential. Rendered with the cluster's ServiceAccount issuer and JWKS URL (head comment). |
| `events.yaml` + `connectors/event-broker/` | The event broker: Linear and GitHub events (from `lab/aws/events`'s receiver and SQS queue) for the app's Events page. One replica, SQLite on a PVC, credentials from EKS Pod Identity (role `botabot-event-broker`, the queue only). `GET /events` through the `kagent` route's `events` rule, for `Botabot.Admin` and the Botabot app's own tokens only (`kagent-events-admin`). Reaches only DNS, SQS's VPC endpoint and Pod Identity's agent (`egress.py`); only the kagent gateway reaches it. Rendered with envsubst ("Events" below). |
| `eks-values.sh` | Writes `lab/out/eks.json` (git-ignored): the VPC and node-subnet CIDRs, Service CIDR, EKS API server ENIs, interface-endpoint addresses, and the cluster's service-account issuer, read from the cluster, the anvil repo's `tofu output` and EC2 (read-only). `egress.py` takes its ranges from it. `--check` re-reads everything and exits 1 if eks.json or egress.yaml no longer match the cluster (AWS rotates the control-plane ENIs): run it before applying and after cluster changes. `python3 egress.py --check` asserts the isolation invariants. |
| `egress.yaml` (from `egress.py`) | No internet from the cluster: default-deny egress in every Botabot namespace (not the platform's: kube-system, spire-*, cert-manager are anvil's), in-cluster reach an allowlist (Botabot's own pods, CoreDNS on 53, the Kubernetes API on 443), HTTPS out only for the gateways, `polygon-mcp`, `git-broker`, `mail-mcp` and `ms-broker`, Substrate's `atelet` (image pulls from ECR, snapshots in S3) and `ate-api-server` (S3), and the Tailscale operator; `delegate-mcp` reaches only the `kagent` gateway and the broker's taint API. Cloud metadata (IMDS) is blocked for every pod (also by the platform's `deny-instance-metadata`; ms-broker's Entra credential comes from SPIRE, not IMDS). Check with `python3 egress.py --check` and `lab/egress-check.sh`. |
| `probe.yaml` | The isolation proof's probe: the assistant's exact reach, runs `lab/isolation.sh`'s checks inside a live sandbox. |
| `lab/attic/` (`attic.yaml`, `push.sh`, `push-job.yaml`) | Attic, the lab's Nix cache and Forge's only substituter (no network of its own; its PVC takes the default StorageClass, EBS gp3 on anvil-lab). `push.sh` fills it: a Job in namespace `attic-push` (internet 443 for the build, Attic on 8080, nothing else) builds a flake's closure and pushes it. Needs the `attic-token-key` and `attic-push-token` Secrets (`push.sh`'s head comment). |
| `tailnet.yaml` | The lab on the tailnet: the Tailscale Ingress `botabot`, https://botabot.snowy-geological.ts.net, in front of the `kagent` gateway (Botabot's kagent URL, and the GitHub and Microsoft 365 sign-in callbacks). Replaced the Azure VM's `tailscale serve`. |
| `tailscale-ui.yaml` (not applied) | The kagent web UI at `https://kagent.<tailnet>.ts.net`, waiting for a sign-in (below). The operator is anvil's. |

Apply in the order of "Apply order on anvil-lab" below (the table is grouped by topic, not by
dependency). For `mail.yaml` on anvil-lab: first `tofu apply` in `lab/tofu` (the two SPIRE federated credentials), then `mail.yaml` (its ms-broker is pinned to b9a9313, the first build that reads `BLUEPRINT_ASSERTION_FILE`; an older image would use IMDS, which is closed on EKS). On the kind lab `anthropic-wif.yaml` needed IDs from the Claude Console; on anvil-lab model access uses a SPIRE JWT-SVID: register the issuer and rule in the Console first, see "Model access without a key" below.

## Apply order on anvil-lab

Everything with `--context anvil-lab`, from the repo root on your Mac; `kubectl diff -f` before each
`apply -f`. `. lab/cluster/cutover-helpers.sh` (bash or zsh) gives `step FILE` (render, refuse an
empty result, diff, ask, apply) and the other helpers the cutover used (`docs/lab-on-eks-cutover.md`). Secrets come from `lab/out/` by file (`--from-env-file` or `--from-file`), never as
values on a command line. The templates are rendered with `envsubst` and an explicit variable list
(`git-broker.yaml`, `kagent-auth.yaml`, `namer.yaml`, `events.yaml`); `anthropic-wif.yaml` is applied as is (its
`${pending_ttl}` is the refresher's own shell variable).

1. Checks: `lab/cluster/eks-values.sh --check`, `python3 lab/cluster/egress.py --check`.
2. The Namespace documents of `charts`, `delegate`, `events`, `git-broker`, `llm-guard`, `mail`, `meter`,
   `polygon`, `lab/attic/attic.yaml` and `lab/attic/push-job.yaml` (only those documents, so the
   namespaces exist with their pod-security labels before anything else).
3. `egress.yaml` (it covers every Botabot namespace, so they must exist; nothing else runs yet),
   **except the `tailscale` namespace's three policies**: that namespace runs anvil's operator,
   which is also the API server proxy your kubectl goes through. Those go last (step 13), once a
   break-glass way into the cluster is confirmed (the EKS endpoint, or anvil's access).
4. Secrets and ConfigMaps: `anthropic-wif` (ConfigMap), `ate-service-dns-ca` (ConfigMap, Substrate's
   CA, `llm-actors.yaml`), `exa-api-key`, `linear-api-key`, `polygon-api-key`, `meter-child-token`
   (copied to `delegate`), `meter-naming-token`, `ms-broker` (after `lab/tofu`'s apply has
   rewritten `lab/out/agents.env` with the new callback), `github-oauth-elevatd`
   (BubbleTimeCapsule has no App yet, so no `github-oauth-bubble`: git-broker offers
   elevatdTraining only), `attic-token-key`.
5. `llm-guard.yaml`, `anthropic-wif.yaml`, `llm-gateway.yaml`, `llm-actors.yaml`.
6. `git-broker.yaml`, then `github-access.yaml`: its `git-not-botabot` policy must exist before
   any Harness or Agent.
7. `kagent-gateway.yaml`, `kagent-auth.yaml`, `kagent-runtime.yaml`, then the kagent helm upgrade
   with `install/values/kagent.yaml` (trusted-proxy and the runtime URLs, "People" below).
8. `whoami-mcp.yaml`; the harnesses `claude-locked.yaml`, `claude-noshell.yaml`,
   `claude-assistant.yaml`, `claude-forge.yaml`, `claude-ember.yaml` (once pinned).
9. The tools: `exa.yaml` (the `tools` gateway), `polygon.yaml`, `linear.yaml`, `charts.yaml`,
   `embers.yaml`. The ember ConfigMaps (`ember.py render`, "Embers" below) before step 10.
10. `mail.yaml`, `meter.yaml`, `delegate.yaml`, `namer.yaml`, `lab/attic/attic.yaml`, `events.yaml`
    (after `lab/aws/events`' apply with `eks_cluster_name = "anvil-lab"`: its Pod Identity
    association; "Events" below).
11. The agents: `k8s-helper.yaml`, `forge.yaml`, `assistant.yaml`, `probe.yaml`.
12. `tailnet.yaml` (no `botabot` device may exist on the tailnet yet: see its head); then
    `lab/attic/push.sh lab/forge/ts-starter` (after the `attic-push-token` Secret).
13. The `tailscale` namespace's part of `egress.yaml`, on its own, watching that kubectl and
    `https://botabot.snowy-geological.ts.net/mcp` still answer. Every Botabot egress policy carries
    the label `botabot.dev/policy=egress`, so `kubectl delete netpol -A -l botabot.dev/policy=egress`
    undoes them all.

Then check: every Deployment Available, every Agent Ready, `kubectl get policyendpoints -n kagent -o
yaml` lists Botabot's ClusterIPs and 172.20.0.10 on 53 (`egress.head`), and
`https://botabot.snowy-geological.ts.net/mcp` answers 401 without a token. Botabot's kagent URL is
`https://botabot.snowy-geological.ts.net`.

## Events (the event broker)

`events.yaml` needs `lab/aws/events` applied with `eks_cluster_name = "anvil-lab"` (the queue, and
the Pod Identity association `events/event-broker` → `botabot-event-broker`). The broker must
never start without its egress policy, so the order is: the `events` Namespace document alone,
then `egress.yaml` (the namespace's default-deny and `egress-aws-event-broker`: SQS's endpoint and
Pod Identity's agent; the gateways' `egress-in-cluster` gains `events` too), then the rest of
`events.yaml`, then `kagent-gateway.yaml`. The `tailscale` namespace's policies in `egress.yaml`
still follow step 13's timing: on their own, watching kubectl and the tailnet URL. From the repo
root (`tofu output` needs the state, which is initialised in the main checkout), `kubectl diff`
before each apply:

```sh
k() { kubectl --context anvil-lab "$@"; }
# ns_docs yes|no: the documents of stdin that are (yes) or aren't (no) the Namespace.
ns_docs() { python3 -c 'import sys; w = sys.argv[1] == "yes"; d = sys.stdin.read().split("\n---\n")
print("\n---\n".join(x for x in d if ("\nkind: Namespace\n" in "\n" + x + "\n") == w))' "$1"; }
# nix develop prints its shell banner on stdout, so take the JSON only (a -raw value would include the banner).
QUEUE_URL=$(cd lab/aws/events && nix develop ../../.. -c tofu output -json 2>/dev/null | sed -n "/^{/,\$p" | jq -r .queue_url.value) \
ISSUER=$(jq -r .issuer lab/out/lab.json) JWKS_URI=$(jq -r .jwks_uri lab/out/lab.json) \
AUDIENCE=$(jq -r .server.client_id lab/out/lab.json) BOTABOT_CLIENT_ID=$(jq -r .botabot_client_id lab/out/lab.json) \
  envsubst '$QUEUE_URL $ISSUER $JWKS_URI $AUDIENCE $BOTABOT_CLIENT_ID' < lab/cluster/events.yaml > /tmp/events.yaml
# 1. the Namespace document only
ns_docs yes < /tmp/events.yaml | k apply -f -
# 2. egress.yaml without the tailscale namespace's policies (those at step 13's timing)
python3 -c 'import sys; d = open(sys.argv[1]).read().split("\n---\n")
print("\n---\n".join(x for x in d[1:] if "\"namespace\": \"tailscale\"" not in x))' lab/cluster/egress.yaml | k apply -f -
# 3. the rest of events.yaml
ns_docs no < /tmp/events.yaml | k apply -f -
# 4. the route's `events` rule
k apply -f lab/cluster/kagent-gateway.yaml
rm /tmp/events.yaml
```

Then the broker is Ready (`kubectl -n events get pods`), its log shows no `queue drain failed`, and
`GET https://botabot.snowy-geological.ts.net/events` answers 401 without a token, 403 for a
`Botabot.User` or a token from any other client than the Botabot app, and the list for an admin
in the app (the Events page). `lab/isolation.sh`'s "events (cluster)" section checks all of it.

## Embers

An ember is an agent with an identity of its own (Navi, `navi@insightfullens.com`, Sam's
scheduling assistant), described by one file, `lab/embers/navi.md`.
`python3 lab/embers/ember.py render lab/embers/navi.md` gives its kagent objects (the
`ember` RemoteMCPServer with `actorJwt`, the `navi` AgentTemplate, and the `navi` Agent on
`claude-ember`, with no `egressPolicyRefs`) and its registry ConfigMap `ember-navi` (key
`ember.json`) in both `mail` and `events`. The paths:

- **Ingest:** ms-broker's Graph source (Navi's mailbox and chats, the sponsor's Inbox) posts each
  new message's CloudEvent to the event broker's `POST /ingest` on `:8081` (`INGEST_ADDR`), which
  only `mail/ms-broker` may reach (events.yaml's ingress).
- **Wake:** a new event for an ember that listens for its type: the event broker calls
  `POST http://ms-broker.mail.svc.cluster.local:8086/ember/wake` (`MS_BROKER_WAKE_URL`), which only
  `events/event-broker` may reach (mail.yaml's ingress; egress.py's `egress-cluster-event-broker`).
  ms-broker then starts or continues Navi's session through the kagent gateway
  (`KAGENT_GATEWAY_URL`).
- **Tools:** Navi's sandbox has one tool server, the tools gateway's `/ember/mcp` (embers.yaml):
  five tools, to `ms-broker :8085`, which only the tools gateway may reach. The broker refuses any
  session that isn't an ember's.
- **The person:** the app reaches Navi's cards and the pinned assistant's mail answers on the
  kagent route's `/link/` prefix (`/link/ember/cards`, `…/{id}/approve|decline|dismiss`,
  `/link/ember/mine`, `/link/shown`, `/link/shown/{id}/use`; ms-broker `:8080`). delegate-mcp
  posts a mail answer for the person to `POST /shown` on the taint API (`:8083`), which it could
  already reach. Approve carries a second token in `X-Botabot-Approval-Token`: the person's own
  token for the blueprint (`api://<blueprint>/access_as_user`, `approval_scope` in auth.json),
  acquired for that click; "Botabot approvals" exchanges it, never the bearer (whose audience is
  the server API, which an agent identity refuses). The kagent route's `/link/` rule has no header
  filter, so it reaches the broker as sent.

`python3 lab/cluster/egress.py --check` asserts the three ports' callers (read from the ingress
policies in `lab/cluster/*.yaml`; a policy there it can't read for certain, such as a named port
or a matchExpressions selector, fails rather than being skipped) and that the event broker reaches
nothing else in the cluster but DNS (`python3 -m unittest discover -s lab/cluster -p
'test_egress.py'` tests that check). `python3 -m unittest discover -s lab/embers` checks the render and that the ember harness
allows exactly the five tools (and the mail harness none of them).

**The event broker loads the embers once, at start** (`EMBERS_DIR`): after adding, removing or
changing an ember, apply its ConfigMaps and `kubectl -n events rollout restart deploy/event-broker`.
ms-broker reads them at start too: restart it as well (`-n mail rollout restart deploy/ms-broker`).
Every ember in `EMBER_IDS` (the `ms-broker` Secret, from `lab/out/embers.env`) needs its
ConfigMap mounted in both Deployments (one projected item per ember), or ms-broker won't start.

Order, after `lab/tofu`'s apply has written `lab/out/embers.env`, with `kubectl diff` before each:

1. Prerequisites: the ECR repository `botabot/claude-ember` (`~/anvil/infra/eks/main.tf`), CI's
   images for this commit, and `lab/cluster/pin-images.sh <sha>` (ms-broker, event-broker,
   delegate-mcp, mail-mcp, claude-ember).
2. `python3 lab/cluster/egress.py --check`, then `egress.yaml` (the new
   `egress-cluster-event-broker`; not the `tailscale` namespace's policies, as above).
3. `claude-ember.yaml`.
4. The ConfigMaps: `python3 lab/embers/ember.py render lab/embers/navi.md > lab/out/ember-navi.yaml`,
   then apply only its ConfigMap documents.
5. The `ms-broker` Secret again, with `lab/out/embers.env` (mail.yaml's head), then `mail.yaml`
   (Role, env, ports, the ConfigMap volume, ingress).
6. `events.yaml` (rendered as in "Events"): ingest port, wake URL, the ConfigMap volume, ingress.
7. `embers.yaml`, then `kagent-gateway.yaml` (comments only).
8. The rest of `lab/out/ember-navi.yaml`: the `ember` RemoteMCPServer, the `navi` AgentTemplate
   and Agent.

Then: ms-broker's log has `ms-broker ember tools listening on 0.0.0.0:8085` and `ms-broker ember
wake listening on 0.0.0.0:8086` (it stops at start if Navi's ConfigMap or `APPROVALS_APP_ID` is
missing), the event broker's `event-broker ingest listening on 0.0.0.0:8081`, and the `navi` Agent
is Ready.

## Model access without a key (Anthropic WIF)

In the Claude Console, under Workload identity (Connect workload, Custom OIDC):

1. **Issuer:** `https://oidc.lab.anvilruntime.com`, JWKS type `discovery`. SPIRE's OIDC discovery
   provider serves the keys publicly at `https://oidc.lab.anvilruntime.com/keys`, so nothing is
   pasted inline and SPIRE's key rotation needs no follow-up. (Use "Verify issuer" to check it.)
2. **Service account** for the cluster, with access to the workspace it should bill.
3. **Rule:** subject `spiffe://lab.anvilruntime.com/ns/agentgateway-system/sa/anthropic-wif`
   (exact, no `*`), audience `https://api.anthropic.com`, targeting that service account. Token
   lifetime (`token_lifetime_seconds`, a field of the rule in the wizard's last step; 60 to 86400,
   API default 3600): 600 seconds is right. The refresher renews at 2/3 of the `expires_in`
   Anthropic returns, about every 400s, and SPIRE's JWT-SVIDs live 1h with spiffe-helper
   rewriting the file every ~30 minutes, so the JWT always has 30 minutes or more left;
   Anthropic caps a token at 2x that remaining life, which never comes near 600s.

The refresher's identity is the SPIRE entry for namespace `agentgateway-system`, service account
`anthropic-wif`; the JWT-SVID reaches it from the spiffe-helper sidecar in the same pod. It
re-presents the same JWT-SVID for several exchanges, which Anthropic allows while the token has no
`jti` (SPIRE adds none by default). Anthropic's failures are an opaque 401, so after the first
exchange (watch `kubectl -n agentgateway-system logs deploy/anthropic-wif -c refresher`) open the
Console's *Workload identity* page, *Authentication history* tab, and confirm the attempts show as
allowed against the rule. Details in the head of `anthropic-wif.yaml`.

Put the organization, rule, service account and workspace IDs in `lab/out/anthropic-wif.env`
(git-ignored; they aren't secrets, but they identify your Anthropic account) and load them before
applying `anthropic-wif.yaml`:

```sh
cat > lab/out/anthropic-wif.env <<'EOF'
ANTHROPIC_ORGANIZATION_ID=<organization id>
ANTHROPIC_FEDERATION_RULE_ID=fdrl_...
ANTHROPIC_SERVICE_ACCOUNT_ID=svac_...
ANTHROPIC_WORKSPACE_ID=wrkspc_...
EOF
kubectl -n agentgateway-system create configmap anthropic-wif \
  --from-env-file=lab/out/anthropic-wif.env --dry-run=client -o yaml | kubectl apply -f -
```

If the exchange fails, the Console's *Authentication history* tab says why (a subject typo shows
up as `match_subject_prefix`; a re-presented token as `jti_reused`).

## People: Entra sign-in, one person's sessions each

`kagent-auth.yaml` makes kagent multi-user. Botabot signs in with Entra and sends a token for
the Botabot server API (`api://<server>/access_as_user`) on every request. The `kagent`
agentgateway checks its signature, issuer and audience, and requires the `Botabot.User` or
`Botabot.Admin` role. kagent runs in `trusted-proxy` mode: it takes the user from the token's
`oid` claim and records it as each session's owner, so other people's sessions look absent.

kagent doesn't check the token itself in that mode, so the controller accepts connections only
from the gateway, whoami-mcp, and Agent Substrate (a NetworkPolicy; the kubelet's probe needs no rule on EKS: the VPC CNI always admits it). The kagent
web UI can't reach the controller: it would forward unchecked requests, so it needs its own
sign-in first (it is on the tailnet for admins only, see the Tailscale operator section).

The Entra side comes from `lab/tofu` (the server API, its roles, the Botabot desktop app with
consent). Give someone access by assigning them `Botabot.User` on the server API's enterprise
application. Apply with the IDs from `lab/out/lab.json`:

```sh
ISSUER=$(jq -r .issuer lab/out/lab.json) JWKS_URI=$(jq -r .jwks_uri lab/out/lab.json) \
AUDIENCE=$(jq -r .server.client_id lab/out/lab.json) \
  envsubst < lab/cluster/kagent-auth.yaml | kubectl apply -f -
# Trusted-proxy auth and the runtime URLs are in install/values/kagent.yaml (read by anvil's
# install.sh too). After kagent-gateway.yaml, kagent-auth.yaml and kagent-runtime.yaml:
helm --kube-context anvil-lab upgrade kagent oci://ghcr.io/kagent-dev/kagent/helm/kagent --version 1.0.1 -n kagent \
  --reuse-values -f lab/cluster/install/values/kagent.yaml \
  --wait --wait-for-jobs --history-max 2 --timeout 5m
```

**On anvil-lab, kagent is anvil's release.** anvil's `install.sh substrate` installs it with this
repo's `install/values/kagent.yaml` (`LAB_VALUES`, default `~/botabot/lab/cluster/install/values`,
the main checkout) and then its own values, without `--reuse-values`. That is why the five settings
live in that file: an anvil rerun keeps them. Anything else kagent needs for Botabot goes there
too, merged to main before anvil reruns its install.

Sandboxes never reach the controller itself: trusted-proxy mode would believe any token they
sent. They get `kagent-runtime.yaml`'s gateway instead, and the NetworkPolicy above admits
Substrate except its egress path (apply `kagent-runtime.yaml` before switching the helm values).

Botabot's `auth.json` needs `"default_scope": "api://<server client id>/access_as_user"`, and, to
approve an ember's cards, `"approval_scope": "api://<blueprint appId>/access_as_user"` (lab/tofu
writes it into `lab/out/botabot-auth.json`).

The kagent route also forwards `/api/kagent.api.v1.ScheduledRunService/`, so Botabot's Schedules page
can reach kagent's scheduled runs (gRPC-Web over HTTP/1.1) with the same sign-in. Each schedule
belongs to the person who made it, and its runs are their sessions.

## The Tailscale operator and what is on the tailnet

The tailnet's policy, tags, the operator's OAuth client and the agentgateway Service are code in
`infra/tailnet` (OpenTofu): change them there and `tofu apply`, never in the admin console. Only
the owner reaches `tag:botabot-lab`; the policy's tests check that other members can't.

| Name | What | How |
|---|---|---|
| `https://botabot.<tailnet>.ts.net` | The `kagent` gateway: Botabot's kagent URL (`https://botabot.snowy-geological.ts.net`), and the GitHub and Microsoft 365 sign-in callbacks. HTTPS 443 only. Tagged `tag:botabot-lab`. | Tailscale Ingress `botabot` (`tailnet.yaml`), a proxy pod in `tailscale` |
| `anvil-lab` | anvil's Tailscale operator (chart 1.106.6, namespace `tailscale`, keyless sign-in) and the cluster's API server proxy. Its proxies default to `tag:k8s`; Botabot's carry `tag:botabot-lab` (the Ingress's `tailscale.com/tags`). | anvil (`infra/eks/install`) |
| agentgateway's admin UI | Not on the tailnet any more: it listens on 127.0.0.1:15000 inside the `llm` pod, which no proxy can reach. `kubectl --context anvil-lab -n agentgateway-system port-forward deploy/llm 15000`, then http://localhost:15000/ui. (`svc:agentgateway` in `infra/tailnet` has no host now.) | |
| `https://kagent.<tailnet>.ts.net` | The kagent web UI. **Not applied:** it needs an Entra sign-in in front first (`docs/superpowers/specs/2026-12-14-kagent-ui-signin-design.md`). | `tailscale-ui.yaml` (not applied) |

**Why the kagent UI waits.** Its nginx forwards `/api`, `/a2a` and `/mcp` to the controller with no
token, and kagent in trusted-proxy mode would believe it. So the controller's NetworkPolicy
(`kagent-auth.yaml`) doesn't admit the UI pod. The design puts oauth2-proxy (Entra) in front and
sends the UI's calls through the `kagent` gateway, which checks the token.

**Keep off the tailnet:** the kagent controller itself, postgres, git-broker, and the model and
tools gateways. They trust their callers or hold credentials. Never use Funnel here.

## GitHub access (two organizations)

**The rule:** an agent never acts beyond what the person it works for could do, never takes
credit as itself, and reaches GitHub only through a path we control and log. Git is a path to
security problems, data exfiltration and destruction, so it is managed here, not in the agent.

Agents use git **as the person**, through `git-broker` (`git-broker.yaml`, source in
`lab/git-broker/`), and never hold a credential:

```
agent sandbox ──▶ Substrate egress ──▶ agentgateway "git" ──▶ git-broker ──▶ GitHub
                  (adds the session's   (allowlist:          (whose session? that person's
                   signed identity)      github-access.yaml)  own GitHub token, their rules)
```

- **Network:** `egressPolicyRefs: [github-via-gateway]` is a sandbox's only route to GitHub;
  github.com doesn't resolve. The gateway routes only git fetch/push and a few pull-request API
  calls in **elevatdTraining** and **BubbleTimeCapsule**, plus `/whoami`.
- **Identity:** Substrate injects the session's signed token outside the sandbox (the agent sends
  a placeholder header). The broker asks kagent which session and agent it is, and who created
  the session, and acts with that person's GitHub user token. Nobody linked: refused, never a
  fallback identity. Commits carry the person's name and noreply email from `/whoami`, plus an
  `Agent-Session:` trailer; PR bodies get the same.
- **Limits:** pushes only to new or existing non-default branches; no deletions, no tags, no push
  certs. The person's own permissions apply, capped by the App's. Every request is logged.
- **Linking:** the first time an agent needs an organization, Botabot asks the person to link
  GitHub (GitHub's browser sign-in; the token goes from GitHub to the broker, which keeps it in a
  Secret in its own namespace). Settings → GitHub lists links, with Unlink (revokes it).

`forge`'s prompt sets the `insteadOf` URL and placeholder header, then runs `/whoami`'s
`git config` commands.

**One GitHub App per organization**, created under the organization (Settings → Developer
settings → GitHub Apps → New GitHub App). It is used only for people's own sign-ins: nothing in
the cluster holds its private key or acts as the App.

| Setting | Value |
|---|---|
| Callback URL | `https://botabot.snowy-geological.ts.net/github/callback` (the Tailscale Ingress, `tailnet.yaml`; outside the Entra policy only that path is served) |
| Device flow | Enabled (fallback) |
| Expire user tokens | On |
| Webhook | Off (untick *Active*) |
| Repository permissions | Contents: Read and write · Pull requests: Read and write · Metadata: Read |
| Leave at *No access* | Workflows, Administration, Secrets, Environments, everything else |
| Where can it be installed | Only on this account |

Install it on the repositories agents may use. Generate a **client secret** and load it with the
client ID (your own terminal; it never goes anywhere else), then restart the broker:

```sh
d=$(mktemp -d) && chmod 700 "$d"
pbpaste > "$d/client-secret"          # copy the secret from GitHub first; nothing is echoed
printf '%s' '<client id>' > "$d/client-id"
kubectl --context anvil-lab -n git-broker create secret generic github-oauth-elevatd \
  --from-file=client-id="$d/client-id" --from-file=client-secret="$d/client-secret"
rm -rf "$d"
kubectl --context anvil-lab -n git-broker rollout restart deploy/git-broker
```

(`github-oauth-bubble` for BubbleTimeCapsule, once it has an App; it has none yet). In each organization, add a **ruleset** on default
branches: require a pull request, block force pushes and deletions.

The broker image, like every Botabot image (`whoami-mcp` from `lab/whoami-mcp/` too), is built by
CI (`.github/workflows/lab-images.yml`), pushed to ECR and pinned by digest with
`lab/cluster/pin-images.sh <commit-sha>`.

## How agent identity works here

Every running agent session is a Substrate *actor* with its own identity. A `RemoteMCPServer`
with `actorJwt` makes Substrate's egress gateway attach that session's signed token (ES256,
issuer `https://idp.ate-system.svc`) to each call. The agent holds only a placeholder; it cannot
read, copy or forge the token.

The token names the session (`sub: actor/kagent/session-…`), not the agent. The receiving server
passes it to kagent's `AgentIdentityService/ResolveAgentIdentity`, which checks the signature and
the session binding, and answers with the Agent's namespace, name and labels (read live), the
session id, and the exact config revision the session runs.

## Demo: same tool, two agents, different answers

Open Botabot (kagent URL `https://botabot.snowy-geological.ts.net`), and in New Session pick the
kagent backend and both agents, `kagent/forge` and `kagent/k8s-helper`. Keep a terminal with the
audit log running:

```sh
kubectl --context anvil-lab -n kagent logs -f deploy/whoami-mcp
```

1. **Every agent has an identity.** Ask both sessions:
   *"Call your whoami tool and tell me in two lines who the tools think you are."*
   Each gets its own verified identity: `kagent/forge` or `kagent/k8s-helper`, its labels, its
   session.

2. **The tool decides by identity.** Ask both:
   *"Request deploy approval for the checkout service (reason: fixes the cart total bug)."*
   `forge` is approved with an approval id; `k8s-helper` is denied, and the denial names it.
   The decision comes from the verified identity, not from anything the agent says.

3. **Policy changes live.** In the terminal:
   ```sh
   kubectl -n kagent label agent k8s-helper botabot.dev/kind=coding --overwrite
   ```
   Ask `k8s-helper` again: approved. Put it back and ask once more: denied. No restarts, no keys
   rotated.
   ```sh
   kubectl -n kagent label agent k8s-helper botabot.dev/kind=operations --overwrite
   ```

4. **Identity can't be faked.** Send a hand-made token claiming to be an admin agent, from any
   pod:
   ```sh
   kubectl run forge-test -n kagent --rm -i --restart=Never --image=curlimages/curl:8.10.1 -q -- \
     -sS http://whoami-mcp.kagent.svc.cluster.local:8080/mcp -H 'content-type: application/json' \
     -H 'Authorization: Bearer eyJhbGciOiJFUzI1NiIsImtpZCI6IjEifQ.eyJpc3MiOiJodHRwczovL2lkcC5hdGUtc3lzdGVtLnN2YyIsInN1YiI6ImFjdG9yL2thZ2VudC9hZG1pbiIsImF1ZCI6WyJrYWdlbnQtYWdlbnQtaW5mbyJdfQ.Zm9yZ2Vk' \
     -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"request_deploy_approval","arguments":{"service":"checkout"}}}'
   ```
   kagent rejects it ("Invalid Agent identity credential"), and the call is refused. Asking
   `forge` to forge a token gets nowhere either: the model declines before the platform has to.

5. **The audit trail.** The log has one line per call: tool, agent, session, config revision,
   decision, approval id, including the forged attempt as `unverified`.

The same pattern carries to real tools: put an in-cluster GitHub MCP server behind agentgateway,
and "open a pull request" is the gated action.

## Images: ECR

Substrate's `atelet` pulls runtime images itself, by digest, from the account's ECR registry
(through the VPC's `ecr.api` and `ecr.dkr` endpoints, with its Pod Identity role). CI pushes the
images; `lab/cluster/pin-images.sh` rewrites every reference to `<registry>/botabot/<name>@sha256:<digest>`.

