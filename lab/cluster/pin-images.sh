#!/usr/bin/env bash
# Pins every Botabot image in lab/cluster/*.yaml to its digest in ECR, for one commit.
# CI (.github/workflows/lab-images.yml) pushes each image tagged with the commit SHA; this reads
# the digest of that tag and rewrites the image line to <registry>/botabot/<name>@<digest>
# (dropping `imagePullPolicy: Never` after it). Read-only ECR calls; profile lyzrd unless
# AWS_PROFILE is set, region us-east-2. Uses `aws` from PATH, else `nix shell nixpkgs#awscli2`.
#
#   lab/cluster/pin-images.sh <commit-sha>           # rewrite the manifests
#   lab/cluster/pin-images.sh --check <commit-sha>   # rewrite nothing; exit 1 if any differ
set -euo pipefail
cd "$(dirname "$0")/../.."

REGISTRY=676607241783.dkr.ecr.us-east-2.amazonaws.com
export AWS_PROFILE=${AWS_PROFILE:-lyzrd} AWS_REGION=us-east-2 AWS_DEFAULT_REGION=us-east-2

# image name -> manifest (a manifest may hold several images)
MAP="
charts-mcp lab/cluster/charts.yaml
delegate-mcp lab/cluster/delegate.yaml
mail-mcp lab/cluster/mail.yaml
ms-broker lab/cluster/mail.yaml
meter lab/cluster/meter.yaml
namer lab/cluster/namer.yaml
polygon-mcp lab/cluster/polygon.yaml
event-broker lab/cluster/events.yaml
git-broker lab/cluster/git-broker.yaml
llm-guard lab/cluster/llm-guard.yaml
whoami-mcp lab/cluster/whoami-mcp.yaml
claude-noshell lab/cluster/claude-noshell.yaml
claude-ember lab/cluster/claude-ember.yaml
claude-assistant lab/cluster/claude-assistant.yaml
claude-locked lab/cluster/claude-locked.yaml
claude-forge lab/cluster/claude-forge.yaml
"

check=0
if [ "${1:-}" = --check ]; then check=1; shift; fi
sha=${1:-}
[[ $sha =~ ^[0-9a-f]{40}$ ]] || { sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

if command -v aws >/dev/null; then aws() { command aws "$@"; }
else aws() { nix shell nixpkgs#awscli2 -c aws "$@"; }; fi

status=0
while read -r name file; do
  [ -n "$name" ] || continue
  if [ ! -f "$file" ]; then echo "warn: $file does not exist yet, skipping botabot/$name" >&2; continue; fi
  digest=$(aws ecr describe-images --repository-name "botabot/$name" --image-ids "imageTag=$sha" \
    --query 'imageDetails[0].imageDigest' --output text)
  [[ $digest =~ ^sha256:[0-9a-f]{64}$ ]] || { echo "error: no digest for botabot/$name:$sha ($digest)" >&2; exit 1; }
  new="$REGISTRY/botabot/$name@$digest"
  tmp=$(mktemp)
  # Rewrite the image line (keeping any trailing comment); drop imagePullPolicy: Never right after.
  NAME=$name NEW=$new perl -ne '
    BEGIN { $n = quotemeta("botabot/$ENV{NAME}") }
    if (/^(\s*(?:- )?image:\s*)\S*$n[:@]\S*(.*)$/ && !/^\s*#/) { print "$1$ENV{NEW}$2\n"; $skip = 1; next }
    if ($skip && /^\s*imagePullPolicy:\s*Never\s*$/) { $skip = 0; next }
    $skip = 0; print;
  ' "$file" > "$tmp"
  if cmp -s "$file" "$tmp"; then rm -f "$tmp"
  elif [ $check = 1 ]; then echo "differs: botabot/$name in $file" >&2; status=1; rm -f "$tmp"
  else cat "$tmp" > "$file"; rm -f "$tmp"; echo "pinned botabot/$name -> $digest ($file)"; fi
done <<< "$MAP"
exit $status
