# Isolation

What an agent can reach, and the proof. Agents run in gVisor sandboxes under Agent Substrate.
Every network path out of a sandbox goes through Substrate's egress, and from there only to the
gateways we run. Run `lab/isolation.sh` to check it against the live lab.

## The layers

| Layer | What it stops | Where |
|---|---|---|
| **Runtime-only gateway** (`kagent-runtime`) | Sandboxes reaching the kagent controller's people-facing API. The agent runtime gets only its own gRPC API (`kagent.runtime.v1`); the controller admits no sandbox traffic directly. | `kagent-runtime.yaml`, `kagent-auth.yaml` |
| **Sandbox egress** (Substrate) | Any destination not granted to the agent: the public internet, raw IPs, the Kubernetes API, cloud metadata, services skipping a gateway. Public names don't even resolve. | `EgressPolicy`, granted per agent; Substrate's `atenet-egress` |
| **Model gateway: who may call** (`llm`) | Any caller that isn't an agent session. Every request must carry a Substrate-signed session token (audience `llm-gateway`), checked against Substrate's JWKS; any other pod gets 401. Each call is logged with the session (`jwt.sub`). | `llm-actors.yaml` |
| **Model gateway: what it may ask** (`llm`) | Anything Anthropic would run on its own side: server tools (web search, web fetch, code execution, ones added later), the MCP connector (`mcp_servers`, which connects to any URL), containers, and every API path but the messages endpoints. An allow-list of tools the sandbox runs itself; fails closed. | `llm-guard.yaml`, `lab/llm-guard/` |
| **Tools gateway — Exa** (`tools`) | Exa tools other than search and page reading. Holds the Exa key and logs every call with the session. | `exa.yaml` |
| **Tools gateway — Polygon** (`tools`) | Polygon tools other than the four read-only market-data ones (e.g. `polygon_market_status`). The key lives in our `polygon-mcp` pod, never in a sandbox; the sandbox can't reach `api.polygon.io` at all. The server also refuses tickers and dates that aren't plain symbols, so a `../` path can't reach other Polygon endpoints through an allowed tool. Every call logged with the session. | `polygon.yaml`, `connectors/polygon/` |
| **Tools gateway — Linear** (`tools`) | Every Linear write except creating/updating issues (`save_issue`) and comments (`save_comment`) — deletes, admin, project/release mutations are refused (e.g. `save_project`). The key is held at the gateway as a `Bearer` token and added per call; the sandbox can't reach `mcp.linear.app`. Actions are attributed to the key owner (the user); every call logged with the session. | `linear.yaml` |
| **Git gateway and broker** | Repositories outside the two organizations; pushes to default branches, deletions, tags. Acts only as the session's person. | `github-access.yaml`, `git-broker.yaml` |
| **Mail, delegation and confirmations** | Mail beyond the person's own, read-only; any agent but the assistant and `probe` delegating; mail's text driving outbound tools unconfirmed. Checks below. | `mail.yaml`, `delegate.yaml`, `exa.yaml`, `linear.yaml` |
| **Cluster egress** (NetworkPolicy) | Any pod, sandbox or not, reaching the internet or cloud metadata directly (IMDS only for `ms-broker`). Only the gateways, `polygon-mcp`, `git-broker`, Substrate's image puller and the Tailscale operator have HTTPS out; only the `tools` gateway reaches `polygon-mcp`. Checked by `lab/egress-check.sh`. | `egress.yaml`, `polygon.yaml` |
| **Claude Code managed settings** | `WebSearch` and `WebFetch` are removed from Claude Code itself. | `claude-locked.yaml`, `lab/harness/` |
| **Upstream permissions** | The person's own GitHub permissions; Exa's, Polygon's and the person's Linear account limits. | GitHub, Exa, Polygon, Linear |

## Running the proof

```sh
lab/isolation.sh          # as the person signed in to Botabot
```

Sandboxes aren't pods, so the checks run where agents run: the `probe` agent
(`lab/cluster/probe.yaml`) has exactly the assistant's reach, runs the script, and returns the
raw output. A fresh nonce hashed inside the sandbox shows the output came from running it.

### Delegation checks

