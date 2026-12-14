#!/usr/bin/env bash
# Check how ms-broker links a person to the Agent ID blueprint (BOT-16, task 2).
#
#   lab/agentid-link-check.sh            # full check: you sign in once in the browser
#   lab/agentid-link-check.sh preflight  # no sign-in: IMDS token, T1 for kagent/mail, the link
#                                        # app's credential, callback route
#
# The link client is botabot-lab-link (lab/tofu/link.tf, LINK_APP_ID): the blueprint itself can't be
# an authorization-code client (AADSTS82018, the first run of this check on 2026-12-14).
#
# Run it from the repo root on your Mac. It copies itself to the lab VM and runs there, because only
# the VM host reaches the managed identity's metadata service (IMDS), the blueprint's credential.
#
# Full check, on the VM:
#   1. IMDS token for api://AzureADTokenExchange (the federated credential of both the blueprint
#      and the link app).
#   2. A one-shot listener on 127.0.0.1, published at CALLBACK_URL's path by a TEMPORARY
#      `tailscale serve` mapping (refused if that path is already mapped).
#   3. Prints the authorize URL (the link app as the authorization-code client, PKCE S256, state,
#      scope api://<blueprint>/access_as_user offline_access openid).
#      Open it, sign in as the person to link; waits up to 5 minutes for the redirect.
#   4. Checks state, redeems the code with the IMDS token as client_assertion: does a refresh token
#      come back for api://<blueprint>/access_as_user?
#   5. Refresh grant (as the link app) → the person's token, aud = blueprint; then the three-step exchange for
#      kagent/mail (T1 via fmi_path, then OBO as the mail agent identity) → Graph
#      GET /v1.0/me/messages?$top=1&$select=subject.
#   6. Always (trap): deletes every token, code and verifier (kept only in a 0700 dir in /dev/shm),
#      stops the listener and removes exactly the temporary serve mapping.
#
# Prints only booleans, HTTP statuses, Entra error codes and non-secret claims (aud, sub, azp/appid,
# scp, roles, idtyp, oid prefix). Never a token, code, assertion, refresh token or verifier.
set -euo pipefail

VM=${AGENTID_VM:-botabot@botabot-lab}
MODE=${1:-full}
[[ $MODE == full || $MODE == preflight ]] || { echo "usage: $0 [preflight]" >&2; exit 2; }

# ---------------------------------------------------------------- on the Mac: hand over to the VM
if [[ -z ${AGENTID_REMOTE:-} ]]; then
  cd "$(dirname "$0")/.."
  env_file=lab/out/agents.env
  [[ -f $env_file ]] || { echo "no $env_file: apply lab/tofu first" >&2; exit 1; }
  # Only the non-secret keys this check needs.
  vars=()
  for k in BLUEPRINT_APP_ID TENANT_ID UAMI_CLIENT_ID AGENT_IDS CALLBACK_URL LINK_APP_ID; do
    v=$(grep -E "^$k=" "$env_file" | head -1 | cut -d= -f2- || true)
    if [[ -z $v && $k == LINK_APP_ID && $MODE == preflight ]]; then continue; fi
    [[ -n $v ]] || { echo "$k missing from $env_file (tofu apply in lab/tofu)" >&2; exit 1; }
    vars+=("$k=$(printf %q "$v")")
  done
  scp -q "$0" "$VM:agentid-link-check.sh"
  tty=(); [[ -t 0 ]] && tty=(-t)
  set +e
  ssh "${tty[@]}" "$VM" "AGENTID_REMOTE=1 ${vars[*]} bash ~/agentid-link-check.sh $MODE; rc=\$?; rm -f ~/agentid-link-check.sh; exit \$rc"
  exit $?
fi

# ---------------------------------------------------------------- on the VM
: "${BLUEPRINT_APP_ID:?}" "${TENANT_ID:?}" "${UAMI_CLIENT_ID:?}" "${AGENT_IDS:?}" "${CALLBACK_URL:?}"
WAIT=${AGENTID_WAIT:-300}
LOGIN=https://login.microsoftonline.com/$TENANT_ID/oauth2/v2.0
BP_SCOPE="api://$BLUEPRINT_APP_ID/access_as_user"
JWT_BEARER=urn:ietf:params:oauth:client-assertion-type:jwt-bearer
[[ $MODE == preflight ]] || : "${LINK_APP_ID:?}"
CB_PATH=/${CALLBACK_URL#https://*/}
MAIL_ID=$(tr , '\n' <<<"$AGENT_IDS" | sed -n 's|^kagent/mail=||p')
[[ -n $MAIL_ID ]] || { echo "no kagent/mail in AGENT_IDS" >&2; exit 1; }

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }

