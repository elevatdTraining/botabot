# Architecture

**As of 2026-12-22** (the lab on anvil-lab, EKS; until then an Azure VM with kind). The whole system, from the Botabot app on your Mac to the agents' sandboxes, the gateways they must go through, the connectors behind those gateways, and the outside services. A PDF of this page as of 2026-12-15 is in `docs/wiki/Architecture.pdf`. Dashed boxes are designed but not built yet (nothing is dashed now).

```mermaid
flowchart TB
  classDef ui fill:#f3eefc,stroke:#7b5cc4,color:#2a1a4e
  classDef gw fill:#fff4e0,stroke:#d48806,color:#3d2600
  classDef ctl fill:#eaf4fb,stroke:#3b82b5,color:#0f2b40
  classDef sbx fill:#fdecec,stroke:#c94a4a,color:#4a1010
  classDef conn fill:#e8f7ee,stroke:#2f9e5b,color:#0f3d22
  classDef ext fill:#f2f2f2,stroke:#888,color:#222
  classDef planned fill:#ffffff,stroke:#999,stroke-dasharray:5 4,color:#666

  subgraph MAC["Your Mac"]
    UI["Botabot app (Rust, GPUI)<br/>fleet view · composer · approvals<br/>Info pane · schedules · GitHub link"]:::ui
    Local["local backends<br/>Claude Code CLI · Agent SDK"]:::ui
    Srv["Botabot server<br/>sign-in discovery"]:::ui
  end

  ENTRA["Entra ID<br/>sign-in, app roles,<br/>Agent ID tokens"]:::ext
  TS["Tailscale Ingress<br/>botabot.&lt;tailnet&gt;.ts.net<br/>/github/callback · /link/m365/callback"]:::ext

  subgraph VM["anvil-lab: EKS (us-east-2), shared with anvil"]
    KGW["kagent gateway<br/>Entra token + Botabot role"]:::gw

    subgraph KAGENT["kagent + Agent Substrate"]
      CTL["kagent controller<br/>agents, sessions,<br/>schedules, A2A"]:::ctl
      subgraph SBX["gVisor sandboxes, one per session<br/>no internet, no credentials; arrows 4 and 5 apply to each"]
        ASSIST["assistant<br/>no shell: MCP tools +<br/>AskUserQuestion"]:::sbx
        CODER["Forge<br/>shell, workspace, Nix"]:::sbx
        K8S["k8s-helper"]:::sbx
        PROBE["probe<br/>(isolation proof)"]:::sbx
        MAILAG["mail agent<br/>mail tools only"]:::sbx
      end
      EGRESS["Substrate egress<br/>grants per agent, adds the<br/>session's actor token"]:::ctl
    end

    subgraph AGW["agentgateway: every way out"]
      RT["kagent-runtime<br/>runtime gRPC only"]:::gw
      LLM["llm<br/>actor token required,<br/>llm-guard check, WIF token"]:::gw
      TOOLS["tools<br/>per-tool allow-lists<br/>exa · polygon · charts · linear<br/>holds after mail, charts for two agents (ext_authz)"]:::gw
      GIT["git<br/>to git-broker"]:::gw
      MAILGW["mail<br/>ext_authz, 3 tools"]:::gw
      DELGW["delegate<br/>ext_authz, ask_agent only"]:::gw
    end

    subgraph CONN["connectors and helpers"]
      GUARD["llm-guard<br/>no server-side tools"]:::conn
      WIF["anthropic-wif<br/>token refresher"]:::conn
      POLY["polygon-mcp (Rust)"]:::conn
      CHARTS["charts-mcp (Rust)<br/>show_chart, checks only<br/>holds nothing, no egress"]:::conn
      BROKER["git-broker (Go)<br/>person's GitHub token"]:::conn
      MSB["ms-broker + mail-mcp<br/>Agent ID exchange, taint,<br/>confirmations (Rust)"]:::conn
      DMCP["delegate-mcp (Rust)<br/>ask_agent → mail, Forge"]:::conn
      METER["meter (Rust)<br/>usage per conversation<br/>ids and counts only"]:::conn
      NAMER["namer (Rust)<br/>short conversation names<br/>Haiku, no tools"]:::conn
      ATTIC["Attic<br/>Nix cache, Forge's only source<br/>public-read, no egress"]:::conn
      EVB["event-broker (Rust)<br/>Linear and GitHub events<br/>SQLite, admins only"]:::conn
    end
  end

  subgraph OUT["Outside services"]
    ANT["Anthropic API"]:::ext
    EXA["Exa"]:::ext
    PG["Polygon.io"]:::ext
    LIN["Linear"]:::ext
    GH["GitHub"]:::ext
    GRAPH["Microsoft Graph"]:::ext
    subgraph AWS["AWS (lab/aws/events)"]
      RCV["event receiver<br/>Lambda function URL<br/>checks signatures"]:::ext
      SQS["SQS queue<br/>+ dead-letter queue"]:::ext
    end
  end

  UI -- 1 --> Srv
  UI -- 2 --> ENTRA
  UI -- 3 --> TS --> KGW --> CTL
  UI --- Local
  CTL -- 4 --> ASSIST
  ASSIST -- 5 --> EGRESS
  EGRESS --> RT --> CTL
  EGRESS --> LLM
  EGRESS --> TOOLS
  EGRESS --> GIT
  EGRESS --> MAILGW
  EGRESS --> DELGW --> DMCP
  DMCP -- 11 --> KGW
  LLM -- 6 --> GUARD
  WIF -. token .-> LLM
  LLM --> ANT
  TOOLS -- 7 --> EXA
  TOOLS --> POLY --> PG
  TOOLS -- 18 --> CHARTS
  TOOLS -. ext_authz .-> MSB
  TOOLS --> LIN
  GIT -- 8 --> BROKER --> GH
  MAILGW --> MSB --> GRAPH
  KGW -- 9 --> BROKER
  LLM -- 14 --> METER
  DMCP -- 14 --> METER
  KGW -- 15 --> METER
  KGW -- 15 --> NAMER
  NAMER -- 16 --> LLM
  NAMER -- 14 --> METER
  METER -. owner check .-> KGW
  KGW -- 17 --> MSB
  EGRESS -- 19 --> ATTIC
  LIN -- 20 --> RCV
  GH -- 20 --> RCV
  RCV --> SQS
  EVB -- 20 --> SQS
  KGW -- 20 --> EVB
```

