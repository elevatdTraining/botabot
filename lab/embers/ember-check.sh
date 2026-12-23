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

# 1. Navi's mailbox exists.
if err=$(az rest --method GET --url "$G/users/$NAVI/mailboxSettings" --query id -o none 2>&1 >/dev/null); then
  report "navi mailbox exists" ok
else
  report "navi mailbox exists" "FAIL GET mailboxSettings: $(printf '%s' "$err" | tr '\n' ' ' | cut -c1-160)"
fi

# 2. Sam's calendar is shared with Navi as write.
if out=$(az rest --method GET --url "$G/users/$SAM/calendar/calendarPermissions" \
    --query "value[?emailAddress.address=='$NAVI'].role" -o tsv 2>&1); then
  if printf '%s\n' "$out" | grep -qx write; then
    report "calendar shared (write)" ok
  else
    report "calendar shared (write)" "FAIL no 'write' permission for $NAVI (roles: ${out:-none})"
  fi
else
  report "calendar shared (write)" "FAIL GET calendarPermissions: $(printf '%s' "$out" | tr '\n' ' ' | cut -c1-160)"
fi

# 3. Inbox reachable as Navi: only ms-broker can sign in as Navi, so this goes through its pod.
#    ms-broker's ember-check has no inbox probe yet (Task 3 step 7); show what it does have.
if line=$(kubectl --context "$KCTX" -n mail exec deploy/ms-broker -- /ms-broker ember-check navi 2>/dev/null); then
  echo "  ms-broker ember-check navi: $line"
  report "navi inbox reachable" "skipped: needs ember-check --inbox (Task 3 step 7)"
else
  report "navi inbox reachable" "skipped: ms-broker not deployed yet"
fi

cat <<'MSG'

Graph cannot read these; confirm them yourself (see m365-setup.md):
  - Set-Mailbox navi@ ... RequireSenderAuthenticationEnabled is $true
  - Teams external access policy EmberInternalOnly (federation, public cloud, consumer off) is granted to navi@
  - Navi has no FullAccess and no SendAs on its own mailbox
MSG

[ "$fails" -eq 0 ]
