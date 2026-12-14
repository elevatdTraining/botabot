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
# missing, then waits until the object is visible to the lookup agents.tf's data sources use.
# Owners and sponsors are set only when an object is created; changing them later does not
# update existing objects. destroy deletes every object of the right type with that
# displayName and purges it from directory/deletedItems (Entra soft-deletes them; an unpurged
# name lingers for 30 days). Every lookup is on the typed (cast) collection, and destroy also
# skips anything whose @odata.type says it's something else: `botabot-lab-mail` is also the
# plain mail app's service principal (mail.tf). A failed lookup fails the script, so tofu
# never drops live objects from state on a destroy that didn't happen.
set -euo pipefail
shopt -s inherit_errexit 2>/dev/null || true  # bash ≥ 4.4; failures below are also returned explicitly

GRAPH=https://graph.microsoft.com

# The typed collections. agents.tf's data sources read the same ones.
BLUEPRINTS=v1.0/applications/microsoft.graph.agentIdentityBlueprint
PRINCIPALS=v1.0/servicePrincipals/microsoft.graph.agentIdentityBlueprintPrincipal
AGENTS=beta/servicePrincipals/microsoft.graph.agentIdentity
T_BLUEPRINT='#microsoft.graph.agentIdentityBlueprint'
T_PRINCIPAL='#microsoft.graph.agentIdentityBlueprintPrincipal'
T_AGENT='#microsoft.graph.agentIdentity'

graph() { az rest --only-show-errors "$@" </dev/null; }

# lookup <collection url> <filter>  →  the matches' {id, appId, type}, one JSON object per line
# (appId is null on the agentIdentity cast, which has no such field).
# Fails (non-zero) if the request fails.
lookup() {
  graph --method GET --url "$GRAPH/$1" --url-parameters "\$filter=$2" \
    --query 'value[].{id:id, appId:appId, type:"@odata.type"}' -o json | jq -c '.[]'
}

