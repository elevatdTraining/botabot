# Isolation

What an agent can reach, and the proof. Agents run in gVisor sandboxes under Agent Substrate.
Every network path out of a sandbox goes through Substrate's egress, and from there only to the
gateways we run. Run `lab/isolation.sh` to check it against the live lab.

## The layers

| Layer | What it stops | Where |
|---|---|---|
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
  ok   nonce              ran in the sandbox                 fa10eb7e17576f89

The public internet, directly: none of it
  ok   internet_https     https://example.com                000
  ok   internet_ip        http://1.1.1.1 (raw IP)            403
  ok   dns_github         DNS: github.com
  ok   dns_exa            DNS: mcp.exa.ai
  ok   dns_anthropic      DNS: api.anthropic.com
Inside the cluster: nothing but the gateways
  ok   k8s_api            Kubernetes API                     000
  FAIL kagent_controller  kagent controller                  exit=0 200
  ok   broker_direct      git-broker, skipping the gateway   000
  ok   cloud_metadata     cloud metadata 169.254.169.254     000
Through the gateways: only what's allowed
  ok   exa_gateway        Exa via the tools gateway          200
  ok   git_allowed        git: elevatdTraining/adaptabot     4c0c1a73…  HEAD
  ok   git_outside        git: torvalds/linux (outside the orgs) fatal: repository … not found
  ok   llm_server_tool    model call with web_search tool    403
  ok   managed_settings   Claude Code denies WebSearch       ["WebSearch","WebFetch"]

1 check(s) failed
```

## Open: sandboxes can reach the kagent controller

The agent runtime inside each sandbox talks to the kagent controller's task API
(`kagent.runtime.v1.TaskStoreService`, over gRPC), so Substrate grants every sandbox the
controller's address. That same address also serves the controller's people-facing API, and the
lab runs kagent in **trusted-proxy mode**, which takes the user from a token without verifying
it (`kagent-auth.yaml`). Until this is closed, a sandbox could in principle present a made-up
token to the controller. The direct test of that was not run.

The controller's Kubernetes NetworkPolicy doesn't help here: sandbox traffic arrives through
Substrate's egress, which has to be allowed for the runtime to work.

Ways to close it, to be decided:
- kagent verifies tokens itself instead of trusting the proxy;
- the controller serves the runtime API and the people-facing API on separate ports, and
  sandboxes are granted only the runtime port;
- Substrate's egress allows only the runtime API's paths to the controller.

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
