# polygon-mcp

A small MCP server exposing five read-only [Polygon.io](https://polygon.io) market-data tools over
StreamableHTTP at `0.0.0.0:8080/mcp`. It holds `POLYGON_API_KEY` from its pod env and sends it to
Polygon as an `Authorization: Bearer` header; nothing in an agent sandbox ever sees the key. In the
lab, agents reach it only through the `tools` agentgateway, which allows four of the five tools
(`polygon_market_status` is withheld there, to prove the gateway refuses a tool the server offers).
See `lab/cluster/polygon.yaml`.

- `src/lib.rs`: the pure core. Builds Polygon requests and shapes responses; no network.
- `src/mcp.rs`, `src/main.rs`: the rmcp tools and startup. The shared parts (the key as a
  `Secret`, the upstream HTTP client policy, the error shape, lenient JSON, the StreamableHTTP
  service and graceful shutdown) are in `connectors/core` (`connector-core`).
- `parity/`: a harness that drives a server image against a stub Polygon and prints normalized
  JSON. `parity/python.json` is the golden captured from the original Python server; the Rust image
  must diff clean against it.

Environment: `POLYGON_API_KEY` (trimmed; missing or blank stops the server at startup),
`POLYGON_BASE_URL` (default `https://api.polygon.io`; an override may be `http`, as the parity stub
is), `RUST_LOG` (default `info`; one line per Polygon call, never the key or the query).

Calls to Polygon follow `connector-core`'s policy: no redirects, connect timeout 5 s, total 15 s,
responses capped at 16 MiB.

## Test

    cargo test -p connector-core -p polygon-mcp

Parity against the Python goldens (on a host with Docker, from the repo root):

    connectors/polygon/parity/run.sh botabot/polygon-mcp:0.3 > rust.json
    diff <(jq -S . connectors/polygon/parity/python.json) <(jq -S . rust.json)

## Build and deploy

CI builds and pushes the image to ECR (`.github/workflows/lab-images.yml`), and
`lab/cluster/pin-images.sh <commit-sha>` pins it by digest in `lab/cluster/polygon.yaml`. The build
context is the repo root, because the crate is a workspace member;
`Dockerfile.dockerignore` limits it to the files the build needs (`connectors/core`,
`connectors/polygon` and the other members' `Cargo.toml`).

    docker build -f connectors/polygon/Dockerfile -t botabot/polygon-mcp:0.3 .
