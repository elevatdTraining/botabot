# syntax=docker/dockerfile:1
# ms-broker: mail links and the mail gateway's ext_authz. Build context is the repo root (it's a
# workspace member):
#   docker build -f connectors/ms-broker/Dockerfile -t botabot/ms-broker:0.4.1 .
# Dockerfile.dockerignore beside this file is an allowlist, so nothing else (lab/out secrets
# included) reaches the build daemon.
FROM rust:1.95-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY server/Cargo.toml server/Cargo.toml
# connectors/core, connectors/events and connectors/ms-broker in full; only the manifests of the
# other connectors.
COPY connectors connectors
# The other workspace members only need a target to exist; their code isn't built.
RUN mkdir -p src server/src && echo 'fn main(){}' | tee src/main.rs server/src/main.rs >/dev/null \
 && for d in connectors/*/; do [ -d "$d/src" ] || { mkdir -p "$d/src" && echo 'fn main(){}' > "$d/src/main.rs" && touch "$d/src/lib.rs"; }; done
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p ms-broker && cp target/release/ms-broker /ms-broker

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /ms-broker /ms-broker
USER 65532:65532
EXPOSE 8080 8081
ENTRYPOINT ["/ms-broker"]
