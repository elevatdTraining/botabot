# syntax=docker/dockerfile:1
# Two images from one build of the meter crate. Build context is the repo root (it is a workspace
# member):
#   meter: per-conversation model usage (OTLP ingest from the llm gateway, /usage and
#   /conversation-meta through the kagent gateway, internal child/naming reports). Default target.
#     docker build -f connectors/meter/Dockerfile -t botabot/meter:0.1.0 .
#   namer: conversation names from Haiku (/namer through the kagent gateway).
#     docker build -f connectors/meter/Dockerfile --target namer -t botabot/namer:0.1.0 .
# Dockerfile.dockerignore beside this file is an allowlist, so nothing else (lab/out secrets
# included) reaches the build daemon.
FROM rust:1.95-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY server/Cargo.toml server/Cargo.toml
# connectors/core and connectors/meter in full; only the manifests of the other connectors.
COPY connectors connectors
# The other workspace members only need a target to exist; their code isn't built.
RUN mkdir -p src server/src && echo 'fn main(){}' | tee src/main.rs server/src/main.rs >/dev/null \
 && for d in connectors/*/; do [ -d "$d/src" ] || { mkdir -p "$d/src" && echo 'fn main(){}' > "$d/src/main.rs" && touch "$d/src/lib.rs"; }; done
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p meter --bins && cp target/release/meter /meter && cp target/release/namer /namer

# namer: 8080 (/namer, kagent gateway only). Egress only to the kagent gateway, the llm gateway's
# namer route and meter :9102. Needs the projected ServiceAccount token (NAMER_SA_TOKEN_FILE).
FROM gcr.io/distroless/cc-debian12:nonroot AS namer
COPY --from=build /namer /namer
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/namer"]

# cc, not static: the bundled SQLite and rustls link against glibc. Last, so it is the default.
FROM gcr.io/distroless/cc-debian12:nonroot AS meter
COPY --from=build /meter /meter
USER 65532:65532
# 8080 public (kagent gateway only), 9101 OTLP ingest (llm gateway only),
# 9102 internal (delegate-mcp and namer only). /var/lib/meter must be a writable volume.
EXPOSE 8080 9101 9102
ENTRYPOINT ["/meter"]
