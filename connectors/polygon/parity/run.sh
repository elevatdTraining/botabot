#!/usr/bin/env bash
# run.sh <image>: run one Polygon MCP server image against the stub Polygon and print probe.sh's
# normalized JSON. Everything it starts is removed on exit.
set -euo pipefail
image=$1
dir=$(cd "$(dirname "$0")" && pwd)
net=polygon-parity
cleanup() { docker rm -f polygon-parity-server stub >/dev/null 2>&1 || true; docker network rm "$net" >/dev/null 2>&1 || true; }
trap cleanup EXIT
cleanup
docker network create "$net" >/dev/null
docker run -d --name stub --network "$net" -v "$dir:/p:ro" python:3.12-slim python /p/stub_polygon.py >/dev/null
docker run -d --name polygon-parity-server --network "$net" --read-only --tmpfs /tmp --user 65532 \
  -e POLYGON_BASE_URL=http://stub:9000 -e POLYGON_API_KEY=$'parity-key\n' \
  -p 127.0.0.1:18080:8080 "$image" >/dev/null
for _ in $(seq 1 60); do
  curl -s -o /dev/null -m 1 http://127.0.0.1:18080/ && break
  sleep 0.5
done
# The stub has to be up too before the first tool call.
for _ in $(seq 1 60); do
  docker exec stub python -c 'import socket; socket.create_connection(("127.0.0.1", 9000), 1)' 2>/dev/null && break
  sleep 0.5
done
"$dir/probe.sh" http://127.0.0.1:18080/mcp
