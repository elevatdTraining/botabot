# kagent's Claude Code runtime for the everyday assistant (lab/cluster/claude-assistant.yaml): no
# shell and no other built-in tool, only its MCP tools and AskUserQuestion. Built like
# lab/harness-noshell/ (the mail agent's), with three differences, all in managed-settings.json
# (the top settings tier; kagent passes its own as --settings, which rank below):
#
# - Allow rules: the assistant's own MCP tools by exact name (Exa's two, Polygon's four, charts'
#   show_chart, Linear's ten (three writes, seven reads), delegate's ask_agent and
#   request_approval) and AskUserQuestion, so it can ask the person
#   (the app shows a question card). Everything else is refused without asking: defaultMode
#   dontAsk, bypass off (kagent starts Claude Code with --dangerously-skip-permissions; with bypass
#   disabled it runs in dontAsk), and allowManagedPermissionRulesOnly drops allow rules from every
#   other source.
# - The tool list: the same built-in deny list as the mail harness, minus AskUserQuestion. Checked
#   live by lab/isolation.sh (assistant_no_shell): the tools a live assistant session offers the
#   model must be these and nothing else (but the other Linear Get*/List* reads the gateway
#   exposes: kagent's Claude harness offers a server's whole list, and the allow rules refuse
#   those calls). 0.2 adds ReadMcpResourceDirTool, which the first live check caught being offered
#   (Linear's server has resources). 0.3 adds charts' show_chart and the charts server. Since
#   2026-12-22 the Linear allow rules use Linear's PascalCase names (CreateIssue, ListTeams, ...).
# - Hooks stay on, because AskUserQuestion needs them: kagent parks the question with its HTTP
#   PreToolUse hook ("defer") and resumes it with the person's answer
#   (go/harness/claude/internal/driver/approval.go). Those hooks come from kagent's --settings file
#   with a random 127.0.0.1 port and a per-start bearer, so they can't be written here, and
#   allowManagedHooksOnly would drop them (it keeps only managed hooks). Instead HTTP hooks may only
#   target loopback (allowedHttpHookUrls), with no environment variables interpolated into their
#   headers (httpHookAllowedEnvVars). kagent passes --setting-sources "" (no user, project or local
#   settings files), and nothing in the session can write a file, so kagent's are the only hooks.
# - MCP servers: exa, polygon, charts, linear, delegate and kagent's own kagent_hitl only.
#
# MCP tool calls may run 330 s (MCP_TOOL_TIMEOUT), as in claude-locked: ask_agent waits up to
# 300 s for the coder. Nothing is added to the stock image (no Python, curl or jq). Pinned to the
# digest kagent 1.0.1 uses for its `claude` harness, like lab/harness/ and lab/harness-noshell/;
# rebuild all three when that changes, and re-check the deny list against the new Claude Code.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
COPY managed-settings.json /etc/claude-code/managed-settings.json
ENV MCP_TOOL_TIMEOUT=330000
USER 65532:65532
