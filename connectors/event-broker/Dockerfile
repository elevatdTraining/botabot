# syntax=docker/dockerfile:1
# The event broker. Build context is the repo root (it is a workspace member):
#   docker build -f connectors/event-broker/Dockerfile -t botabot/event-broker:0.1.0 .
# Dockerfile.dockerignore beside this file is an allowlist, so nothing else (lab/out secrets
# included) reaches the build daemon.
FROM rust:1.95-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY server/Cargo.toml server/Cargo.toml
# connectors/core, connectors/events and connectors/event-broker in full; only the manifests of the others.
COPY connectors connectors
# The other workspace members only need a target to exist; their code isn't built.
RUN mkdir -p src server/src && echo 'fn main(){}' | tee src/main.rs server/src/main.rs >/dev/null \
 && for d in connectors/*/; do [ -d "$d/src" ] || { mkdir -p "$d/src" && echo 'fn main(){}' > "$d/src/main.rs" && touch "$d/src/lib.rs"; }; done
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p event-broker && cp target/release/event-broker /event-broker

# cc, not static: the bundled SQLite and rustls link against glibc.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /event-broker /event-broker
USER 65532:65532
# 8080 HTTP (kagent gateway only). DB_PATH (default /data/events.db) must be on a writable volume.
EXPOSE 8080
ENTRYPOINT ["/event-broker"]
