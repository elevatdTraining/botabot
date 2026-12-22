#!/usr/bin/env bash
# Mail gateway check: proves the gateway half of lab/cluster/mail.yaml against mocks, without
# Entra, Graph, the broker or the connector. It takes the gateway objects from mail.yaml (the
# Gateway, HTTPRoute, AgentgatewayBackend and AgentgatewayPolicies in agentgateway-system), moves
# them into a throwaway namespace `mail-check`, points them at mocks, runs the cases, and deletes
# the namespace. Nothing in agentgateway-system or any other real namespace is touched.
#
#   mocks pod (python:3.13-alpine, one process, three ports)
#     :8080 echo   an MCP server offering list_messages, get_message, search_messages and
#                  list_folders; tools/call answers with the headers it was called with
#     :8081 authz  the broker's ext_authz: "Bearer case-a" → 200 + authorization: Bearer agent-a,
#                  case-b → 200 and no header (the broker never does this), case-d → 200 +
#                  authorization: Bearer agent-d, case-e → 403 "hasn't connected Microsoft 365",
#                  anything else → 401
#     :8090        what each mock received, for the checks
#
# Cases (mail on Agent ID: the broker returns the finished agent token; the gateway exchanges
# nothing):
#   (a) the client sends its actor token plus forged x-user-assertion, x-botabot-caller and
#       x-botabot-session → echo receives exactly one authorization, the broker's, and none of
#       the forged headers; the broker itself never sees them either
#   (b) the broker answers 200 with no authorization → the caller's own Authorization (its actor
#       token) is what reaches the backend: the gateway can't tell it from a Graph token. So
#       mail-mcp sends only Graph-audience tokens to Graph (connectors/mail,
#       a_token_for_anything_but_graph_never_reaches_graph); this case pins the gateway's half,
#       so a change in either direction is seen
#   (c) tools/call list_folders → refused by the gateway ("unknown resource"), never reaches echo
#   (d) tools/call list_messages → echo receives "authorization: Bearer agent-d" and nothing of
#       the caller's (no actor token, no forged value, on any request)
#   (e) broker 403 → the caller gets 403 with the broker's body
#   (f) the allow-list and ext_authz both take effect on the one MCP backend (c and d in one
#       session, and tools/list shows only the three allowed tools)
#   (g) no gateway token exchange is left (no oauthTokenExchange in mail.yaml's gateway objects)
#
# Run from your Mac (kubectl context anvil-lab, or KCTX):  lab/mail-gateway-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
KCTX=${KCTX:-anvil-lab}
kubectl() { command kubectl --context "$KCTX" "$@"; }
export KCTX
export -f kubectl
manifest=lab/cluster/mail.yaml
[ -f "$manifest" ] || { echo "mail-gateway-check: $manifest not found" >&2; exit 1; }

# The gateway objects only (later tasks add workloads and agents to the same file), moved to
# mail-check and pointed at the mocks.
gateway=$(awk '
  function flush() {
    if (doc ~ /\nkind: (Gateway|HTTPRoute|AgentgatewayBackend|AgentgatewayPolicy)\n/ &&
        doc ~ /\n  namespace: agentgateway-system\n/) printf "---%s", doc
    doc = "\n"
  }
  BEGIN { doc = "\n" }
  /^---$/ { flush(); next }
  /^[[:space:]]*#/ { next }      # comments: may name anything
  { doc = doc $0 "\n" }
  END { flush() }' "$manifest" |
  sed -e 's/namespace: agentgateway-system$/namespace: mail-check/' \
      -e 's|host: mail-mcp\.mail\.svc\.cluster\.local$|host: echo.mail-check.svc.cluster.local|' \
      -e 's|name: ms-broker, namespace: mail, port: 8081|name: authz, namespace: mail-check, port: 8081|')

