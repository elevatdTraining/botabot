# kagent's Claude Code runtime with no shell and no file writes, for agents that only need their
# MCP tools (lab/cluster/claude-noshell.yaml; today the `mail` agent):
#
# - Claude Code managed settings deny every built-in tool that runs a command or code, writes a
#   file or reaches the web: Bash, the tools that read, watch or stop a background shell or task
#   (BashOutput, KillShell, KillBash, TaskOutput, TaskStop, Monitor), PowerShell, REPL, Workflow,
#   Write, Edit, MultiEdit, NotebookEdit, WebSearch, WebFetch. Every name is one Claude Code
#   2.1.285 (this image) knows; a deny on Bash doesn't cover the others, so each is listed.
#   Managed settings are the top tier: nothing in a session can override them. What's left is the
#   agent's MCP tools and Claude Code's harmless built-ins (Read, Grep, Glob, TodoWrite and the
#   like); a subagent inherits the same denies.
# - MCP tool calls may run 330 s (MCP_TOOL_TIMEOUT, in the managed settings' env and the image's),
#   as in claude-locked (lab/harness/).
# - Nothing added to the stock image: no Python, curl or jq (claude-locked adds them for analytics
#   and the isolation probes). Without a shell they'd be unreachable anyway; leaving them out keeps
#   the image smaller and leaves less to use if a deny ever slipped.
#
# Pinned to the digest kagent 1.0.1 uses for its `claude` harness, like lab/harness/; rebuild both
# when that changes.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
COPY managed-settings.json /etc/claude-code/managed-settings.json
ENV MCP_TOOL_TIMEOUT=330000
USER 65532:65532
