# Forge's harness (lab/cluster/claude-forge.yaml): the claude-locked image (lab/harness/: Claude Code
# managed settings, MCP tool timeout, Python/pandas, curl, jq) plus Nix, single-user, offline.
# A separate harness so the probes and the mail probe keep claude-locked's exact reach.
#
# - Nix 2.36.1, copied out of the pinned nixos/nix image: just Nix's own closure, registered in the
#   store database, owned by the sandbox user (65532), no daemon (single-user).
# - /etc/nix/nix.conf: the lab's Attic cache `forge` is the only substituter (its public key, no
#   cache.nixos.org), flakes on, sandbox off (gVisor is the sandbox), accept-flake-config off, no
#   global registry, no fallback to building.
# - /opt/forge/ts-starter: the TS/JS starter flake (lab/forge/ts-starter) whose closure the cache
#   holds (lab/attic/push.sh), to copy from.
#
# Built on the VM from a `git archive` of the repo root (never lab/out):
#   docker build -f lab/harness-forge/Dockerfile -t localhost:5001/botabot/claude-forge:0.2 .
#   docker push localhost:5001/botabot/claude-forge:0.2
# CI (.github/workflows/lab-images.yml) builds claude-locked first and passes its ECR digest:
#   --build-arg CLAUDE_LOCKED=<registry>/botabot/claude-locked@sha256:...
# The default is the lab VM's claude-locked 0.2 (lab/cluster/claude-locked.yaml), by digest.
ARG CLAUDE_LOCKED=localhost:5001/botabot/claude-locked@sha256:95fd99a4656503d51ab0f0d922af6b137939d3a4c861da8ebaebc94bcdc19785
FROM nixos/nix@sha256:c6d705b3a31501522d4492c4c136d785618a593ea0f30a6be1cbf3e5d8e0fc90 AS nix
# nixos/nix:2.36.1. Nix's closure and its store registration, nothing else of that image.
RUN set -eu; top=$(readlink -f /root/.nix-profile/bin/nix); top=${top%/bin/nix}; \
    "$top/bin/nix" --version | grep -qx 'nix (Nix) 2.36.1'; \
    paths=$(nix-store -qR "$top"); mkdir -p /out/nix/store; \
    for p in $paths; do cp -a "$p" /out/nix/store/; done; \
    nix-store --dump-db $paths > /out/reginfo; echo "$top" > /out/top

# claude-locked, by digest (CLAUDE_LOCKED above).
FROM ${CLAUDE_LOCKED}
USER root
COPY --from=nix /out/nix /nix
COPY --from=nix /out/reginfo /out/top /tmp/nix-install/
RUN set -eu; top=$(cat /tmp/nix-install/top); \
    mkdir -p /nix/var/nix/profiles /nix/var/nix/gcroots; \
    "$top/bin/nix-store" --load-db < /tmp/nix-install/reginfo; \
    for b in "$top"/bin/*; do ln -s "$b" /usr/local/bin/; done; \
    chown -R 65532:65532 /nix; rm -rf /tmp/nix-install
COPY lab/harness-forge/nix.conf /etc/nix/nix.conf
COPY lab/forge/ts-starter /opt/forge/ts-starter
# forge-new-app (a project from the starter's ts-app template) and forge-check-deps.
COPY lab/harness-forge/bin/ /usr/local/bin/
# Claude Code's managed (system-wide) skills, next to the managed settings: forge-ts-app.
COPY lab/harness-forge/skills/ /etc/claude-code/.claude/skills/
USER 65532:65532