# Secrets live only in files in this dir (memory-backed, 0700), and go to curl as
# --data-urlencode name@file, never on a command line.
umask 077
D=$(mktemp -d -p /dev/shm agentid-link.XXXXXX)
LISTENER=""
MAPPED=""
cleanup() {
  local rc=$?
  set +e
  [[ -n $LISTENER ]] && kill "$LISTENER" 2>/dev/null
  if [[ -n $MAPPED ]]; then
    sudo tailscale serve --https=443 --set-path="$CB_PATH" off >/dev/null 2>&1
    if sudo tailscale serve status --json | jq -e --arg p "$CB_PATH" '[.Web[]?.Handlers // {} | keys[]] | index($p)' >/dev/null; then
      say "WARNING: the temporary serve mapping for $CB_PATH is still there"
    else
      say "removed the temporary serve mapping for $CB_PATH"
    fi
  fi
  rm -rf "$D"
  [[ ! -e $D ]] && say "deleted every token, code and verifier ($D)"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT HUP TERM PIPE

# Non-secret claims of the JWT in file $1.
claims() {
  python3 - "$1" <<'PY'
import base64, json, sys
tok = open(sys.argv[1]).read().strip()
try:
    p = tok.split(".")[1]
    c = json.loads(base64.urlsafe_b64decode(p + "=" * (-len(p) % 4)))
except Exception:
    print("   (not a JWT)"); sys.exit(0)
out = {k: c[k] for k in ("aud", "sub", "azp", "appid", "scp", "roles", "idtyp", "xms_par_app_azp") if k in c}
if "oid" in c: out["oid"] = c["oid"][:8] + "…"
if "exp" in c and "iat" in c: out["lifetime_s"] = c["exp"] - c["iat"]
for k, v in out.items(): print(f"   {k}: {v}")
PY
}

# post <name> <url> [curl args…]: POSTs a token request, keeps the JSON in $D/<name>.json,
# prints the HTTP status and, on an error, Entra's error, codes and the first line of its description.
post() {
  local name=$1 url=$2; shift 2
  local code
  code=$(curl -sS -m 30 -o "$D/$name.json" -w '%{http_code}' "$url" "$@" || echo 000)
  say "   HTTP $code"
  if [[ $code != 200 ]]; then
    jq -r '"   error: \(.error // "?") \(.error_codes // [])", "   \((.error_description // "") | split("\r\n")[0] | split("\n")[0])"' "$D/$name.json" 2>/dev/null || true
    return 1
  fi
}
# field <name> <jq field> <file>: writes the field (no newline) to $D/<file>; true if present.
field() { jq -je --arg f "$2" '.[$f] // empty' "$D/$1.json" >"$D/$3" 2>/dev/null && [[ -s $D/$3 ]]; }

imds_assertion() {
  local code
  code=$(curl -sS -m 10 -H Metadata:true -o "$D/imds.json" -w '%{http_code}' \
    "http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource=api://AzureADTokenExchange&client_id=$UAMI_CLIENT_ID" || echo 000)
  say "   HTTP $code"
  [[ $code == 200 ]] && field imds access_token assertion
}

t1_for() {  # t1_for <agent identity> → $D/t1
  post t1 "$LOGIN/token" \
    --data-urlencode "client_id=$BLUEPRINT_APP_ID" \
    --data-urlencode "grant_type=client_credentials" \
    --data-urlencode "scope=api://AzureADTokenExchange/.default" \
    --data-urlencode "fmi_path=$1" \
    --data-urlencode "client_assertion_type=$JWT_BEARER" \
    --data-urlencode "client_assertion@$D/assertion" &&
    field t1 access_token t1
}

# Starts the one-shot listener on a free 127.0.0.1 port; it writes the redirect's query to $D/cb.
start_listener() {
  python3 - "$D" "$WAIT" <<'PY' &
import http.server, json, os, sys, time, urllib.parse
d, wait = sys.argv[1], int(sys.argv[2])
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        q = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(self.path).query))
        if "code" not in q and "error" not in q:
            self.send_response(404); self.end_headers(); return
        fd = os.open(os.path.join(d, "cb.tmp"), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "w") as f: json.dump(q, f)
        os.rename(os.path.join(d, "cb.tmp"), os.path.join(d, "cb"))
        body = b"<p>Botabot link check: got the redirect. Go back to the terminal.</p>"
        self.send_response(200); self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
        self.server.done = True
    def log_message(self, *a): pass
