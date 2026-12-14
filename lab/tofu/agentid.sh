#!/usr/bin/env bash
# Creates and deletes the Entra Agent ID objects that the msgraph provider can't create:
# the agent identity blueprint (POST /applications needs the `OData-Version: 4.0` header,
# which msgraph_resource 0.6 never sends), its blueprint principal, and agent identities.
# tofu runs it from terraform_data provisioners in agents.tf and reads the ids back with
# msgraph_resource data sources. Run inside `nix develop` after `az login`.
#
#   agentid.sh blueprint-apply   <name> <owner-object-ids, comma-separated>
#   agentid.sh blueprint-destroy <name>
#   agentid.sh agent-apply       <name> <blueprint name> <sponsor-object-ids, comma-separated>
#   agentid.sh agent-destroy     <name>
#
# apply is idempotent: it looks the object up by displayName first and creates only what's
# missing. destroy deletes every object with that displayName and purges it from
# directory/deletedItems (Entra soft-deletes them; an unpurged name lingers for 30 days).
set -euo pipefail

GRAPH=https://graph.microsoft.com

graph() { az rest --only-show-errors "$@" </dev/null; }

# lookup <collection url> <filter>  →  the matches' {id, appId}, one JSON object per line
lookup() {
  graph --method GET --url "$GRAPH/$1" --url-parameters "\$filter=$2" \
    --query 'value[].{id:id, appId:appId}' -o json | jq -c '.[]'
}

users_bind() {  # "a,b" → ["https://graph.microsoft.com/v1.0/users/a", ...]
  jq -cn --arg ids "$1" --arg base "$GRAPH/v1.0/users/" \
    '$ids | split(",") | map(select(length > 0) | $base + .)'
}

# purge <object id>: hard-delete a soft-deleted object. The delete can take a moment to show
# up in deletedItems, so retry for a while.
purge() {
  local id=$1 i
  for i in $(seq 1 20); do
    if graph --method DELETE --url "$GRAPH/v1.0/directory/deletedItems/$id" >/dev/null 2>&1; then
      echo "purged $id"; return 0
    fi
    sleep 3
  done
  echo "warning: could not purge $id from deletedItems (purge it by hand)" >&2
}

# Agent identities only: `botabot-lab-mail` is also the plain mail app's service principal
# (mail.tf), so never look agent identities up among all service principals.
AGENTS=beta/servicePrincipals/microsoft.graph.agentIdentity

# retry <command...>: a new blueprint can take a few seconds to replicate before its principal
# or agent identities can refer to it.
retry() {
  local i
  for i in 1 2 3 4 5 6; do
    "$@" && return 0
    echo "retrying in 10s ($i/6)" >&2; sleep 10
  done
  "$@"
}

blueprint_app_id() {
  lookup "v1.0/applications" "displayName eq '$1'" | head -1 | jq -r '.appId // empty'
}

blueprint_apply() {
  local name=$1 owners=$2 app_id body
  app_id=$(blueprint_app_id "$name")
  if [[ -z $app_id ]]; then
    body=$(jq -cn --arg name "$name" --argjson people "$(users_bind "$owners")" '{
      "@odata.type": "Microsoft.Graph.AgentIdentityBlueprint",
      displayName: $name,
      "sponsors@odata.bind": $people,
      "owners@odata.bind": $people
    }')
    app_id=$(graph --method POST --url "$GRAPH/v1.0/applications" \
      --headers "OData-Version=4.0" "Content-Type=application/json" \
      --body "$body" --query appId -o tsv)
    echo "created blueprint $name ($app_id)"
  else
    echo "blueprint $name exists ($app_id)"
  fi
  if [[ -z $(lookup "v1.0/servicePrincipals" "appId eq '$app_id'") ]]; then
    retry graph --method POST \
      --url "$GRAPH/v1.0/servicePrincipals/microsoft.graph.agentIdentityBlueprintPrincipal" \
      --headers "OData-Version=4.0" "Content-Type=application/json" \
      --body "$(jq -cn --arg a "$app_id" '{appId: $a}')" -o none
    echo "created blueprint principal for $app_id"
  else
    echo "blueprint principal for $app_id exists"
  fi
}

blueprint_destroy() {
  local name=$1 obj app_id sp
  while read -r obj; do
    [[ -n $obj ]] || continue
    app_id=$(jq -r .appId <<<"$obj")
    # The principal first (deleting the application would soft-delete it too, unpurged).
    while read -r sp; do
      [[ -n $sp ]] || continue
      sp=$(jq -r .id <<<"$sp")
      graph --method DELETE --url "$GRAPH/v1.0/servicePrincipals/$sp" -o none || true
      echo "deleted blueprint principal $sp"
      purge "$sp"
    done < <(lookup "v1.0/servicePrincipals" "appId eq '$app_id'")
    graph --method DELETE --url "$GRAPH/v1.0/applications/$(jq -r .id <<<"$obj")" -o none
    echo "deleted blueprint $name ($app_id)"
    purge "$(jq -r .id <<<"$obj")"
  done < <(lookup "v1.0/applications" "displayName eq '$name'")
}

agent_apply() {
  local name=$1 blueprint=$2 sponsors=$3 bp body existing
  existing=$(lookup "$AGENTS" "displayName eq '$name'" | head -1 | jq -r '.appId // empty')
  if [[ -n $existing ]]; then
    echo "agent identity $name exists ($existing)"; return 0
  fi
  bp=$(blueprint_app_id "$blueprint")
  [[ -n $bp ]] || { echo "blueprint $blueprint not found" >&2; exit 1; }
  body=$(jq -cn --arg name "$name" --arg bp "$bp" --argjson people "$(users_bind "$sponsors")" '{
    displayName: $name,
    agentIdentityBlueprintId: $bp,
    "sponsors@odata.bind": $people
  }')
  existing=$(retry graph --method POST --url "$GRAPH/beta/servicePrincipals/microsoft.graph.agentIdentity" \
    --headers "OData-Version=4.0" "Content-Type=application/json" \
    --body "$body" --query appId -o tsv)
  echo "created agent identity $name ($existing)"
}

agent_destroy() {
  local name=$1 obj id
  while read -r obj; do
    [[ -n $obj ]] || continue
    id=$(jq -r .id <<<"$obj")
    graph --method DELETE --url "$GRAPH/beta/servicePrincipals/$id" -o none
    echo "deleted agent identity $name ($id)"
    purge "$id"
  done < <(lookup "$AGENTS" "displayName eq '$name'")
}

case ${1:-} in
blueprint-apply) blueprint_apply "$2" "$3" ;;
blueprint-destroy) blueprint_destroy "$2" ;;
agent-apply) agent_apply "$2" "$3" "$4" ;;
agent-destroy) agent_destroy "$2" ;;
*) sed -n '2,15p' "$0"; exit 1 ;;
esac
