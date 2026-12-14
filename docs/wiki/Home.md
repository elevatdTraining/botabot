# Botabot

A desktop client for many agent sessions. The agents run in Kubernetes under kagent; the desktop
app holds no model keys and runs no agent code.

```mermaid
flowchart LR
    user([Person]) --> app[Botabot app]
    app -- "A2A 1.0" --> gw[agentgateway<br/>kagent route]
    gw --> kc[kagent controller]
    kc --> sb[[Agent sandbox<br/>gVisor]]
    sb -- "model calls" --> llm[agentgateway<br/>llm route]
    llm -- "short-lived token" --> anthropic[(Anthropic API)]
    sb -- "tool calls +<br/>agent identity" --> tools[MCP tools]
    tools -. "who is this?" .-> kc
```

| Page | What it covers |
|---|---|
| [Architecture](Architecture) | The whole system on one page: app, gateways, agents, sandboxes, connectors ([PDF](Architecture.pdf)) |
| [Prompt flow](Prompt-Flow) | What happens between pressing Enter and seeing the reply |
| [Inference](Inference) | How agents reach the model with no API key |
| [Agent identity](Agent-Identity) | How tools know which agent is calling; Entra Agent ID next |
| [Agent config](Agent-Config) | An annotated agent with model, tools, identity and egress |
| [Isolation](Isolation) | What agents can reach, the layers that enforce it, and `lab/isolation.sh` |
| [Mail architecture](Mail-Architecture) | Planned: reading mail over Graph, read-only, with OBO at the gateway ([PDF](Mail-Architecture.pdf)) |
| [Managed runtime](Managed-Runtime) | Parked: where built dashboards get published, and the decisions so far |

**Status key used on these pages:** ✅ running in the lab · 🔜 planned
