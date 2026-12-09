# kagent's Claude Code runtime, locked down for Botabot (lab/cluster/claude-locked.yaml):
#
# - Claude Code managed settings deny WebSearch and WebFetch. Managed settings are the top tier:
#   nothing in a session can override them, so web search can only happen through the Exa tools
#   the gateway provides, never on Anthropic's side.
# - Python (with pandas), curl and jq, which the stock image lacks: the people this serves do
#   analytics, and the isolation proof (lab/isolation.sh) uses curl.
#
# Pinned to the digest kagent 1.0.1 uses for its `claude` harness; rebuild when that changes.
FROM ghcr.io/kagent-dev/kagent/claude-harness@sha256:111d28bc8552469b028d91ecd2352c9d44811aba07be12b1e6868db7948f904e
USER root
RUN apk add --no-cache python3 py3-pandas curl jq
COPY managed-settings.json /etc/claude-code/managed-settings.json
USER 65532:65532
