# Managed runtime (parked)

Where people publish what the coding agent builds for them: dashboards, small tools, visuals.
Modeled on [Microsoft Copilot Managed Runtime](https://learn.microsoft.com/en-us/copilot/managed-runtime/?view=o365-worldwide).
🔜 Not started. These are the decisions made so far, so the work can pick up from here.

## Why

People who aren't developers ask the assistant for analytics over spreadsheets, databases and
internal systems. In the default **Have it done** mode the assistant hands the work to the coding
agent, which builds a dashboard. The dashboard needs somewhere to live, to be shared, and to stay
current, without anyone running a server.

## Decided

| Question | Decision |
|---|---|
| Live data or snapshots? | **Both.** A dashboard queries live; a scheduled run can also save a snapshot and email it. |
| Whose permissions does live data use? | **The viewer's.** No one sees data through a dashboard they couldn't see already. |
| Who uses it? | About half build tools for themselves, half build for their team or organization, so sharing is first-class. |
| Data sources first | Snowflake, SQL Server, and internal APIs that accept OIDC and SPIRE identities. |
| Scheduling and email | kagent scheduled runs (already in Botabot), not the runtime. |

## How Microsoft's runtime does it (what we'd copy)

- **An app** is a TypeScript single-page app in a git repo. Publishing is an explicit deploy of
  a commit, so you can roll back.
- **The app holds no credentials.** It runs in a sandboxed iframe with a strict CSP; every data
  call goes through the host to a *connector*, and only the actions approved for that app pass.
- **Per-viewer connections by default**: data comes back under the viewer's own permissions.
  A maker can opt into a shared connection, limited to the app's configured actions.
- **Entra sign-in**; private to its owners until shared with people, groups or the organization.
- **Admin controls**: inventory, blocking an app, connector and action policies, CSP allowances.

## Sketch for ours

- The coding agent builds the app in a repo, pushing through the git broker as the person.
- Publishing deploys a commit to the runtime; the runtime serves it behind Entra sign-in.
- Live data calls go through **agentgateway as the data proxy**: one route per data source,
  only the app's approved queries, the viewer's identity exchanged for a data credential at the
  gateway. The same pattern as the git and model routes today.
- A snapshot is a saved result of the same approved queries, refreshed by a scheduled run.

## Open

- Viewer identity per source: Snowflake (external OAuth with Entra), SQL Server (Entra auth),
  internal APIs (OIDC token exchange or SPIRE SVIDs from the gateway).
- How an app declares its queries, and who approves new ones.
- Sharing model: people, groups, organization; guests.