srv = http.server.HTTPServer(("127.0.0.1", 0), H)
srv.timeout, srv.done = 1, False
with open(os.path.join(d, "port"), "w") as f: f.write(str(srv.server_address[1]))
end = time.time() + wait
while not srv.done and time.time() < end: srv.handle_request()
PY
  LISTENER=$!
  for _ in $(seq 50); do [[ -s $D/port ]] && break; sleep 0.1; done
  [[ -s $D/port ]] || { say "   the listener didn't start"; return 1; }
}

map_callback() {
  if sudo tailscale serve status --json | jq -e --arg p "$CB_PATH" '[.Web[]?.Handlers // {} | keys[]] | index($p)' >/dev/null; then
    say "   $CB_PATH is already served on 443; not touching it"; return 1
  fi
  MAPPED=1
  sudo tailscale serve --bg --https=443 --set-path="$CB_PATH" "http://127.0.0.1:$(cat "$D/port")$CB_PATH" >/dev/null
  say "   temporary mapping: $CALLBACK_URL → 127.0.0.1:$(cat "$D/port")"
}

wait_callback() {
  while [[ ! -s $D/cb ]] && kill -0 "$LISTENER" 2>/dev/null; do sleep 1; done
  [[ -s $D/cb ]]
}

step "IMDS token for api://AzureADTokenExchange (managed identity $UAMI_CLIENT_ID)"
imds_assertion || { say "   no IMDS token"; exit 1; }
say "   got it: true"; claims "$D/assertion"

step "T1 for kagent/mail ($MAIL_ID): blueprint client_credentials + fmi_path, IMDS token as assertion"
t1_for "$MAIL_ID" || exit 1
claims "$D/t1"

if [[ -n ${LINK_APP_ID:-} ]]; then
  step "link app $LINK_APP_ID: its federated credential (client_credentials for Graph, IMDS token as assertion)"
  post linkcc "$LOGIN/token" \
    --data-urlencode "client_id=$LINK_APP_ID" \
    --data-urlencode "grant_type=client_credentials" \
    --data-urlencode "scope=https://graph.microsoft.com/.default" \
    --data-urlencode "client_assertion_type=$JWT_BEARER" \
    --data-urlencode "client_assertion@$D/assertion" || exit 1
  field linkcc access_token linkcc && claims "$D/linkcc"
  rm -f "$D/linkcc" "$D/linkcc.json"
elif [[ $MODE == preflight ]]; then
  say ""; say "(no LINK_APP_ID in agents.env yet: skipping the link app's credential)"
fi

if [[ $MODE == preflight ]]; then
  step "callback route: temporary serve mapping + one-shot listener, self-test from the VM"
  start_listener && map_callback || exit 1
  sleep 2
  code=$(curl -sS -m 15 -o /dev/null -w '%{http_code}' "$CALLBACK_URL?state=selftest&error=selftest" || echo 000)
  say "   GET $CALLBACK_URL?…error=selftest → HTTP $code"
  if wait_callback && [[ $(jq -r .state "$D/cb") == selftest ]]; then
    say "   listener received it: true"
  else
    say "   listener received it: false"; exit 1
  fi
  step "preflight passed"
  exit 0
fi

# ---------------------------------------------------------------- full check
step "Step 1: the link app ($LINK_APP_ID) as the authorization-code client"
python3 -c 'import secrets; print(secrets.token_urlsafe(64), end="")' >"$D/verifier"
challenge=$(openssl dgst -sha256 -binary "$D/verifier" | basenc --base64url | tr -d '=\n')
state=$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')
start_listener && map_callback || exit 1

authorize=$(python3 - "$LOGIN/authorize" "$LINK_APP_ID" "$CALLBACK_URL" "$BP_SCOPE offline_access openid" "$state" "$challenge" <<'PY'
import sys, urllib.parse
base, cid, redirect, scope, state, challenge = sys.argv[1:]
print(base + "?" + urllib.parse.urlencode({
    "client_id": cid, "response_type": "code", "redirect_uri": redirect, "scope": scope,
    "state": state, "code_challenge": challenge, "code_challenge_method": "S256",
    "prompt": "select_account"}))
PY
)
say ""
say "   Open this in your browser and sign in as the person to link (sam@…):"
say ""
say "   $authorize"
say ""
say "   waiting up to $((WAIT / 60)) minutes for the redirect…"
wait_callback || { say "   no redirect within $WAIT s"; exit 1; }
say "   redirect received: true"
if jq -e '.error' "$D/cb" >/dev/null; then
  jq -r '"   sign-in error: \(.error)", "   \((.error_description // "") | split("\n")[0])"' "$D/cb"; exit 1
