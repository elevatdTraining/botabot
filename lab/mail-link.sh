#!/usr/bin/env bash
# Link your Outlook mailbox to Botabot's `mail` agent, once (docs/wiki/Mail-Architecture.md).
#
#   lab/mail-link.sh                     # as the person signed in to az
#   KAGENT=https://botabot.snowy-geological.ts.net lab/mail-link.sh
#
# Gets a Botabot token from az (the same account you then sign in with in the browser), asks the
# broker for a sign-in link (POST /mail/link, through the kagent gateway), opens it, and waits up
# to 2 minutes for GET /mail/status to show a new link. Signing in to the browser as a different
# account than az's is refused by the broker (a 403 page) and nothing is linked.
#
# Prints only `linked as <upn>`, or the error. Never prints a token.
#   MAIL_LINK_OPEN   the command that opens the link (default: open, or xdg-open)
#   MAIL_LINK_WAIT   seconds to wait for the link (default 120)
set -euo pipefail
cd "$(dirname "$0")/.."

KAGENT=${KAGENT:-https://botabot.snowy-geological.ts.net}
KAGENT=${KAGENT%/}
WAIT=${MAIL_LINK_WAIT:-120}
OPEN=${MAIL_LINK_OPEN:-$(command -v open || command -v xdg-open || echo echo)}
SCOPE=${BOTABOT_SCOPE:-$(jq -r '.server.scope // empty' lab/out/lab.json 2>/dev/null || true)}
[[ -n $SCOPE ]] || SCOPE="api://$(jq -r .server.client_id lab/out/lab.json)/access_as_user"

die() { echo "mail-link: $*" >&2; exit 1; }

token=$(az account get-access-token --scope "$SCOPE" --query accessToken -o tsv 2>/dev/null) ||
  die "couldn't get a Botabot token from az: run az login as the person whose mail to link"
[[ -n $token ]] || die "az returned no token"

# The token goes to curl on stdin (a header file), never on a command line.
# call <method> <path>: prints the body, then the HTTP status on its own last line.
call() {
  printf 'Authorization: Bearer %s\n' "$token" |
    curl -sS -m 15 -X "$1" -H @- -w '\n%{http_code}' "$KAGENT$2" 2>&1 || true
}
# The broker's {"error": …}, or the raw body.
error_of() { jq -r '.error // empty' <<<"$1" 2>/dev/null || true; }

status() {
  local r code body
  r=$(call GET /mail/status); code=${r##*$'\n'}; body=${r%$'\n'*}
  [[ $code == 200 ]] || die "GET /mail/status: $code ${body:0:200}"
  printf '%s' "$body"
}

before=$(status | jq -r 'if .linked then .linked_at else "" end')

r=$(call POST /mail/link); code=${r##*$'\n'}; body=${r%$'\n'*}
if [[ $code != 200 ]]; then
  e=$(error_of "$body"); die "POST /mail/link: $code ${e:-${body:0:200}}"
fi
url=$(jq -r '.url // empty' <<<"$body")
[[ $url == https://* ]] || die "POST /mail/link returned no sign-in link"
"$OPEN" "$url" >/dev/null 2>&1 || die "couldn't open a browser; set MAIL_LINK_OPEN"

deadline=$((SECONDS + WAIT))
while ((SECONDS < deadline)); do
  sleep 3
  s=$(status)
  if [[ $(jq -r .linked <<<"$s") == true && $(jq -r .linked_at <<<"$s") != "$before" ]]; then
    echo "linked as $(jq -r .upn <<<"$s")"
    exit 0
  fi
done
die "not linked after ${WAIT}s: finish the Microsoft sign-in as the same account as az, or run this again"
