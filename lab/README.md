# Botabot lab: kagent 1.0 on anvil-lab (EKS), behind agentgateway and Entra ID

The lab runs Botabot's agents on anvil-lab, the EKS cluster shared with anvil (kube context
`anvil-lab`): kagent 1.0.1, Agent Substrate (gVisor sandboxes) and agentgateway v1.8.1, installed by
anvil. People sign in with Microsoft Entra ID, and every path out of a sandbox goes through a
gateway we run. Until 2026-12-22 it ran on a kind cluster on an Azure VM; that path is retired
(the VM is deallocated, and its scripts are gone from the repo: see git history before Task 9 of
`docs/superpowers/plans/2026-12-22-lab-on-eks.md` if you ever need them).

```
Botabot ──(Entra sign-in)──► botabot.<tailnet>.ts.net ── kagent gateway (token, role) ──► kagent controller
                                                                                     │
        agent sandbox (gVisor) ◄────────────────────────────────────────────────────┘
           └─► Substrate egress ─► llm / tools / git gateways ─► Anthropic, Exa, Polygon, Linear, GitHub
```

| Piece | Version | Notes |
| --- | --- | --- |
| Cluster | EKS `anvil-lab` (us-east-2) | anvil's; Botabot applies `lab/cluster/` on top. |
| kagent | 1.0.1 | trusted-proxy mode: the user comes from the gateway-checked token |
| agentgateway | v1.8.1 | `llm`, `kagent`, `kagent-runtime`, `tools`, `git`, `anthropic-wif` |
| Entra | Free tenant + Agent ID | Entra **Agent ID**: blueprint `botabot-lab-agents`, one agent identity per kagent agent (assistant, mail, probe, delegate-probe, mail-probe), credential = ms-broker's SPIRE JWT-SVID (`spiffe://lab.anvilruntime.com/ns/mail/sa/ms-broker`, issuer `https://oidc.lab.anvilruntime.com`), federated: no secret. `botabot-lab-link` is the app for the one-time "Connect Microsoft 365" sign-in. See `docs/wiki/Agent-Identity.md`. |
| Tailscale | anvil's operator, chart 1.106.6 | Botabot's entry point is the Ingress `botabot` (`lab/cluster/tailnet.yaml`); the tailnet itself is code in `infra/tailnet` |

## Where things are

| Path | What |
| --- | --- |
| `lab/tofu/` | The Entra side: server API and roles, the Botabot app, the Agent ID blueprint and agent identities (`agents.tf`), the link app (`link.tf`), test users → `lab/out/` |
| `lab/cluster/install/values/` | The kagent and Agent Substrate helm values anvil installs with (`install.sh` there is the old kind install, kept for reference) |
| `lab/cluster/` | Everything applied on top, with its own README ("Apply order on anvil-lab") |
| `lab/attic/` | Attic, Forge's Nix cache, and `push.sh` (an in-cluster Job that builds and pushes the starter's closure) |
| `lab/isolation.sh` | The isolation proof, run inside a live sandbox, including delegation and confirmations (`MAIL_REQUIRE_LINK=1` once connected). See `docs/wiki/Isolation.md`. |
| `lab/harness/`, `lab/harness-noshell/`, `lab/harness-assistant/`, `lab/llm-guard/`, `lab/git-broker/` | Images the cluster builds: the locked Claude Code runtime, the same with no built-in tools, so no shell or file access (for `mail`), the same allowing the assistant's MCP tools and AskUserQuestion (for `assistant`), the model-request guard, the git broker |
| `connectors/polygon/` | The Polygon MCP server (Rust) |
| `connectors/ms-broker/`, `connectors/mail/`, `connectors/delegate/` | The Microsoft 365 broker (Agent ID exchange, link, taint, confirmations), the mail connector, and `delegate-mcp` (`ask_agent`) (Rust) |
| `infra/tailnet/` | Tailnet policy, tags, OAuth clients and Services (OpenTofu) |

Generated files go in `lab/out/` (git-ignored; secrets are mode 0600).

## Day to day

Run inside the repo's dev shell (direnv loads it). The cluster is always on; there is nothing to
start or publish each day.

```sh
kubectl --context anvil-lab -n kagent get agents     # is everything Ready
lab/attic/push.sh lab/forge/ts-starter               # after changing the starter's flake
```

In Botabot: sign in with Entra ID, add a **kagent** session pointing at
`https://botabot.snowy-geological.ts.net` (the Tailscale Ingress, `lab/cluster/tailnet.yaml`),
and pick an agent (`kagent/assistant`, `kagent/forge`, `kagent/k8s-helper`, `kagent/mail`). Mail needs a one-time "Connect Microsoft 365" in the app (Settings).

`kubectl --context anvil-lab ...` (over the tailnet, through anvil's API server proxy). The checks
(`lab/isolation.sh`, `lab/egress-check.sh` and the gateway checks) run from your Mac against that
context.

## Building it from scratch

1. The cluster: anvil's `infra/eks` (EKS, SPIRE, Agent Substrate 1.0.0 and kagent 1.0.1 with this
   repo's `lab/cluster/install/values/`, agentgateway v1.8.1, the Tailscale operator).
2. `cd lab/tofu && tofu init && tofu apply`: the Entra objects, written to `lab/out/lab.json`.
3. `lab/cluster/eks-values.sh` (writes `lab/out/eks.json`), then `lab/cluster/README.md`'s "Apply
   order on anvil-lab", top to bottom.
4. `infra/tailnet` (`tofu apply`): the tailnet policy that keeps `tag:botabot-lab` owner-only.
5. `lab/isolation.sh` must pass.

## Teardown

```sh
kubectl --context anvil-lab delete -f lab/cluster/tailnet.yaml   # off the tailnet first
cd lab/tofu && tofu destroy     # deletes the Entra objects
```

The retired Azure VM is deleted by hand, once: `az group delete -n botabot-lab-rg` (the VM, its
disk and network). `lab/tofu` no longer manages anything in it.

The tailnet stack (`infra/tailnet`) is separate on purpose: tearing down the lab never touches
the rest of your tailnet. Remove the lab's pieces from it by hand if you're done for good.