fi
[[ $(jq -r .state "$D/cb") == "$state" ]] && say "   state matches: true" || { say "   state matches: false"; exit 1; }
jq -j .code "$D/cb" >"$D/code"; rm -f "$D/cb"

step "Step 1: redeem the code (client_id=link app, client_assertion=IMDS token)"
imds_assertion >/dev/null || { say "   no IMDS token"; exit 1; }
post redeem "$LOGIN/token" \
  --data-urlencode "client_id=$LINK_APP_ID" \
  --data-urlencode "grant_type=authorization_code" \
  --data-urlencode "code@$D/code" \
  --data-urlencode "redirect_uri=$CALLBACK_URL" \
  --data-urlencode "code_verifier@$D/verifier" \
  --data-urlencode "scope=$BP_SCOPE offline_access openid" \
  --data-urlencode "client_assertion_type=$JWT_BEARER" \
  --data-urlencode "client_assertion@$D/assertion" || { say "   RESULT step1: redemption failed"; exit 1; }
rm -f "$D/code" "$D/verifier"
field redeem access_token user_at && say "   access token: true" || say "   access token: false"
field redeem refresh_token rt && say "   refresh token: true" || { say "   refresh token: false"; say "   RESULT step1: no refresh token"; exit 1; }
say "   scope returned: $(jq -r '.scope // "?"' "$D/redeem.json")"
claims "$D/user_at"
rm -f "$D/redeem.json"
say "   RESULT step1: link app redemption returned a refresh token"

step "Step 2: refresh grant (link app, same client assertion) → the person's token for the blueprint"
post refresh "$LOGIN/token" \
  --data-urlencode "client_id=$LINK_APP_ID" \
  --data-urlencode "grant_type=refresh_token" \
  --data-urlencode "refresh_token@$D/rt" \
  --data-urlencode "scope=$BP_SCOPE offline_access" \
  --data-urlencode "client_assertion_type=$JWT_BEARER" \
  --data-urlencode "client_assertion@$D/assertion" || { say "   RESULT step2: refresh failed"; exit 1; }
field refresh access_token user_at && say "   access token: true"
field refresh refresh_token rt2 && say "   new refresh token (rotated): true" || say "   new refresh token (rotated): false"
rm -f "$D/rt" "$D/rt2" "$D/refresh.json"
claims "$D/user_at"
aud=$(python3 -c 'import base64,json,sys; p=open(sys.argv[1]).read().split(".")[1]; print(json.loads(base64.urlsafe_b64decode(p+"="*(-len(p)%4))).get("aud",""))' "$D/user_at")
if [[ $aud == "$BLUEPRINT_APP_ID" || $aud == "api://$BLUEPRINT_APP_ID" ]]; then
  say "   aud is the blueprint: true"
else
  say "   aud is the blueprint: false"; say "   RESULT step2: the person's token isn't for the blueprint"; exit 1
fi

step "Step 2: T1 for kagent/mail"
t1_for "$MAIL_ID" || exit 1

step "Step 2: OBO as the mail agent identity (client_assertion=T1, assertion=the person's token) → Graph"
post obo "$LOGIN/token" \
  --data-urlencode "client_id=$MAIL_ID" \
  --data-urlencode "grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer" \
  --data-urlencode "requested_token_use=on_behalf_of" \
  --data-urlencode "scope=https://graph.microsoft.com/.default" \
  --data-urlencode "assertion@$D/user_at" \
  --data-urlencode "client_assertion_type=$JWT_BEARER" \
  --data-urlencode "client_assertion@$D/t1" || { say "   RESULT step2: OBO failed"; exit 1; }
field obo access_token graph && claims "$D/graph"

step "Step 2: Graph GET /v1.0/me/messages?\$top=1&\$select=subject"
code=$({ printf 'Authorization: Bearer '; cat "$D/graph"; printf '\n'; } |
  curl -sS -m 30 -o /dev/null -w '%{http_code}' -H @- \
    'https://graph.microsoft.com/v1.0/me/messages?$top=1&$select=subject' || echo 000)
say "   HTTP $code"
[[ $code == 200 ]] || { say "   RESULT step2: Graph call failed"; exit 1; }
say "   RESULT step2: refresh → three-step exchange → Graph 200"
step "LINK_CLIENT=link-app works"
