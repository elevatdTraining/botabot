# kagent's Claude Code runtime for embers (lab/cluster/claude-ember.yaml; today Navi, rendered by
# lab/embers/ember.py): no built-in tools at all, only the ember tools. Built exactly like
# lab/harness-noshell/ (the mail agent's), with its own allow list, so neither agent can use the
# other's tools. managed-settings.json (the top settings tier; kagent passes its own as
# --settings, which rank below) differs from the mail harness's in two lines only:
#
# - Allow rules: Navi's five tools by exact name (mcp__ember__navi_read_request,
#   navi_free_busy, navi_hold, navi_draft_reply, navi_ask_sponsor; the server is the
#   RemoteMCPServer `ember`, ember.py's SERVER). Everything else is refused without asking
#   (dontAsk, bypass off, allowManagedPermissionRulesOnly).
# - MCP servers: only `ember` and kagent's own `kagent_hitl` (allowManagedMcpServersOnly).
#
# The built-in deny list is the mail harness's, line for line (lab/embers/test_ember.py checks
# it, and the allow list against ember.py's TOOLS): no shell, no file tools, no subagents, skills,
# the web, schedules or AskUserQuestion. Hooks: none run. MCP_TOOL_TIMEOUT 330 s.
#
# Pinned to the digest kagent 1.0.1 uses for its `claude` harness, like lab/harness-noshell/;
# rebuild all the harnesses when that changes, and re-check the deny list.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
COPY managed-settings.json /etc/claude-code/managed-settings.json
ENV MCP_TOOL_TIMEOUT=330000
USER 65532:65532
