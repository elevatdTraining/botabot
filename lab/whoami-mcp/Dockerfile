# whoami-mcp (lab/cluster/whoami-mcp.yaml): python:3.13-alpine plus grpcurl. The server itself is
# the ConfigMap in that manifest, mounted at /app; this image only carries the runtime.
# Build context is this directory:
#   docker build -f lab/whoami-mcp/Dockerfile -t botabot/whoami-mcp:0.2 lab/whoami-mcp
# Both bases are pinned by digest (multi-arch index digests, 2026-12-21).
FROM fullstorydev/grpcurl:v1.9.3-alpine@sha256:4614424ed58e9b9837c48b6b8eadb9ef40491d5af3499bcc8b378e9c64a9e4a9 AS grpcurl
FROM python:3.13-alpine@sha256:2dafa4c95926379dcc636436837cce19e084c7c42cf65f141e011529febca06e
COPY --from=grpcurl /bin/grpcurl /usr/local/bin/grpcurl
