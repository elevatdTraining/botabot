# syntax=docker/dockerfile:1
# meter: per-conversation model usage (OTLP ingest from the llm gateway, /usage and
# /conversation-meta through the kagent gateway, internal child/naming reports). Build context is
# the repo root (it is a workspace member):
#   docker build -f connectors/meter/Dockerfile -t botabot/meter:0.1.0 .
# Dockerfile.dockerignore beside this file is an allowlist, so nothing else (lab/out secrets
# included) reaches the build daemon. Task 5 adds the namer binary to this build.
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
    cargo build --release --locked -p meter && cp target/release/meter /meter

# cc, not static: the bundled SQLite and rustls link against glibc.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /meter /meter
USER 65532:65532
# 8080 public (kagent gateway only), 9101 OTLP ingest (llm gateway only),
# 9102 internal (delegate-mcp and namer only). /var/lib/meter must be a writable volume.
EXPOSE 8080 9101 9102
ENTRYPOINT ["/meter"]
