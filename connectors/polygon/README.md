# polygon-mcp

A small MCP server exposing five read-only [Polygon.io](https://polygon.io) market-data tools over
StreamableHTTP at `0.0.0.0:8080/mcp`. It holds `POLYGON_API_KEY` from its pod env and sends it to
Polygon as an `Authorization: Bearer` header; nothing in an agent sandbox ever sees the key. In the
lab, agents reach it only through the `tools` agentgateway, which allows four of the five tools
(`polygon_market_status` is withheld there, to prove the gateway refuses a tool the server offers).
See `lab/cluster/polygon.yaml`.

- `src/lib.rs`: the pure core. Builds Polygon requests and shapes responses; no network.
- `src/face.rs`, `src/main.rs`: the rmcp StreamableHTTP face, the Polygon HTTP call and shutdown.
- `parity/`: a harness that drives a server image against a stub Polygon and prints normalized
  JSON. `parity/python.json` is the golden captured from the original Python server; the Rust image
  must diff clean against it.

Environment: `POLYGON_API_KEY` (trimmed; empty means every call returns Polygon's 401 as an error),
`POLYGON_BASE_URL` (default `https://api.polygon.io`), `RUST_LOG` (default `info`).

## Test

    cargo test -p polygon-mcp

Parity against the Python goldens (on a host with Docker, from the repo root):

    connectors/polygon/parity/run.sh botabot/polygon-mcp:0.3 > rust.json
    diff <(jq -S . connectors/polygon/parity/python.json) <(jq -S . rust.json)

## Build and load (on the lab VM)

The build context is the repo root, because the crate is a workspace member;
`Dockerfile.dockerignore` limits it to the files the build needs.

    docker build -f connectors/polygon/Dockerfile -t botabot/polygon-mcp:0.3 . && kind load docker-image --name botabot-lab botabot/polygon-mcp:0.3
