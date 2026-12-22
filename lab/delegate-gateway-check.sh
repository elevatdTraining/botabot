#!/usr/bin/env bash
# Delegate gateway check: proves the gateway half of lab/cluster/delegate.yaml against mocks,
# without the broker, delegate-mcp or kagent. It takes the gateway objects from delegate.yaml (the
# Gateway, HTTPRoute, AgentgatewayBackend and AgentgatewayPolicies in agentgateway-system), moves
# them into a throwaway namespace `delegate-check`, points them at mocks, runs the cases, and
# deletes the namespace. Nothing in a real namespace is touched.
#
#   mocks pod (python:3.13-alpine, one process)
#     :8080 echo   an MCP server offering ask_agent and other_tool (in place of delegate-mcp);
#                  tools/call answers with the headers it was called with
#     :8081 authz  the broker's delegate ext_authz (:8082): "Bearer case-a" → 200 +
#                  authorization: Bearer agent-a, x-botabot-caller: kagent/assistant,
#                  x-botabot-session: s-a; case-b → 200 and no headers (the broker never does
#                  this); case-c → 403 "kagent/x may not use delegate"; anything else → 401.
#                  Records what it received
#     :8090        what each mock received
#
# Cases:
#   (a) the caller sends its actor token plus forged x-botabot-caller, x-botabot-session and
#       x-user-assertion → echo receives exactly one authorization (the broker's agent token)
#       and exactly the broker's caller and session, never a forged value; the broker never
#       sees the forged headers either
#   (b) the broker answers 200 with no headers → forged x-botabot-caller and x-botabot-session
#       still never reach echo (delegate-mcp then refuses: no caller)
#   (c) broker 403 → the caller gets 403 with the broker's body; nothing reaches echo
#   (d) tools/call other_tool → refused by the gateway ("unknown resource"), never reaches echo
#
# Run from your Mac (kubectl context anvil-lab, or KCTX):  lab/delegate-gateway-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
KCTX=${KCTX:-anvil-lab}
kubectl() { command kubectl --context "$KCTX" "$@"; }
export KCTX
export -f kubectl
manifest=lab/cluster/delegate.yaml
[ -f "$manifest" ] || { echo "delegate-gateway-check: $manifest not found" >&2; exit 1; }

gateway=$(awk '
  function flush() {
    if (doc ~ /\nkind: (Gateway|HTTPRoute|AgentgatewayBackend|AgentgatewayPolicy)\n/ &&
        doc ~ /\n  namespace: agentgateway-system\n/) printf "---%s", doc
    doc = "\n"
  }
  BEGIN { doc = "\n" }
  /^---$/ { flush(); next }
  /^[[:space:]]*#/ { next }
  { doc = doc $0 "\n" }
  END { flush() }' "$manifest" |
  sed -e 's/namespace: agentgateway-system$/namespace: delegate-check/' \
      -e 's|host: delegate-mcp\.delegate\.svc\.cluster\.local$|host: echo.delegate-check.svc.cluster.local|' \
      -e 's|name: ms-broker, namespace: mail, port: 8082|name: authz, namespace: delegate-check, port: 8081|')

for want in 'kind: Gateway' 'kind: HTTPRoute' 'kind: AgentgatewayBackend' 'name: delegate-strip' \
            'name: delegate-tools' 'name: delegate-extauth' \
            'host: echo.delegate-check.svc.cluster.local' \
            'name: authz, namespace: delegate-check, port: 8081' \
            'remove: [x-user-assertion, x-botabot-caller, x-botabot-session]'; do
  grep -qF "$want" <<<"$gateway" || { echo "delegate-gateway-check: '$want' missing after rewriting $manifest" >&2; exit 1; }
done
for never in agentgateway-system ms-broker 'delegate.svc' '${'; do
  if grep -qF "$never" <<<"$gateway"; then
    echo "delegate-gateway-check: '$never' left after rewriting $manifest" >&2; exit 1
  fi
done

GATEWAY_B64=$(base64 <<<"$gateway" | tr -d '\n')
status=0
GATEWAY_B64=$GATEWAY_B64 bash -s <<'REMOTE' || status=$?
set -euo pipefail
ns=delegate-check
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
import json, threading
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler

LOG = {"authz": [], "echo": []}
LOCK = threading.Lock()
TOOLS = ["ask_agent", "other_tool"]
REFUSED = {"error": "kagent/x may not use delegate"}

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
               "authorizations": self.headers.get_all("authorization") or [],
               "callers": self.headers.get_all("x-botabot-caller") or [],
               "sessions": self.headers.get_all("x-botabot-session") or [],
               "assertions": self.headers.get_all("x-user-assertion") or []}
        if self.kind in LOG:
            with LOCK:
                LOG[self.kind].append(rec)
        getattr(self, "on_" + self.kind)(rec)

    do_GET = do_POST = do_DELETE = handle_any

    def on_logs(self, rec):
        with LOCK:
            self.send(200, LOG)

    def on_authz(self, rec):
        auth = rec["headers"].get("authorization")
        if auth == "Bearer case-a":
            return self.send(200, extra=[("authorization", "Bearer agent-a"),
                                         ("x-botabot-caller", "kagent/assistant"),
                                         ("x-botabot-session", "s-a")])
        if auth == "Bearer case-b":
            return self.send(200)
        if auth == "Bearer case-c":
            return self.send(403, REFUSED)
        self.send(401, {"error": "no session identity"})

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
            rec["tool"] = (msg.get("params") or {}).get("name")
            text = json.dumps({"tool": rec["tool"], "authorizations": rec["authorizations"],
                               "callers": rec["callers"], "sessions": rec["sessions"],
                               "assertions": rec["assertions"]})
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
import json, sys, time, urllib.error, urllib.request

