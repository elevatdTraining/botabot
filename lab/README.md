# Botabot lab: kagent 1.0 on an Azure VM, behind agentgateway and Entra ID

The lab runs Botabot's agents on a single Azure VM: kind with kagent 1.0.1, Agent Substrate
(gVisor sandboxes) and agentgateway v1.8.1. People sign in with Microsoft Entra ID, and every
path out of a sandbox goes through a gateway we run.

```
Botabot ──(Entra sign-in)──► botabot-lab:8083 ── kagent gateway (token, role) ──► kagent controller
                                                                                     │
        agent sandbox (gVisor) ◄────────────────────────────────────────────────────┘
           └─► Substrate egress ─► llm / tools / git gateways ─► Anthropic, Exa, Polygon, Linear, GitHub
```

| Piece | Version | Notes |
| --- | --- | --- |
| VM | Azure `Standard_D8as_v7`, Ubuntu 24.04 | `lab/vm.sh`. Stops itself at 04:00 UTC. |
| kind node | Kubernetes 1.37.0 | |
| kagent | 1.0.1 | trusted-proxy mode: the user comes from the gateway-checked token |
| agentgateway | v1.8.1 | `llm`, `kagent`, `kagent-runtime`, `tools`, `git`, `anthropic-wif` |
| Entra | Free tenant + Agent ID | Entra **Agent ID**: blueprint `botabot-lab-agents`, one agent identity per kagent agent (assistant, mail, probe, delegate-probe, mail-probe), credential = the VM's managed identity `botabot-lab-broker` (no secret). `botabot-lab-link` is the app for the one-time "Connect Microsoft 365" sign-in. See `docs/wiki/Agent-Identity.md`. |
| Tailscale | operator chart 1.106.5 | the tailnet itself is code in `infra/tailnet` |

## Where things are

| Path | What |
| --- | --- |
| `lab/vm.sh` | Create, start, stop and destroy the VM; publish it on the tailnet (`tailnet`) |
| `lab/tofu/` | The Entra side: server API and roles, the Botabot app, the Agent ID blueprint and agent identities (`agents.tf`), the link app (`link.tf`), test users → `lab/out/` |
| `lab/kind.yaml`, `lab/cluster/install/` | The kind cluster and the base install: Agent Substrate and kagent (helm) |
| `lab/cluster/` | Everything applied on top, with its own README (read it in order) |
| `lab/isolation.sh` | The isolation proof, run inside a live sandbox, including delegation and confirmations (`MAIL_REQUIRE_LINK=1` once connected). See `docs/wiki/Isolation.md`. |
| `lab/tailscale-operator.sh` | The Tailscale Kubernetes operator |
| `lab/harness/`, `lab/harness-noshell/`, `lab/harness-assistant/`, `lab/llm-guard/`, `lab/git-broker/` | Images the cluster builds: the locked Claude Code runtime, the same with no built-in tools, so no shell or file access (for `mail`), the same allowing the assistant's MCP tools and AskUserQuestion (for `assistant`), the model-request guard, the git broker |
| `connectors/polygon/` | The Polygon MCP server (Rust) |
| `connectors/ms-broker/`, `connectors/mail/`, `connectors/delegate/` | The Microsoft 365 broker (Agent ID exchange, link, taint, confirmations), the mail connector, and `delegate-mcp` (`ask_agent`) (Rust) |
| `infra/tailnet/` | Tailnet policy, tags, OAuth clients and Services (OpenTofu) |

Generated files go in `lab/out/` (git-ignored; secrets are mode 0600).

## Day to day

Run inside the repo's dev shell (direnv loads it), after `az login`.

```sh
lab/vm.sh start              # morning: the VM stopped itself overnight
lab/vm.sh tailnet            # once per VM start: kagent on botabot-lab:8083, agentgateway UI
lab/isolation.sh             # check nothing has opened up
lab/vm.sh stop               # done for the day (deallocates: compute isn't billed)
```

In Botabot: sign in with Entra ID, add a **kagent** session pointing at `http://botabot-lab:8083`,
and pick an agent (`kagent/assistant`, `kagent/coder`, `kagent/k8s-helper`, `kagent/mail`). Mail needs a one-time "Connect Microsoft 365" in the app (Settings).

Over ssh: `ssh botabot@botabot-lab kubectl ...`. Your local kubectl context is not the lab.

## Building it from scratch

1. `lab/vm.sh create`: resource group, VM, auto-shutdown, Docker (with buildx), kind, kubectl, helm.
2. `cd lab/tofu && tofu init && tofu apply`: the Entra objects, written to `lab/out/lab.json`.
3. On the VM, copy `lab/kind.yaml` and `lab/cluster/install/`, then
   `kind create cluster --config kind.yaml` and `sh install/install.sh` (Agent Substrate 1.0.0,
   kagent 1.0.1). Set `RUSTFS_ACCESS_KEY` and `RUSTFS_SECRET_KEY` to the Substrate chart's
   `rustfs.accessKey` and `rustfs.secretKey` defaults (`helm show values
   oci://ghcr.io/kagent-dev/substrate/helm/substrate --version 1.0.0`). The install was exported
   from `kagent install` and is untested from a blank VM.
4. `lab/cluster/README.md`, top to bottom.
5. `infra/tailnet` (`tofu apply`), then `lab/tailscale-operator.sh` and `lab/vm.sh tailnet`.
6. `lab/isolation.sh` must pass.

## Teardown

```sh
lab/vm.sh destroy               # deletes the resource group: VM, disk, cluster
cd lab/tofu && tofu destroy     # deletes the Entra objects
```

The tailnet stack (`infra/tailnet`) is separate on purpose: tearing down the lab never touches
the rest of your tailnet. Remove the lab's pieces from it by hand if you're done for good.
