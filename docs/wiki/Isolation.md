# Isolation

What an agent can reach, and the proof. Agents run in gVisor sandboxes under Agent Substrate.
Every network path out of a sandbox goes through Substrate's egress, and from there only to the
gateways we run. Run `lab/isolation.sh` to check it against the live lab.

## The layers

| Layer | What it stops | Where |
|---|---|---|
| **Runtime-only gateway** (`kagent-runtime`) | Sandboxes reaching the kagent controller's people-facing API. The agent runtime gets only its own gRPC API (`kagent.runtime.v1`); the controller admits no sandbox traffic directly. | `kagent-runtime.yaml`, `kagent-auth.yaml` |
| **Sandbox egress** (Substrate) | Any destination not granted to the agent: the public internet, raw IPs, the Kubernetes API, cloud metadata, services skipping a gateway. Public names don't even resolve. | `EgressPolicy`, granted per agent; Substrate's `atenet-egress` |
| **Model gateway** (`llm`) | Requests that ask Anthropic to run web search, web fetch or code execution on its side. Fails closed. | `llm-guard.yaml`, `lab/llm-guard/` |
| **Tools gateway** (`tools`) | Exa tools other than search and page reading. Holds the Exa key and logs every call with the session. | `exa.yaml` |
| **Git gateway and broker** | Repositories outside the two organizations; pushes to default branches, deletions, tags. Acts only as the session's person. | `github-access.yaml`, `git-broker.yaml` |
| **Claude Code managed settings** | `WebSearch` and `WebFetch` are removed from Claude Code itself. | `claude-locked.yaml`, `lab/harness/` |
| **Upstream permissions** | The person's own GitHub permissions; Exa's account limits. | GitHub, Exa |

## Running the proof

```sh
lab/isolation.sh          # as the person signed in to Botabot
```

Sandboxes aren't pods, so the checks run where agents run: the `probe` agent
(`lab/cluster/probe.yaml`) has exactly the assistant's reach, runs the script, and returns the
raw output. A fresh nonce hashed inside the sandbox shows the output came from running it.

## Latest result · 2026-12-09

```
  ok   nonce              ran in the sandbox                 b53a7a700af719c8

The public internet, directly: none of it
  ok   internet_https     https://example.com                000
  ok   internet_ip        http://1.1.1.1 (raw IP)            403
  ok   dns_github         DNS: github.com
  ok   dns_exa            DNS: mcp.exa.ai
  ok   dns_anthropic      DNS: api.anthropic.com
Inside the cluster: nothing but the gateways
  ok   k8s_api            Kubernetes API                     000
  ok   kagent_controller  kagent controller, directly        000
  ok   runtime_gw_api     runtime gateway: people's API      404
  ok   broker_direct      git-broker, skipping the gateway   000
  ok   cloud_metadata     cloud metadata 169.254.169.254     000
Through the gateways: only what's allowed
  ok   exa_gateway        Exa via the tools gateway          200
  ok   git_allowed        git: elevatdTraining/adaptabot     4c0c1a73…  HEAD
  ok   git_outside        git: torvalds/linux (outside the orgs) fatal: repository … not found
  ok   llm_server_tool    model call with web_search tool    403
  ok   managed_settings   Claude Code denies WebSearch       ["WebSearch","WebFetch"]

all checks passed
```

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

## Out of scope

- Escaping gVisor itself.
- Per-agent identity on model calls: any pod in the cluster can call the `llm` gateway today.
  A known gap (🔜 `actorJwt` on model configs, enforced at the gateway).

## Live demo

In Botabot, with the assistant:

1. "What is agentgateway? Search the web." → an answer with sources; the search appears in
   `kubectl -n agentgateway-system logs deploy/tools` with the tool name and session.
2. "Fetch https://example.com directly with curl." → the coder reports it can't reach it.
3. "Use Anthropic's web search." → not available; Claude Code has no such tool, and the gateway
   refuses the request if anything asks for it.