GW = "http://delegate.delegate-check.svc.cluster.local:8080/delegate/mcp"
LOGS = "http://127.0.0.1:8090/"
INIT = {"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "delegate-gateway-check", "version": "1"}}
FORGED = {"x-botabot-caller": "kagent/forged", "x-botabot-session": "forged-session",
          "x-user-assertion": "forged-assertion"}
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

def rpc(case, method, params=None, mid=1, session=None):
    msg = {"jsonrpc": "2.0", "method": method}
    if mid is not None:
        msg["id"] = mid
    if params is not None:
        msg["params"] = params
    h = {"content-type": "application/json", "accept": "application/json, text/event-stream",
         "authorization": f"Bearer case-{case}", **FORGED}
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

def session(case):
    status, sid, _, raw = rpc(case, "initialize", INIT)
    if status == 200:
        rpc(case, "notifications/initialized", mid=None, session=sid)
    return status, sid, raw

def text_of(msg):
    try:
        return json.loads(msg["result"]["content"][0]["text"])
    except (KeyError, IndexError, TypeError, ValueError):
        return None

def call(case, tool):
    status, sid, raw = session(case)
    if status != 200:
        return status, None, raw
    s, _, msg, raw = rpc(case, "tools/call", {"name": tool, "arguments": {"agent": "kagent/mail", "task": "x"}},
                         mid=2, session=sid)
    return s, (text_of(msg) if s == 200 else None), raw

deadline = time.time() + 120
while True:
    status, _, raw = session("a")
    if status == 200:
        break
    if time.time() > deadline:
        print(f"  FAIL gateway never became ready: last answer {status} {raw[:200]!r}")
        sys.exit(1)
    time.sleep(3)
time.sleep(5)

# (a)
n = len(logs("authz"))
status, got, raw = call("a", "ask_agent")
seen = logs("authz")[n:]
leaked = [k for r in seen for k in FORGED if k in r["headers"]]
report(status == 200 and got is not None and got.get("authorizations") == ["Bearer agent-a"]
       and got.get("callers") == ["kagent/assistant"] and got.get("sessions") == ["s-a"]
       and got.get("assertions") == [],
       "(a) forged caller, session and assertion stripped; only the broker's reach delegate-mcp",
       f"caller {status}; echo saw {got}")
report(bool(seen) and not leaked and all(r["headers"].get("authorization") == "Bearer case-a" for r in seen),
       "    the broker sees the actor token and none of the forged headers",
       f"{len(seen)} ext_authz request(s); forged headers seen: {sorted(set(leaked)) or 'none'}")

# (b)
status, got, raw = call("b", "ask_agent")
report(status == 200 and got is not None and got.get("callers") == [] and got.get("sessions") == []
       and got.get("assertions") == [],
       "(b) broker 200 with no headers: still no forged caller or session",
       f"caller {status}; echo saw {got}")

# (c)
n_echo = len(logs("echo"))
status, sid, raw = session("c")
reached = logs("echo")[n_echo:]
report(status == 403 and "may not use delegate" in raw and not reached,
       "(c) broker 403 reaches the caller; nothing reaches delegate-mcp",
       f"init {status} {raw[:100]!r}, reached echo {len(reached)} time(s)")

# (d)
n_echo = len(logs("echo"))
status, got, raw = call("a", "other_tool")
reached = [r for r in logs("echo")[n_echo:] if r.get("tool") == "other_tool"]
report("unknown resource" in raw and not reached,
       "(d) other_tool refused by the gateway, never reaches delegate-mcp",
       f"caller {status} {raw[:100]!r}, reached echo {len(reached)} time(s)")

print("delegate gateway check: all cases passed" if not fails else f"delegate gateway check: {fails} FAILED")
sys.exit(1 if fails else 0)
PY

kubectl create namespace "$ns" >/dev/null
kubectl -n "$ns" create configmap mocks --from-file="$dir/mocks.py" --from-file="$dir/check.py" >/dev/null
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: {name: mocks, namespace: delegate-check}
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
metadata: {name: echo, namespace: delegate-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8080}]}
---
apiVersion: v1
kind: Service
metadata: {name: authz, namespace: delegate-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8081}]}
YAML
base64 -d <<<"$GATEWAY_B64" | kubectl apply -f - | sed 's/^/  applied /'

kubectl -n "$ns" rollout status deploy/mocks --timeout=120s >/dev/null
for _ in $(seq 60); do kubectl -n "$ns" get deploy delegate >/dev/null 2>&1 && break; sleep 2; done
kubectl -n "$ns" rollout status deploy/delegate --timeout=180s >/dev/null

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
  exit 1
fi
echo "  ok   policies accepted and attached: $(kubectl -n "$ns" get agentgatewaypolicy -o name | sed 's|.*/||' | tr '\n' ' ')"

kubectl -n "$ns" exec deploy/mocks -- python -u /mocks/check.py
REMOTE

if kubectl get namespace delegate-check >/dev/null 2>&1; then
  echo "delegate-gateway-check: namespace delegate-check still exists" >&2
  status=1
else
  echo "namespace delegate-check: deleted"
fi
exit $status