# Every rewrite must have happened, or the check would be testing something other than mail.yaml.
for want in 'kind: Gateway' 'kind: HTTPRoute' 'kind: AgentgatewayBackend' 'name: mail-strip' \
            'name: mail-tools' 'name: mail-extauth' \
            'host: echo.mail-check.svc.cluster.local' \
            'name: authz, namespace: mail-check, port: 8081' 'allowedResponseHeaders: [authorization]'; do
  grep -qF "$want" <<<"$gateway" || { echo "mail-gateway-check: '$want' missing after rewriting $manifest" >&2; exit 1; }
done
# (g) the gateway exchanges nothing: the broker's token is used as is.
for never in agentgateway-system login.microsoftonline.com ms-broker 'mail.svc' '${' \
             oauthTokenExchange 'name: mail-obo'; do
  if grep -qF "$never" <<<"$gateway"; then
    echo "mail-gateway-check: '$never' left after rewriting $manifest" >&2; exit 1
  fi
done

GATEWAY_B64=$(base64 <<<"$gateway" | tr -d '\n')
status=0
GATEWAY_B64=$GATEWAY_B64 bash -s <<'REMOTE' || status=$?
set -euo pipefail
ns=mail-check
dir=$(mktemp -d)
cleanup() {
  kubectl delete namespace "$ns" --wait=true --timeout=180s >/dev/null 2>&1 || true
  rm -rf "$dir"
}
trap cleanup EXIT
if kubectl get namespace "$ns" >/dev/null 2>&1; then
  echo "removing a leftover $ns namespace"
  kubectl delete namespace "$ns" --wait=true --timeout=180s >/dev/null
fi

cat >"$dir/mocks.py" <<'PY'
import json, threading, urllib.parse
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler

LOG = {"authz": [], "echo": []}
LOCK = threading.Lock()
TOOLS = ["list_messages", "get_message", "search_messages", "list_folders"]
FORGED = ("x-user-assertion", "x-botabot-caller", "x-botabot-session")
UNCONNECTED = {"error": "the person hasn't connected Microsoft 365 yet: ask them to choose Connect Microsoft 365 in Botabot"}

class Mock(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    kind = ""

    def log_message(self, fmt, *args):
        pass

    def body(self):
        if self.headers.get("transfer-encoding", "").lower() == "chunked":
            out = b""
            while True:
                size = int(self.rfile.readline().split(b";")[0].strip() or b"0", 16)
                if size == 0:
                    while self.rfile.readline() not in (b"\r\n", b"\n", b""):
                        pass
                    return out.decode()
                out += self.rfile.read(size)
                self.rfile.readline()
        n = int(self.headers.get("content-length") or 0)
        return self.rfile.read(n).decode() if n else ""

    def send(self, code, obj=None, extra=()):
        data = b"" if obj is None else json.dumps(obj).encode()
        self.send_response(code)
        for k, v in extra:
            self.send_header(k, v)
        if obj is not None:
            self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        if data:
            self.wfile.write(data)

    def handle_any(self):
        rec = {"method": self.command, "path": self.path, "body": self.body(),
               "headers": {k.lower(): v for k, v in self.headers.items()},
               "authorizations": self.headers.get_all("authorization") or []}
        if self.kind in LOG:
            with LOCK:
                LOG[self.kind].append(rec)
        getattr(self, "on_" + self.kind)(rec)

    do_GET = do_POST = do_DELETE = handle_any

    def on_logs(self, rec):
        with LOCK:
            self.send(200, LOG)

    def on_authz(self, rec):
        auth = rec["headers"].get("authorization", "")
        case = auth[len("Bearer case-"):] if auth.startswith("Bearer case-") else None
        if case in ("a", "d"):
            self.send(200, extra=[("authorization", "Bearer agent-" + case)])
        elif case == "b":
            self.send(200)
        elif case == "e":
            self.send(403, UNCONNECTED)
        else:
            self.send(401, {"error": "no session identity on this request"})

    def on_echo(self, rec):
        if self.command == "GET":
            return self.send(405)
        if self.command == "DELETE":
            return self.send(200)
        msg = json.loads(rec["body"] or "{}")
        rec["rpc"] = msg.get("method")
        if "id" not in msg:
            return self.send(202)
        method, mid = msg.get("method"), msg["id"]
        if method == "initialize":
            ver = (msg.get("params") or {}).get("protocolVersion", "2025-06-18")
            return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": ver, "capabilities": {"tools": {}},
                "serverInfo": {"name": "echo", "version": "0"}}},
                extra=[("mcp-session-id", "echo-session")])
        if method == "tools/list":
            return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {"tools": [
                {"name": t, "description": t, "inputSchema": {"type": "object", "properties": {}}}
                for t in TOOLS]}})
        if method == "tools/call":
            name = (msg.get("params") or {}).get("name")
            rec["tool"] = name
            h = rec["headers"]
            text = json.dumps({"tool": name, "authorizations": rec["authorizations"],
                               "forged": sorted(k for k in h if k in FORGED)})
            return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": text}]}})
        if method == "ping":
            return self.send(200, {"jsonrpc": "2.0", "id": mid, "result": {}})
        self.send(200, {"jsonrpc": "2.0", "id": mid,
                        "error": {"code": -32601, "message": "method not found"}})

