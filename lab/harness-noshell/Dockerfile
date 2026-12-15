# kagent's Claude Code runtime with no built-in tools at all, for agents that only need their MCP
# tools (lab/cluster/claude-noshell.yaml; today the `mail` agent). Its managed settings
# (managed-settings.json, the top settings tier; kagent passes its own as --settings, which rank
# below):
#
# - Default deny: defaultMode dontAsk refuses, without asking, every tool call no allow rule
#   covers, and bypass mode is off (kagent starts Claude Code with --dangerously-skip-permissions;
#   with bypass disabled it runs in dontAsk). The only allow rules are the three mail tools, and
#   allowManagedPermissionRulesOnly drops allow rules from every other source (kagent's
#   --settings, --allowedTools). So a tool a later Claude Code adds can't be used even if nothing
#   below names it.
# - The tool list: every built-in tool Claude Code 2.1.285 (this image) has, or may enable with an
#   env var or feature, is denied by name, which also takes it out of the list the model sees:
#   shells (Bash, BashOutput, KillShell, KillBash, Monitor, PowerShell, REPL), file tools (Read,
#   Glob, Grep, LSP, Write, Edit, MultiEdit, NotebookEdit), subagents, teams, tasks and skills,
#   worktrees, the web, schedules and notifications (0.3 adds ReadMcpResourceDirTool, which the
#   assistant's harness found offered). Checked by lab/isolation.sh (mail_no_shell):
#   the tools a live mail session offers the model must be its mail tools and nothing else.
#   (A wildcard deny can't be used: "*" also removes MCP tools, and deny wins over allow.)
# - MCP servers: only `mail` and kagent's own `kagent_hitl` (allowManagedMcpServersOnly,
#   allowedMcpServers); any other server is blocked.
# - Hooks: none run (disableAllHooks, allowManagedHooksOnly), including kagent's HTTP hooks.
# - MCP tool calls may run 330 s (MCP_TOOL_TIMEOUT, in the env here and the image's), as in
#   claude-locked (lab/harness/).
#
# Nothing is added to the stock image: no Python, curl or jq (claude-locked adds them for
# analytics and the isolation probes). The stock image still has busybox (sh, nc, wget), git,
# nsenter and rg; none of them is reachable without a tool that runs a command.
#
# Pinned to the digest kagent 1.0.1 uses for its `claude` harness, like lab/harness/; rebuild both
# when that changes, and re-check the deny list against the new Claude Code's tools.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
COPY managed-settings.json /etc/claude-code/managed-settings.json
ENV MCP_TOOL_TIMEOUT=330000
USER 65532:65532
