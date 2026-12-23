#!/usr/bin/env bash
# Read-only checks of Sam's Microsoft 365 setup for Navi. Usage: ember-check.sh setup
# Uses Sam's az sign-in (az rest). One line per check: "ok" or "FAIL <reason>". Never prints tokens.
set -euo pipefail

NAVI="${NAVI_UPN:-navi@insightfullens.com}"
SAM="${SAM_UPN:-sam@insightfullens.com}"
KCTX="${KUBE_CONTEXT:-anvil-lab}"
G="https://graph.microsoft.com/v1.0"

[ "${1:-}" = setup ] || { echo "usage: $0 setup" >&2; exit 2; }
command -v az >/dev/null || { echo "az is not installed" >&2; exit 2; }

fails=0
report() { # name, status ("ok" or "FAIL ...")
  printf '%-34s %s\n' "$1" "$2"
  case "$2" in FAIL*) fails=$((fails + 1)) ;; esac
}

errtext() { tr '\n' ' ' <"$1" | cut -c1-160; }
hint403() { grep -q '403\|Forbidden\|Authorization_RequestDenied' "$1" && echo " (403: try: az login --scope https://graph.microsoft.com/Calendars.Read)" || true; }
tmpe=$(mktemp); trap 'rm -f "$tmpe"' EXIT

# 1. Navi exists and has a mail address (needs no mailbox access: User.ReadBasic.All).
if mail=$(az rest --method GET --url "$G/users/$NAVI?\$select=userPrincipalName,mail" --query mail -o tsv 2>"$tmpe"); then
  if [ "$(printf '%s' "$mail" | tr 'A-Z' 'a-z')" = "$(printf '%s' "$NAVI" | tr 'A-Z' 'a-z')" ]; then
    report "navi exists, mail provisioned" ok
  else
    report "navi exists, mail provisioned" "FAIL mail is '${mail:-empty}', expected $NAVI (mailbox not provisioned?)"
  fi
else
  report "navi exists, mail provisioned" "FAIL GET users/$NAVI: $(errtext "$tmpe")$(hint403 "$tmpe")"
fi

# 2. Sam's calendar is shared with Navi as write.
if out=$(az rest --method GET --url "$G/users/$SAM/calendar/calendarPermissions" \
    --query "value[].[emailAddress.address,role]" -o tsv 2>"$tmpe"); then
  roles=$(printf '%s\n' "$out" | awk -F'\t' -v n="$(printf '%s' "$NAVI" | tr 'A-Z' 'a-z')" 'tolower($1)==n{print $2}')
  if printf '%s\n' "$roles" | grep -qx write; then
    report "calendar shared (write)" ok
  else
    report "calendar shared (write)" "FAIL no 'write' permission for $NAVI (roles: ${roles:-none})"
  fi
else
  report "calendar shared (write)" "FAIL GET calendarPermissions: $(errtext "$tmpe")$(hint403 "$tmpe")"
fi

# 3. Inbox reachable as Navi: only ms-broker can sign in as Navi, so this goes through its pod.
#    ms-broker's ember-check has no inbox probe yet (Task 3 step 7); show what it does have.
if ! command -v kubectl >/dev/null; then
  report "navi inbox reachable" "skipped: kubectl not found"
elif out=$(kubectl --context "$KCTX" -n mail exec deploy/ms-broker -- /ms-broker ember-check navi 2>"$tmpe"); then
  echo "  ms-broker ember-check navi: $(printf '%s\n' "$out" | grep -m1 '^upn=' || printf '%s\n' "$out" | head -n1)"
  report "navi inbox reachable" "skipped: needs ember-check --inbox (Task 3 step 7)"
else
  report "navi inbox reachable" "skipped: ms-broker exec failed: $(head -n1 "$tmpe" | cut -c1-140)"
fi

cat <<'MSG'

Graph cannot read these; confirm them yourself (see m365-setup.md):
  - Set-Mailbox navi@ ... RequireSenderAuthenticationEnabled is $true
  - Teams external access policy EmberInternalOnly (federation, public cloud, consumer off) is granted to navi@
  - Navi has no FullAccess and no SendAs on its own mailbox
MSG

[ "$fails" -eq 0 ]