servers = [ThreadingHTTPServer(("0.0.0.0", port), type(kind, (Mock,), {"kind": kind}))
           for kind, port in (("echo", 8080), ("authz", 8081), ("logs", 8090))]
for s in servers[1:]:
    threading.Thread(target=s.serve_forever, daemon=True).start()
servers[0].serve_forever()
PY

cat >"$dir/check.py" <<'PY'
import json, sys, time, urllib.error, urllib.parse, urllib.request

GW = "http://mail.mail-check.svc.cluster.local:8080/mail/mcp"
LOGS = "http://127.0.0.1:8090/"
ALLOWED = {"get_message", "list_messages", "search_messages"}
INIT = {"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "mail-gateway-check", "version": "1"}}
fails = 0

def report(ok, name, detail):
    global fails
    print(f"  {'ok  ' if ok else 'FAIL'} {name}: {detail}")
    fails += 0 if ok else 1

def logs(kind):
    return json.load(urllib.request.urlopen(LOGS, timeout=10))[kind]

def parse(body):
    try:
        return json.loads(body)
    except ValueError:
        pass
    msgs = []
    for line in body.splitlines():
        if line.startswith("data:"):
            try:
                msgs.append(json.loads(line[5:].strip()))
            except ValueError:
                pass
    for m in reversed(msgs):
        if "id" in m:
            return m
    return msgs[-1] if msgs else None

def rpc(case, method, params=None, mid=1, session=None, forged=True):
    msg = {"jsonrpc": "2.0", "method": method}
    if mid is not None:
        msg["id"] = mid
    if params is not None:
        msg["params"] = params
    h = {"content-type": "application/json", "accept": "application/json, text/event-stream",
         "authorization": f"Bearer case-{case}"}
    if forged:
        h.update({"x-user-assertion": "forged", "x-botabot-caller": "kagent/forged",
                  "x-botabot-session": "forged"})
    if session:
        h["mcp-session-id"] = session
    req = urllib.request.Request(GW, data=json.dumps(msg).encode(), headers=h, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            status, hdrs, body = r.status, r.headers, r.read().decode()
    except urllib.error.HTTPError as e:
        status, hdrs, body = e.code, e.headers, e.read().decode()
    except OSError as e:
        return 0, None, None, repr(e)
    return status, hdrs.get("mcp-session-id"), parse(body), body

def open_session(case):
    status, sid, msg, raw = rpc(case, "initialize", INIT)
    if status == 200:
        rpc(case, "notifications/initialized", mid=None, session=sid)
    return status, sid, msg, raw

def text_of(msg):
    try:
        return json.loads(msg["result"]["content"][0]["text"])
    except (KeyError, IndexError, TypeError, ValueError):
        return None

# The gateway is ready once the route answers with the broker's refusal (route + ext_authz).
deadline = time.time() + 120
while True:
    status, _, _, raw = rpc("e", "initialize", INIT, forged=False)
    if status == 403:
        break
    if time.time() > deadline:
        print(f"  FAIL gateway never became ready: last answer {status} {raw[:200]!r}")
        sys.exit(1)
    time.sleep(3)
time.sleep(5)  # let the backend policies land too

FORGED = ("x-user-assertion", "x-botabot-caller", "x-botabot-session")

# (a) the broker's token replaces the caller's; forged headers reach neither the broker nor echo
n_echo, n_authz = len(logs("echo")), len(logs("authz"))
status, sid, msg, raw = open_session("a")
_, _, msg, _ = rpc("a", "tools/call", {"name": "get_message", "arguments": {"id": "x"}}, mid=2, session=sid)
got = text_of(msg)
authz_saw = sorted({k for r in logs("authz")[n_authz:] for k in r["headers"] if k in FORGED})
echo_new = logs("echo")[n_echo:]
echo_auth = sorted({a for r in echo_new for a in r["authorizations"]})
multi = [r["authorizations"] for r in echo_new if len(r["authorizations"]) != 1]
echo_forged = sorted({k for r in echo_new for k in r["headers"] if k in FORGED})
report(status == 200 and got is not None and got.get("authorizations") == ["Bearer agent-a"]
       and echo_auth == ["Bearer agent-a"] and not multi and not echo_forged and not authz_saw,
       "(a) the broker's authorization replaces the caller's; forged x- headers are stripped",
       f"caller {status}; echo saw authorization {echo_auth} ({len(multi)} request(s) without exactly one), "
       f"forged {echo_forged}; the broker saw forged {authz_saw}")

# (b) the broker answers 200 without a token: the caller's own Authorization passes through
n_echo = len(logs("echo"))
status, sid, msg, raw = open_session("b")
_, _, msg, _ = rpc("b", "tools/call", {"name": "list_messages", "arguments": {}}, mid=2, session=sid)
got = text_of(msg)
echo_b = logs("echo")[n_echo:]
auth_b = sorted({a for r in echo_b for a in r["authorizations"]})
forged_b = sorted({k for r in echo_b for k in r["headers"] if k in FORGED})
report(status == 200 and auth_b == ["Bearer case-b"] and not forged_b,
       "(b) broker 200 without a token: only the caller's own token passes (mail-mcp refuses it)",
       f"caller {status}; echo saw authorization {auth_b}, forged {forged_b}")

# (e) the broker's refusal reaches the caller as it is
status, _, _, raw = rpc("e", "initialize", INIT)
report(status == 403 and "hasn't connected Microsoft 365" in raw, "(e) broker 403 reaches the caller",
       f"caller {status}, body {raw[:160]!r}")

# (c), (d), (f): one session, both backend policies
status, sid, msg, raw = open_session("d")
report(status == 200, "    session for (c)(d)", f"initialize {status} {raw[:120]!r}")
_, _, msg, raw = rpc("d", "tools/list", {}, mid=2, session=sid)
names = sorted(t["name"] for t in ((msg or {}).get("result") or {}).get("tools", []))
listed_ok = set(names) == ALLOWED
report(listed_ok, "    tools/list shows only the allowed tools", f"{names}")

n_echo = len(logs("echo"))
_, _, msg, raw = rpc("d", "tools/call", {"name": "list_folders", "arguments": {}}, mid=3, session=sid)
reached = [r for r in logs("echo")[n_echo:] if r.get("tool") == "list_folders"]
c_ok = "unknown resource" in raw and not reached
report(c_ok, "(c) list_folders is refused at the gateway",
       f"answer {raw[:160]!r}, reached echo {len(reached)} time(s)")

_, _, msg, raw = rpc("d", "tools/call", {"name": "list_messages", "arguments": {}}, mid=4, session=sid)
got = text_of(msg)
d_call = got is not None and got.get("tool") == "list_messages" \
    and got.get("authorizations") == ["Bearer agent-d"] and not got.get("forged")
echo = [r for r in logs("echo") if "Bearer case-b" not in r["authorizations"]]
leaked = [k for r in echo for k in r["headers"] if k in FORGED]
bad_auth = [a for r in echo for a in r["authorizations"] if not a.startswith("Bearer agent-")]
bad_auth += [r["authorizations"] for r in echo if len(r["authorizations"]) != 1]
d_ok = d_call and not leaked and not bad_auth
report(d_ok, "(d) list_messages reaches echo with only the broker's token",
       f"echo saw {got}; across {len(echo)} echo requests: {len(leaked)} forged header(s), "
       f"{len(bad_auth)} authorization(s) not exactly one broker token")

report(c_ok and d_ok and listed_ok, "(f) allow-list and ext_authz both apply to the one MCP backend",
       "c, d and tools/list in one session")

print("mail gateway check: all cases passed" if not fails else f"mail gateway check: {fails} FAILED")
sys.exit(1 if fails else 0)
PY

kubectl create namespace "$ns" >/dev/null
kubectl -n "$ns" create configmap mocks --from-file="$dir/mocks.py" --from-file="$dir/check.py" >/dev/null
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: {name: mocks, namespace: mail-check}
spec:
  replicas: 1
  selector: {matchLabels: {app: mocks}}
  template:
    metadata: {labels: {app: mocks}}
    spec:
      automountServiceAccountToken: false
      securityContext: {runAsNonRoot: true, runAsUser: 65532, seccompProfile: {type: RuntimeDefault}}
      containers:
        - name: mocks
          image: python:3.13-alpine
          imagePullPolicy: IfNotPresent
          command: [python, -u, /mocks/mocks.py]
          env: [{name: PYTHONDONTWRITEBYTECODE, value: "1"}]
          readinessProbe: {tcpSocket: {port: 8080}}
          securityContext:
            allowPrivilegeEscalation: false
            readOnlyRootFilesystem: true
            capabilities: {drop: [ALL]}
          volumeMounts: [{name: mocks, mountPath: /mocks}]
      volumes: [{name: mocks, configMap: {name: mocks}}]
---
apiVersion: v1
kind: Service
metadata: {name: echo, namespace: mail-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8080}]}
---
apiVersion: v1
kind: Service
metadata: {name: authz, namespace: mail-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8081}]}
YAML
base64 -d <<<"$GATEWAY_B64" | kubectl apply -f - | sed 's/^/  applied /'