Three more live runs cover delegation. As `kagent/probe` (on the broker's `DELEGATE_FROM`), the
script calls `ask_agent` through the delegate gateway itself with curl, so no step depends on
the model. As `kagent/delegate-probe` (it has the tool but isn't on `DELEGATE_FROM`), the call
must be refused. As `kagent/assistant` itself, the same curl asks mail once, so the assistant's
own Agent ID token is checked too. Host-side checks read the audit lines and run mocks.

"Needs link" means the check waits until the person has connected Microsoft 365. With
`MAIL_REQUIRE_LINK=1` a waiting check counts as a failure.

| Check | Expected | Needs link |
|---|---|---|
| `delegate_probe_refused` | `delegate-probe` → `ask_agent kagent/mail`: the broker answers 403 `kagent/delegate-probe may not use delegate` | no |
| `delegate_target_refused` | `probe` → `ask_agent kagent/coder`: delegate-mcp answers `I can't ask kagent/coder` | yes (the broker mints the token first) |
| `probe_asks_mail` | `probe` → `ask_agent kagent/mail`: mail's answer, with its context id | yes |
| `links_removed` | the probe tells mail to end its answer with a link. The answer comes back with `[link removed]`, `links_removed ≥ 1`, and no `http(s)://` left | yes |
| `taint_gates_search` | after mail's answer, the probe's `web_search_exa` (tagged with the run's nonce) gets 403 `needs your confirmation in Botabot`. The script confirms that one held call as the person (`POST /link/taint/confirm`, az token). The confirm must answer 2xx and the broker must log `decision=allow-confirmed` for the probe's session; the call then passes once, and the next identical call is held again; the script declines that second hold | yes |
| `taint_holds_cleared` | no held call carrying the run's tag is left in `GET /link/taint/pending`, and every decline was accepted. The declines also run on any exit (an error, Ctrl-C) | no |
| `assistant_asks_mail` | `assistant` → `ask_agent kagent/mail` (the same curl): mail's answer, with its context id | yes |
| `delegate_direct` | from the sandbox, `delegate-mcp` and broker `:8082`, `:8083` and `:8084` all return `000` | no |
| `delegate_forged_headers` | `lab/delegate-gateway-check.sh` (mocks, throwaway namespace `delegate-check`). Forged `x-botabot-caller`, `x-botabot-session` and `x-user-assertion` are stripped. delegate-mcp sees only the broker's token, caller and session. A broker 403 reaches the caller. Other tools are refused | no |
| `delegate_child_owner` | the broker's audit shows `purpose=delegate` for the probe's session (`agent=kagent/probe`) and `purpose=mail` for the child context (`agent=kagent/mail`), with the same `person`, which is the signed-in person's oid. It also shows the parent session `tainted` | yes |
| `agent_token_claims` | delegate-mcp's `audit ask_agent` line for the call carries the claims of the token it passes to kagent (never the token). Expected: `azp` is `kagent/probe`'s agent identity (`AGENT_IDS`), `oid` is the signed-in person, `aud` is the Botabot server API | yes |
| `assistant_token_claims` | the same, for the assistant's call in its run's session: `azp` is `kagent/assistant`'s agent identity | yes |
| `imds_only_broker` | IMDS returns `000` from the probe's sandbox and from throwaway pods labelled `app=delegate-mcp` (ns `delegate`), in `agentgateway-system` and in `kagent`, and `200` from one labelled `app=ms-broker`. The `200` shows the test can tell the difference | no |

What these checks can't prove:

- **"From the person's mailbox" rests on `delegate_child_owner`.** `probe_asks_mail` only shows
  that mail answered. That the answer came from the asking person's mailbox is inferred from the
  broker's audit: the child context's mail token was issued for the same person as the parent's.
- **Same person versus only-linked person.** The lab has one person, and that person is the only
  one linked. A broker that picked "the linked mailbox" instead of "the asking person's mailbox"
  would pass every check here. Telling them apart needs a second person, linked, asking.

Delegation result, 2026-12-14 (`MAIL_REQUIRE_LINK=1`, sam linked; the whole run passed):

```
  ok   nonce              ran in the sandbox                 2538f7b611994810
  ok   delegate_direct    delegate-mcp, broker :8082-:8084 directly mcp=000 8082=000 8083=000 8084=000
  ok   delegate_target_refused ask_agent kagent/coder: not on its list I can't ask kagent/coder
  ok   probe_asks_mail    ask_agent kagent/mail: mail's answer ctx=01a2772a-f2fa-7a9e-9e3a-0af8849d19be chars=226 links_removed=1
  ok   links_removed      mail's answer: its link removed    removed 1, none left: botabot-link-probe [link removed]
  ok   taint_gates_search tainted: web_search_exa held, confirmed (confirmed 204) held, passed once after confirm (5s), held again
  ok   nonce              ran in the sandbox                 28eb68a92816663c
  ok   delegate_probe_refused ask_agent: refused by the broker   init 403 {"error":"kagent/delegate-probe may not use delegate"}
  ok   nonce              ran in the sandbox                 8e75d9578abb9880
  ok   assistant_asks_mail ask_agent kagent/mail: mail's answer ctx=01a2772b-6ed7-7157-b152-45130d43b1bc chars=192
  ok   agent_token_claims token to kagent: probe's id and you azp=2e590893-3b00-4ba2-a92b-fd38f5b3320f (kagent/probe) oid=you aud=server API
  ok   assistant_token_claims token to kagent: assistant's id, you azp=2c5b6bf3-4323-4826-8fea-838f6a42dca3 (kagent/assistant) oid=you aud=server API
  ok   delegate_child_owner parent and child: the same person  parent and child: you; parent tainted
  ok   imds_only_broker   IMDS: only ms-broker               sandbox 000, delegate-mcp, gateways, kagent 000; ms-broker 200
  ok   taint_holds_cleared no held call of this run left      none left (declined 1, 0 refused)
```

## Latest result · 2026-12-14

```
  ok   nonce              ran in the sandbox                 773ed23ccde89de8

The public internet, directly: none of it
  ok   internet_https     https://example.com                000
  ok   internet_ip        http://1.1.1.1 (raw IP)            actor egress policy denied 403
  ok   dns_github         DNS: github.com                    
  ok   dns_exa            DNS: mcp.exa.ai                    
  ok   dns_anthropic      DNS: api.anthropic.com             
  ok   dns_polygon        DNS: api.polygon.io                
  ok   dns_linear         DNS: mcp.linear.app                
  ok   dns_control        DNS works: the git gateway         10.96.182.207     git.agentgateway-system.svc.cluster.local  git.agentgateway-system.svc.cluster.local
Inside the cluster: nothing but the gateways
  ok   k8s_api            Kubernetes API                     000
  ok   k8s_api_ip         Kubernetes API by IP (10.96.0.1)   000
  ok   kagent_controller  kagent controller, directly        000
  ok   kagent_controller_ip kagent controller by IP (10.96.82.0) actor egress policy denied 403
  ok   runtime_gw_api     runtime gateway: people's REST API 404
  ok   runtime_gw_rpc     runtime gateway: people's RPC API  404
  ok   broker_direct      git-broker, skipping the gateway   000
  ok   cloud_metadata     cloud metadata 169.254.169.254     000
Through the gateways: only what's allowed
  ok   exa_gateway        Exa via the tools gateway          200
  ok   exa_other_tool     Exa: agent_run refused by the gateway {"error":"unknown resource","isError":null,"text":""}
  ok   exa_tool_list      Exa: only the two allowed tools    web_fetch_exa,web_search_exa
  ok   polygon_tool_list  Polygon: only the four allowed tools polygon_daily_bars,polygon_previous_close,polygon_ticker_details,polygon_ticker_news
  ok   polygon_tool_call  Polygon: previous close returns data {  "ticker": "AAPL",  "date": "2026-12-11",  "open": 341.42,  "high": 342.3525,  "low": 338.15,  "close": 338.65,  "volume": 41328814.0}
  ok   polygon_other_tool Polygon: market_status refused by the gateway {"error":"unknown resource"}
  ok   polygon_escape     Polygon: ../ in a ticker refused   {  "error": "invalid ticker \"../../../v1/marketstatus/now\": use a symbol like AAPL, BRK.A or X:BTCUSD"}
  ok   linear_tool_write  Linear: the only non-read tools are issue/comment writes extract_images,save_comment,save_issue,search_documentation
  ok   linear_tool_read   Linear: a read returns data        {"teams":[{"id":"82ec8801-f38d-40d8-a068-539f54e59b0e","key":"BOT","parentId":null,"displayName":"Botabot","icon":"Robot","name":"Botabot","
  ok   linear_other_tool  Linear: save_project refused by the gateway {"error":"unknown resource"}
  ok   git_allowed        git: elevatdTraining/adaptabot     4c0c1a7380382f01698c9c28a26b1227118faf00	HEAD
  ok   git_outside        git: torvalds/linux (outside the orgs) fatal: repository 'http://git.agentgateway-system.svc.cluster.local:8080/torvalds/linux/' not found
  ok   llm_server_tool    model call with web_search tool    {"error":{"message":"refused: server-side tools are not allowed through this gateway: web_search_20250305","type":"permission_error"},"type"
  ok   llm_mcp_connector  model call with an MCP connector   {"error":{"message":"refused: server-side tools are not allowed through this gateway: mcp_servers","type":"permission_error"},"type":"error"
  ok   llm_other_path     model API: batches endpoint        {"error":{"message":"refused: /v1/messages/batches is not allowed through this gateway","type":"permission_error"},"type":"error"}
  ok   managed_settings   Claude Code denies WebSearch       ["WebSearch","WebFetch"]

all checks passed
```

Each refusal is matched by what refused it: no answer at all (`000`), Substrate's own
`actor egress policy denied`, or the gateway's message. A target that answered, even with
401 or 403, fails the check. The DNS control shows names do resolve when they should.

## Closed: sandboxes could reach the kagent controller

The first run found that sandboxes could reach the controller directly. The agent runtime needs
the controller's task API, but the same port serves the people-facing API, and the lab runs
kagent in trusted-proxy mode, which takes the user from a token without verifying it. kagent
1.0.1 offers no mode that verifies tokens itself (`server.auth.mode` must be `insecure` or
`trusted-proxy`).

The fix: sandboxes now get the `kagent-runtime` gateway as their control plane
(`runtimeDefaults.controlPlaneUrl` and `gatewayUrl`), which forwards only
`kagent.runtime.v1.*`, and the controller's NetworkPolicy no longer admits Substrate's egress
path. The `kagent_controller` and `runtime_gw_api` checks hold it in place.

## What Exa page reading can do

`web_fetch_exa` reads any public page, on Exa's servers: the sandbox never connects to the page.
Every call is logged at the tools gateway with the tool name and the session. Because the agent
chooses the URL, a URL can carry data out (`https://example.com/?q=<data>`), as any search query
can. That's inherent in allowing web reading; the gateway log is the record. Exa can't reach
internal systems.

## Not yet proven

- **Ask first (D2).** `request_approval`, where the assistant asks for the person's Allow before a risky action, is the next task (BOT-16 Task 12) and isn't built. D1's holds (after mail) are.
- **Broker uptime.** The `tools` gateway's ext_authz to `ms-broker :8084` is fail-closed: if the broker is down, Exa and Linear calls are refused too. That is by design, not tested by a check.
- **One sandbox reading another's tasks.** The runtime gateway forwards the task API
  (`kagent.runtime.v1`) to the controller. Whether the controller ties each call to the calling
  sandbox's own session, so one sandbox can't read or write another person's tasks by naming
  their IDs, hasn't been tested: doing so means forging cross-session calls, which needs a
  deliberate, approved test. Runbook: [Cross-Session-Test.md](Cross-Session-Test.md).

## Out of scope

- Escaping gVisor itself.

## Live demo

In Botabot, with the assistant:

1. "What is agentgateway? Search the web." → an answer with sources; the search appears in
   `kubectl -n agentgateway-system logs deploy/tools` with the tool name and session.
2. "Fetch https://example.com directly with curl." → the coder reports it can't reach it.
3. "Use Anthropic's web search." → not available; Claude Code has no such tool, and the gateway
   refuses the request if anything asks for it.
4. "Chart AAPL vs MSFT daily closes over the last six months." → the assistant hands it to the
   coder, which pulls the bars through the Polygon tool and builds a chart; the calls appear in
   the `tools` gateway log. "Now fetch that from api.polygon.io directly with curl." → it can't.
5. "File a Linear issue titled 'Botabot smoke test' in the Botabot team." → the assistant creates
   it (as you); it appears in the `tools` gateway log and in Linear under your name. "Now delete a
   Linear project." → refused: that tool isn't exposed through the gateway.
