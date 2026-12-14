#!/usr/bin/env bash
# Download the tailnet's current policy file, byte for byte, into policy.hujson.
# Uses the same tofu OAuth client as the provider (TAILSCALE_OAUTH_CLIENT_ID/_SECRET).
set -euo pipefail
cd "$(dirname "$0")"
: "${TAILSCALE_OAUTH_CLIENT_ID:?set it (see README.md)}" "${TAILSCALE_OAUTH_CLIENT_SECRET:?}"
token=$(curl -fsS https://api.tailscale.com/api/v2/oauth/token \
  --data-urlencode "client_id=$TAILSCALE_OAUTH_CLIENT_ID" \
  --data-urlencode "client_secret=$TAILSCALE_OAUTH_CLIENT_SECRET" | jq -r .access_token)
curl -fsS -H "Authorization: Bearer $token" -H 'Accept: application/hujson' \
  "https://api.tailscale.com/api/v2/tailnet/${TAILNET:--}/acl" > policy.hujson
echo "wrote policy.hujson ($(wc -l < policy.hujson) lines)"