kubectl -n "$ns" rollout status deploy/mocks --timeout=120s >/dev/null
for _ in $(seq 60); do kubectl -n "$ns" get deploy mail >/dev/null 2>&1 && break; sleep 2; done
kubectl -n "$ns" rollout status deploy/mail --timeout=180s >/dev/null

# Every policy must be accepted and attached, or a passing case could be passing by accident.
for _ in $(seq 30); do
  bad=$(kubectl -n "$ns" get agentgatewaypolicy -o json | jq -r '.items[]
    | select([.status.ancestors[]?.conditions[]? | select(.type == "Accepted" or .type == "Attached") | .status]
             | (length < 2 or any(. != "True")))
    | .metadata.name')
  [ -z "$bad" ] && break
  sleep 2
done
if [ -n "$bad" ]; then
  echo "  FAIL policies not accepted and attached: $bad"
  kubectl -n "$ns" get agentgatewaypolicy -o json | jq -c '.items[] | {name: .metadata.name, status: .status}'
  exit 1
fi
echo "  ok   policies accepted and attached: $(kubectl -n "$ns" get agentgatewaypolicy -o name | sed 's|.*/||' | tr '\n' ' ')"

kubectl -n "$ns" exec deploy/mocks -- python -u /mocks/check.py
REMOTE

# The throwaway namespace must be gone, whatever happened above.
if kubectl get namespace mail-check >/dev/null 2>&1; then
  echo "mail-gateway-check: namespace mail-check still exists" >&2
  status=1
else
  echo "namespace mail-check: deleted"
fi
exit $status
