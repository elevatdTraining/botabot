# kagent's Claude Code runtime, locked down for Botabot (lab/cluster/claude-locked.yaml):
#
# - Claude Code managed settings deny WebSearch and WebFetch. Managed settings are the top tier:
#   a deny there can't be lifted by any other settings source (kagent's own --settings included),
#   so web search can only happen through the Exa tools the gateway provides, never on
#   Anthropic's side.
# - MCP tool calls may run 330 s (MCP_TOOL_TIMEOUT, in the managed settings' env and the image's):
#   Claude Code otherwise drops a tool call at 60 s, and ask_agent waits up to 300 s for a
#   delegate's turn (DELEGATE_TIMEOUT_SECS, delegate.yaml).
# - Python (with pandas), curl and jq, which the stock image lacks: the people this serves do
#   analytics, and the isolation proof (lab/isolation.sh) uses curl.
#
# Pinned to the digest kagent 1.0.1 uses for its `claude` harness; rebuild when that changes.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
RUN apk add --no-cache python3 py3-pandas curl jq
COPY managed-settings.json /etc/claude-code/managed-settings.json
ENV MCP_TOOL_TIMEOUT=330000
USER 65532:65532