# type_ok <object json> <expected @odata.type>: false (with a warning) if the object says it's
# another type. A missing @odata.type passes: the typed collection already guarantees the type.
type_ok() {
  local t
  t=$(jq -r '.type // empty' <<<"$1")
  [[ -z $t || $t == "$2" ]] && return 0
  echo "warning: skipping $(jq -r .id <<<"$1"): @odata.type is $t, not $2" >&2
  return 1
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

# ensure <collection> <filter> <post url> <body> <key>: print <key> (appId or id) of the existing
# match, or POST and print the new one's. Agent identities use `id`: the agentIdentity cast has
# no appId field (its agentAppId is the BLUEPRINT's appId), and for them id == appId. The lookup runs before every attempt (under retry), so a POST that
# succeeded but reported an error isn't repeated once the object is visible.
ensure() {
  local objs
  objs=$(lookup "$1" "$2") || return 1
  if [[ -n $objs ]]; then
    echo "exists: $(jq -r ".$5" <<<"$objs" | head -1)" >&2
    jq -r ".$5" <<<"$objs" | head -1
    return 0
  fi
  graph --method POST --url "$GRAPH/$3" \
    --headers "OData-Version=4.0" "Content-Type=application/json" \
    --body "$4" --query "$5" -o tsv || return 1
  echo "created" >&2
}

# wait_visible <collection> <filter> <what>: bounded wait (60 s) until the lookup sees it.
wait_visible() {
  local i objs
  for i in $(seq 1 12); do
    objs=$(lookup "$1" "$2") || return 1
    [[ -n $objs ]] && { echo "$3 visible"; return 0; }
    sleep 5
  done
  echo "$3 not visible after 60 s" >&2
  return 1
}

blueprint_app_id() {
  local objs
  objs=$(lookup "$BLUEPRINTS" "displayName eq '$1'") || return 1
  if [[ -n $objs ]]; then jq -r .appId <<<"$objs" | head -1; fi
}

blueprint_apply() {
  local name=$1 owners=$2 app_id body
  body=$(jq -cn --arg name "$name" --argjson people "$(users_bind "$owners")" '{
    "@odata.type": "Microsoft.Graph.AgentIdentityBlueprint",
    displayName: $name,
    "sponsors@odata.bind": $people,
    "owners@odata.bind": $people
  }')
  app_id=$(retry ensure "$BLUEPRINTS" "displayName eq '$name'" "v1.0/applications" "$body" appId)
  [[ -n $app_id ]] || { echo "no appId for blueprint $name" >&2; exit 1; }
  echo "blueprint $name: $app_id"
  retry ensure "$PRINCIPALS" "appId eq '$app_id'" \
    "v1.0/servicePrincipals/microsoft.graph.agentIdentityBlueprintPrincipal" \
    "$(jq -cn --arg a "$app_id" '{appId: $a}')" appId >/dev/null
  echo "blueprint principal for $app_id: ok"
  wait_visible "$BLUEPRINTS" "displayName eq '$name'" "blueprint $name"
  wait_visible "$PRINCIPALS" "appId eq '$app_id'" "blueprint principal $app_id"
}

blueprint_destroy() {
  local name=$1 objs obj id app_id sps sp
  objs=$(lookup "$BLUEPRINTS" "displayName eq '$name'")
  while read -r obj; do
    [[ -n $obj ]] || continue
    type_ok "$obj" "$T_BLUEPRINT" || continue
    id=$(jq -r .id <<<"$obj")
    app_id=$(jq -r .appId <<<"$obj")
    # The principal first (deleting the application would soft-delete it too, unpurged).
    sps=$(lookup "$PRINCIPALS" "appId eq '$app_id'")
    while read -r sp; do
      [[ -n $sp ]] || continue
      type_ok "$sp" "$T_PRINCIPAL" || continue
      sp=$(jq -r .id <<<"$sp")
      graph --method DELETE --url "$GRAPH/v1.0/servicePrincipals/$sp" -o none
      echo "deleted blueprint principal $sp"
      purge "$sp"
    done <<<"$sps"
    graph --method DELETE --url "$GRAPH/v1.0/applications/$id" -o none
    echo "deleted blueprint $name ($app_id)"
    purge "$id"
  done <<<"$objs"
}

agent_apply() {
  local name=$1 blueprint=$2 sponsors=$3 bp body id
  bp=$(blueprint_app_id "$blueprint")
  [[ -n $bp ]] || { echo "blueprint $blueprint not found" >&2; exit 1; }
  body=$(jq -cn --arg name "$name" --arg bp "$bp" --argjson people "$(users_bind "$sponsors")" '{
    displayName: $name,
    agentIdentityBlueprintId: $bp,
    "sponsors@odata.bind": $people
  }')
  id=$(retry ensure "$AGENTS" "displayName eq '$name'" \
    "beta/servicePrincipals/microsoft.graph.agentIdentity" "$body" id)
  [[ -n $id ]] || { echo "no id for agent identity $name" >&2; exit 1; }
  echo "agent identity $name: $id"
  wait_visible "$AGENTS" "displayName eq '$name'" "agent identity $name"
}

agent_destroy() {
  local name=$1 objs obj id
  objs=$(lookup "$AGENTS" "displayName eq '$name'")
  while read -r obj; do
    [[ -n $obj ]] || continue
    type_ok "$obj" "$T_AGENT" || continue
    id=$(jq -r .id <<<"$obj")
    graph --method DELETE --url "$GRAPH/beta/servicePrincipals/$id" -o none
    echo "deleted agent identity $name ($id)"
    purge "$id"
  done <<<"$objs"
}

case ${1:-} in
blueprint-apply) blueprint_apply "$2" "$3" ;;
blueprint-destroy) blueprint_destroy "$2" ;;
agent-apply) agent_apply "$2" "$3" "$4" ;;
agent-destroy) agent_destroy "$2" ;;
*) sed -n '2,21p' "$0"; exit 1 ;;
esac