**What happens, by number:**

1. The app asks the Botabot server how to sign in (`/.well-known/botabot`).
2. You sign in with Entra (auth code + PKCE). The token carries a `Botabot.User` or `Botabot.Admin` role.
3. The app talks A2A and REST to kagent over the tailnet, through the `kagent` gateway, which requires that Entra token. The local backends (Claude Code CLI, Agent SDK) run on the Mac and skip the cluster entirely.
4. kagent wakes the session's sandbox under Agent Substrate: gVisor, the session's durable workspace, no network except its egress grants.
5. Everything a sandbox sends goes through Substrate's egress, which allows only the agent's granted origins (all inside agentgateway) and adds the session's signed actor token. The sandbox only ever holds placeholders.
6. Model calls: the `llm` gateway requires the actor token, has `llm-guard` refuse Anthropic's server-side tools, and adds a short-lived Anthropic token that `anthropic-wif` gets by workload identity federation. There is no API key anywhere.
7. Tools: the `tools` gateway lets through only the allowed tool names for Exa, Polygon (our Rust connector, which holds the Polygon key), charts (step 18) and Linear (the gateway holds the key).
8. Git: the `git` gateway sends clones and pushes to `git-broker`, which works out whose session it is from kagent and uses that person's own GitHub token. Pushes never touch the default branch.
9. Linking GitHub and "Connect Microsoft 365" (once) go from the app through the `kagent` gateway to the brokers.
10. Mail: the `mail` gateway asks `ms-broker`, which does the Entra Agent ID exchange (its SPIRE JWT-SVID as the blueprint's credential, then on behalf of the person) and returns a Graph token for that one agent. `mail-mcp` reads only that person's mailbox, read-only. The `mail` agent itself has only its three mail tools (`list_messages`, `get_message`, `search_messages`): it runs on the `claude-noshell` harness, whose Claude Code managed settings refuse any tool call no managed allow rule covers (the only ones are those three tools), deny every built-in tool (the shell, file reads and writes, subagents, skills, the web), load no other MCP server and run no hooks, in an image with no curl, jq or Python. `isolation.sh` checks the tools the live mail session offers the model (`mail_no_shell`).
11. Delegation: the assistant has no shell. It runs on the `claude-assistant` harness (Claude Code managed settings: only its MCP tools, Exa, Polygon, Linear and delegate, plus `AskUserQuestion` are allowed; every other built-in tool is denied and never offered; HTTP hooks only to loopback, which is kagent's own hook for parking a question), so code, scripts, queries, data files, analysis and git go to `kagent/forge`, the only agent with a shell besides the isolation probes. The assistant (or `probe`) calls `ask_agent` on the `delegate` gateway; the broker allows only those two callers, and the targets are `kagent/mail` and `kagent/forge` (a delegate can't delegate further). `delegate-mcp` asks the target through the `kagent` gateway as the same person, with the caller's Agent ID token. Mail's answers are cut to 6000 characters with links removed, and taint the conversation. Forge's answers get 12000 characters with links kept while the conversation hasn't seen mail; once it has, the strict rules apply and Forge's own conversation is tainted too, so what it does outbound needs the person's Allow. That taint is in place before Forge can run anything: `delegate-mcp` creates Forge's conversation first (kagent's `create_session`, as the person, with no message), marks it tainted at the broker, and only then sends the task into it; any failure before the send, and nothing is sent. `delegate-mcp` keeps one child conversation per (person, caller, conversation, target), in ConfigMaps in its namespace (ids and a binding hash), checks a remembered one with kagent as the person's before marking it, so Forge's workspace carries across asks and restarts. The app shows the step as "Writing code" and links "Open Forge's work" (the child conversation, read-only); Forge's held calls are shown for Allow or Deny in the assistant's conversation.
12. Confirmations (D1): in a conversation tainted by mail, `web_search_exa`, `web_fetch_exa`, Linear's `CreateIssue`, `UpdateIssue` and `PostComment` (on the Linear route, every Linear call but its reads), and git pushes and pull requests (body included) pass only with the person's Allow in the app, for exactly the call they were shown. A call with hidden characters, or too long to show whole, can only be denied; a request body the broker can't read whole (empty, or cut at the gateway's 1 MiB) is refused. Only the person's own sign-in (the Botabot app, or Azure CLI for the lab scripts) can Allow: an agent's token for the same person can't. The `tools` ext_authz is fail-closed, so Exa and Linear reads depend on `ms-broker` being up.
13. Asking first (D2): the assistant calls `request_approval` on the `delegate` gateway with every outbound call it plans; the app shows them as one card, and Allow approves exactly those calls, once each. The tool call waits up to 120 s for the answer (the assistant's MCP client allows a tool call 330 s, set in the `claude-assistant` harness).
14. Usage (meter): the `llm` gateway sends an access-log record for every model call to `meter` (token counts, model name, response id and the session's id, nothing else). `delegate-mcp` tells `meter` which child conversation it made for which parent (retried after about 3 s and 15 s; if it still fails, `meter` marks the parent's usage partial), and `namer` reports its own naming calls. `meter` keeps ids, model names and counts only (no prompts, answers, titles or tool arguments), adds up cost from a price table, and answers 404 for a conversation that isn't yours. If it was unreachable while a conversation was active, the Info pane says some usage may be missing.
15. Info and names: the app asks `meter` (`/usage/`, `/conversation-meta/`) and `namer` (`/namer`) through the `kagent` gateway with the person's Entra token. Both ask kagent, with that same token, whether the conversation is the person's. The gateway limits each person (by the token's `oid`): `/usage/` 120 a minute, `/namer` 10, `GET /conversation-meta/` 60, `PUT /conversation-meta/` 30 and `/link/taint/summary` 120, each with a small burst on top. While kagent is down, Info shows no usage yet: `meter` can't check ownership and answers as for an unknown conversation.
16. Naming: after a conversation's first turns the app sends `namer` the first messages; `namer` asks Haiku for a name of at most six words on its own `llm` route (its own ServiceAccount token, model, `max_tokens` and tools fixed, llm-guard still applied) and gives the name back. It holds no API key and keeps no text. A sandbox can't use that route.
17. Held-call counts: the Info pane asks `ms-broker` (`GET /link/taint/summary`, through the `kagent` gateway) how many calls waited for the person's Allow in a conversation and how many were allowed or denied. The broker keeps those counts per session, checks that the conversation is the caller's, and keeps them after the held calls are settled.
18. Charts: `show_chart` on the `tools` gateway goes to `charts-mcp`, which only checks the chart against the v1 schema (at most 8 series and 2,000 points; over a cap is refused, never cut) and answers `shown` or `invalid: ...`. It holds nothing, stores nothing, logs only the chart type and point count, and its namespace has no egress, not even DNS. The route's ext_authz asks `ms-broker`, whose `CHARTS_FROM` lets only `kagent/assistant` and `kagent/forge` through. The app draws the chart from the call's arguments, which kagent keeps in the conversation's history, so a chart is still there when you reopen the conversation. Forge makes the big ones: `delegate-mcp` reads Forge's stored task and adds a `chart:` line (Forge conversation and call ids, never the data) to its answer, the assistant shows it with `{"ref": ...}`, and the app loads it only from one of this conversation's own Forge children, with the person's sign-in, and validates it again. Anything else shows "This chart couldn't be loaded".
19. Nix for Forge: Forge runs on the `claude-forge` harness (`claude-locked` plus Nix 2.36.1, single-user, no sandbox of its own: gVisor is the sandbox). Its only substituter is the lab's Attic cache `forge`, which a trusted builder fills from a Kubernetes Job outside every sandbox (`lab/attic/push.sh`, namespace `attic-push`: the TS/JS starter's toolchain and node_modules, its dev shell, and the flake's nixpkgs source). The cache is public-read and the sandbox holds no token; only Forge's EgressPolicy names Attic's origin, Attic admits only Substrate's egress, and has no egress itself. cache.nixos.org and GitHub don't resolve from the sandbox, and a path the cache lacks fails instead of being built or fetched. Forge starts each TS/JS project from the starter's `ts-app` flake template (`forge-new-app`), which reuses the starter's cached dev shell and node_modules, so a project can have its own name.
20. Events: Linear and GitHub send signed webhooks to the event receiver, a Lambda function URL in AWS (`lab/aws/events`). It checks each signature (and Linear's timestamp), turns the delivery into a CloudEvent (ids, a link and a 200-character title, never the raw payload) and puts it on an SQS queue; it can't read the queue. In the cluster, `event-broker` (namespace `events`) long-polls that queue with EKS Pod Identity credentials (a role for that one queue: receive, delete, read its attributes), through the VPC's SQS endpoint, stores each event in SQLite on its volume for 30 days (the id dedupes a re-delivery) and only then deletes the message; after five failed receives a message moves to the dead-letter queue. The app's Events page asks it, `GET /events` through the `kagent` gateway, which answers only `Botabot.Admin` tokens issued to the Botabot app itself: an agent's token for the same person is refused, so no agent pulls event text into its context with nobody behind the request. The broker reaches only DNS, SQS's endpoint and Pod Identity's agent, and only the kagent gateway reaches it.

**In the app:** the sidebar lists conversations (names from `namer`, or the person's own via Rename) with "+ New conversation" at the bottom; Ctrl/⌘-1 to 8 jump to the first eight and Ctrl/⌘-9 to the last. The Info pane (Ctrl/⌘-I, or the ⓘ button) shows usage, activity, held calls, accounts used and what protected the conversation. Charts from `show_chart` are drawn natively in the transcript (line, area, bar, candlestick, pie); one the app can't draw shows "This chart couldn't be drawn" with its values in a table.

## Who can reach what

| From | Can reach | Can't reach |
|---|---|---|
| Your Mac (tailnet) | `kagent` gateway at `https://botabot.<tailnet>.ts.net` (Entra token required; `tag:botabot-lab`, owner only) | everything else in the cluster (the agentgateway admin UI only by `kubectl port-forward`) |
| A sandbox | its granted origins on agentgateway: `kagent-runtime`, `llm`, `tools` (allowed tools only), `git`, and per agent `mail` or `delegate`; Forge also the lab's Attic cache (read-only) | the internet, cloud metadata, the Kubernetes API, the kagent controller, connectors directly |
| agentgateway | the connectors, and HTTPS out (each gateway only to its own services) | — |
| A connector or broker | its one upstream over HTTPS | everything else outside (egress NetworkPolicy) |
| `event-broker` | SQS through the VPC's endpoint, Pod Identity's agent (its AWS credentials), DNS | the internet, cloud metadata, every other pod and Service; only the `kagent` gateway reaches it |
| Any other pod | in-cluster services | the internet (default-deny egress in every namespace) |

`lab/isolation.sh` proves the sandbox row from inside a live sandbox; `lab/egress-check.sh` proves the egress policy; `docs/wiki/Isolation.md` lists every layer.

## Where to read more

| Topic | Page |
|---|---|
| A prompt from Enter to reply | `docs/wiki/Prompt-Flow.md` |
| Isolation layers and the proof | `docs/wiki/Isolation.md` |
| Agent identity (actor tokens, Agent ID) | `docs/wiki/Agent-Identity.md` |
| Model gateway | `docs/wiki/Inference-Gateway.md` |
| Mail over Graph | `docs/wiki/Mail-Architecture.md` |
| The app's own structure | `README.md` → Architecture |
| Lab manifests | `lab/cluster/README.md` |
