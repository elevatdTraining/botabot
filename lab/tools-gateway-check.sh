#!/usr/bin/env bash
# Tools gateway check: proves the D1 half of the `tools` gateway (lab/cluster/exa.yaml,
# linear.yaml, polygon.yaml) against mocks, without Exa, Linear, Polygon or the broker. It takes
# the gateway objects from those files (Gateway, HTTPRoutes, AgentgatewayBackends,
# AgentgatewayPolicies in agentgateway-system), moves them into a throwaway namespace
# `tools-check`, points them at mocks, runs the cases, and deletes the namespace. Nothing in a real
# namespace is touched.
#
#   mocks pod (python:3.13-alpine, one process)
#     :8080 echo   one MCP server behind three names (echo-exa, echo-linear, echo-polygon);
#                  tools/call answers with the headers it was called with
#     :8081 authz  the broker's tools ext_authz (:8084): "Bearer case-hold" → 403 "needs your
#                  confirmation in Botabot: ...", anything else → 200; records headers and body
#     :8090        what each mock received
#
# Cases:
#   (a) Exa: tools/call web_search_exa with the caller's actor token → ext_authz sees the token
#       and the JSON-RPC body (forwardBody is on); Exa sees no authorization at all, and its key
#       in x-api-key
#   (b) Linear: tools/call PostComment → ext_authz sees the body, asked on /linear/mcp (the
#       broker's deny-by-default Linear route); Linear sees exactly one
#       authorization, its key ("Bearer <key>"), never the actor token
#   (c) a held call (broker 403) → the caller gets the broker's 403 and body; nothing reaches echo
#   (d) Polygon (no D1 gate): no ext_authz call, and polygon-mcp never sees the caller's token
#   (e) a tools/call over forwardBody's 1 MiB from a tainted session ("Bearer case-taint": the mock
#       refuses, as the broker does, a POST whose body it can't read whole) → refused, and nothing
#       reaches Exa; the mock records what ext_authz was given (method, body length)
#   (f) an empty POST body from a tainted session → refused, nothing reaches Exa; a GET (the SSE
#       stream) is not refused by the mock, and reaches ext_authz as a GET
#
# Run from your Mac (kubectl context anvil-lab, or KCTX):  lab/tools-gateway-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
KCTX=${KCTX:-anvil-lab}
kubectl() { command kubectl --context "$KCTX" "$@"; }
export KCTX
export -f kubectl
manifests="lab/cluster/exa.yaml lab/cluster/linear.yaml lab/cluster/polygon.yaml"
for m in $manifests; do [ -f "$m" ] || { echo "tools-gateway-check: $m not found" >&2; exit 1; }; done

# shellcheck disable=SC2086
gateway=$(awk '
  function flush() {
    if (doc ~ /\nkind: (Gateway|HTTPRoute|AgentgatewayBackend|AgentgatewayPolicy)\n/ &&
        doc ~ /\n  namespace: agentgateway-system\n/) printf "---%s", doc
    doc = "\n"
  }
  FNR == 1 { flush() }
  BEGIN { doc = "\n" }
  /^---$/ { flush(); next }
  /^[[:space:]]*#/ { next }
  { doc = doc $0 "\n" }
  END { flush() }' $manifests |
  sed -e 's/namespace: agentgateway-system$/namespace: tools-check/' \
      -e 's|host: mcp\.exa\.ai$|host: echo-exa.tools-check.svc.cluster.local|' \
      -e 's|host: mcp\.linear\.app$|host: echo-linear.tools-check.svc.cluster.local|' \
      -e 's|host: polygon-mcp\.polygon\.svc\.cluster\.local$|host: echo-polygon.tools-check.svc.cluster.local|' \
      -e 's|port: 443$|port: 8080|' \
      -e '/tls: {sni: /d' \
      -e 's|name: ms-broker, namespace: mail, port: 8084|name: authz, namespace: tools-check, port: 8081|')

for want in 'name: exa-taint' 'name: linear-taint' 'name: exa-tools' 'name: linear-tools' 'name: polygon-tools' \
            'forwardBody:' 'host: echo-exa.tools-check.svc.cluster.local' \
            'host: echo-linear.tools-check.svc.cluster.local' 'host: echo-polygon.tools-check.svc.cluster.local' \
            'name: authz, namespace: tools-check, port: 8081'; do
  grep -qF "$want" <<<"$gateway" || { echo "tools-gateway-check: '$want' missing after rewriting" >&2; exit 1; }
done
for never in agentgateway-system mcp.exa.ai mcp.linear.app ms-broker 'polygon.svc' 'tls:'; do
  if grep -qF "$never" <<<"$gateway"; then
    echo "tools-gateway-check: '$never' left after rewriting" >&2; exit 1
  fi
done

GATEWAY_B64=$(base64 <<<"$gateway" | tr -d '\n')
status=0
GATEWAY_B64=$GATEWAY_B64 bash -s <<'REMOTE' || status=$?
set -euo pipefail
ns=tools-check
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
TOOLS = ["web_search_exa", "web_fetch_exa", "PostComment", "CreateIssue", "UpdateIssue", "ListTeams",
         "polygon_previous_close"]
HELD = {"error": "needs your confirmation in Botabot: web_search_exa query=\"x\""}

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
               "host": (self.headers.get("host") or "").split(".")[0]}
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
        if auth == "Bearer case-hold" and "tools/call" in rec["body"]:
            return self.send(403, HELD)
        if auth == "Bearer case-taint":
            # As ms-broker in a tainted session: a POST body it can't read whole is refused.
            if self.command == "POST":
                try:
                    json.loads(rec["body"])
                except ValueError:
                    return self.send(403, {"error": "needs your confirmation in Botabot: unreadable request"})
            if "tools/call" in rec["body"]:
                return self.send(403, HELD)
        self.send(200)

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
            text = json.dumps({"tool": rec["tool"], "host": rec["host"],
                               "authorizations": rec["authorizations"],
                               "x_api_key": rec["headers"].get("x-api-key")})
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

GW = "http://tools.tools-check.svc.cluster.local:8080"
LOGS = "http://127.0.0.1:8090/"
INIT = {"protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "tools-gateway-check", "version": "1"}}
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

def rpc(route, case, method, params=None, mid=1, session=None):
    msg = {"jsonrpc": "2.0", "method": method}
    if mid is not None:
        msg["id"] = mid
    if params is not None:
        msg["params"] = params
    h = {"content-type": "application/json", "accept": "application/json, text/event-stream",
         "authorization": f"Bearer case-{case}"}
    if session:
        h["mcp-session-id"] = session
    req = urllib.request.Request(f"{GW}/{route}/mcp", data=json.dumps(msg).encode(), headers=h, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            status, hdrs, body = r.status, r.headers, r.read().decode()
    except urllib.error.HTTPError as e:
        status, hdrs, body = e.code, e.headers, e.read().decode()
    except OSError as e:
        return 0, None, None, repr(e)
    return status, hdrs.get("mcp-session-id"), parse(body), body

def session(route, case):
    status, sid, _, raw = rpc(route, case, "initialize", INIT)
    if status == 200:
        rpc(route, case, "notifications/initialized", mid=None, session=sid)
    return status, sid, raw

def text_of(msg):
    try:
        return json.loads(msg["result"]["content"][0]["text"])
    except (KeyError, IndexError, TypeError, ValueError):
        return None

def call(route, case, tool, args):
    status, sid, raw = session(route, case)
    if status != 200:
        return status, None, raw
    s, _, msg, raw = rpc(route, case, "tools/call", {"name": tool, "arguments": args}, mid=2, session=sid)
    return s, text_of(msg), raw

deadline = time.time() + 120
while True:
    status, _, raw = session("exa", "ok")
    if status == 200:
        break
    if time.time() > deadline:
        print(f"  FAIL gateway never became ready: last answer {status} {raw[:200]!r}")
        sys.exit(1)
    time.sleep(3)
time.sleep(5)

# (a) Exa
n = len(logs("authz"))
status, got, raw = call("exa", "ok", "web_search_exa", {"query": "tools-gateway-check"})
seen = [r for r in logs("authz")[n:] if "web_search_exa" in r["body"]]
ok_authz = bool(seen) and all(r["headers"].get("authorization") == "Bearer case-ok" for r in seen)
report(status == 200 and ok_authz, "(a) ext_authz sees the actor token and the body (forwardBody on)",
       f"caller {status}; {len(seen)} ext_authz request(s) carried the tools/call body")
report(got is not None and got.get("host") == "echo-exa" and got.get("authorizations") == []
       and got.get("x_api_key") == "exa-check-key",
       "    Exa gets no authorization, only its x-api-key", f"echo saw {got}")

# (b) Linear
n = len(logs("authz"))
status, got, raw = call("linear", "ok", "PostComment", {"issueId": "x", "body": "x"})
seen = [r for r in logs("authz")[n:] if "PostComment" in r["body"]]
report(status == 200 and bool(seen), "(b) ext_authz sees the Linear body", f"caller {status}; {len(seen)} with the body")
report(bool(seen) and all(r["path"] == "/linear/mcp" for r in seen),
       "    ext_authz is asked on /linear/mcp (the broker's Linear route)", f"paths {[r['path'] for r in seen]}")
report(got is not None and got.get("host") == "echo-linear"
       and got.get("authorizations") == ["Bearer linear-check-key"],
       "    Linear gets exactly its key, never the actor token", f"echo saw {got}")

# (c) held
n_echo = len(logs("echo"))
status, sid, _ = session("exa", "hold")
s, _, _, raw = rpc("exa", "hold", "tools/call", {"name": "web_search_exa", "arguments": {"query": "x"}}, mid=2, session=sid)
reached = [r for r in logs("echo")[n_echo:] if r.get("tool")]
report(status == 200 and s == 403 and "needs your confirmation" in raw and not reached,
       "(c) a held call returns the broker's 403 and never reaches Exa",
       f"init {status}, call {s} {raw[:100]!r}, reached echo {len(reached)} time(s)")

# (d) Polygon
n = len(logs("authz"))
status, got, raw = call("polygon", "ok", "polygon_previous_close", {"ticker": "AAPL"})
gated = [r for r in logs("authz")[n:]]
report(status == 200 and got is not None and got.get("host") == "echo-polygon"
       and got.get("authorizations") == [] and not gated,
       "(d) Polygon: no ext_authz, and no caller token reaches polygon-mcp",
       f"caller {status}; echo saw {got}; ext_authz calls {len(gated)}")

# (e) over 1 MiB, tainted
status, sid, _ = session("exa", "ok")
n_echo, n_authz = len(logs("echo")), len(logs("authz"))
big = {"jsonrpc": "2.0", "id": 5, "method": "tools/call",
       "params": {"name": "web_search_exa", "arguments": {"query": "x" * (1100 * 1024)}}}
h = {"content-type": "application/json", "accept": "application/json, text/event-stream",
     "authorization": "Bearer case-taint", "mcp-session-id": sid or ""}
req = urllib.request.Request(f"{GW}/exa/mcp", data=json.dumps(big).encode(), headers=h, method="POST")
try:
    with urllib.request.urlopen(req, timeout=30) as r:
        s_big, raw = r.status, r.read().decode()[:120]
except urllib.error.HTTPError as e:
    s_big, raw = e.code, e.read().decode()[:120]
except OSError as e:
    s_big, raw = 0, repr(e)
reached = [r for r in logs("echo")[n_echo:] if r.get("tool")]
seen = [(r["method"], len(r["body"])) for r in logs("authz")[n_authz:]]
report(s_big not in (0, 200) and not reached,
       "(e) a tools/call over 1 MiB from a tainted session is refused, never reaches Exa",
       f"caller {s_big} {raw!r}; ext_authz given (method, body bytes) {seen}; reached echo {len(reached)}")

# (f) empty POST body, tainted; a GET passes the mock and reaches ext_authz as a GET
n_echo, n_authz = len(logs("echo")), len(logs("authz"))
h = {"content-type": "application/json", "accept": "application/json, text/event-stream",
     "authorization": "Bearer case-taint", "mcp-session-id": sid or ""}
req = urllib.request.Request(f"{GW}/exa/mcp", data=b"", headers=h, method="POST")
try:
    with urllib.request.urlopen(req, timeout=20) as r:
        s_empty = r.status
except urllib.error.HTTPError as e:
    s_empty = e.code
except OSError:
    s_empty = 0
reached = [r for r in logs("echo")[n_echo:] if r["method"] == "POST"]
req = urllib.request.Request(f"{GW}/exa/mcp", headers={"accept": "text/event-stream", "authorization": "Bearer case-taint",
                                                       "mcp-session-id": sid or ""}, method="GET")
try:
    with urllib.request.urlopen(req, timeout=5) as r:
        s_get = r.status
except urllib.error.HTTPError as e:
    s_get = e.code
except OSError:
    s_get = -1
seen = [(r["method"], len(r["body"])) for r in logs("authz")[n_authz:]]
report(s_empty == 403 and not reached and ("POST", 0) in seen,
       "(f) an empty POST body from a tainted session is refused, never reaches Exa",
       f"caller {s_empty}; ext_authz given {seen}; reached echo {len(reached)}")
report(any(m == "GET" for m, _ in seen),
       "    ext_authz sees a GET as a GET (so the broker passes the SSE stream, not an empty POST)",
       f"GET answered {s_get}; ext_authz given {seen}")

print("tools gateway check: all cases passed" if not fails else f"tools gateway check: {fails} FAILED")
sys.exit(1 if fails else 0)
PY

kubectl create namespace "$ns" >/dev/null
kubectl -n "$ns" create secret generic exa-api-key --from-literal=api-key=exa-check-key >/dev/null
kubectl -n "$ns" create secret generic linear-api-key --from-literal=api-key=linear-check-key >/dev/null
kubectl -n "$ns" create configmap mocks --from-file="$dir/mocks.py" --from-file="$dir/check.py" >/dev/null
kubectl apply -f - >/dev/null <<'YAML'
apiVersion: apps/v1
kind: Deployment
metadata: {name: mocks, namespace: tools-check}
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
metadata: {name: echo-exa, namespace: tools-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8080}]}
---
apiVersion: v1
kind: Service
metadata: {name: echo-linear, namespace: tools-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8080}]}
---
apiVersion: v1
kind: Service
metadata: {name: echo-polygon, namespace: tools-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8080}]}
---
apiVersion: v1
kind: Service
metadata: {name: authz, namespace: tools-check}
spec: {selector: {app: mocks}, ports: [{name: http, port: 8081}]}
YAML
base64 -d <<<"$GATEWAY_B64" | kubectl apply -f - | sed 's/^/  applied /'

kubectl -n "$ns" rollout status deploy/mocks --timeout=120s >/dev/null
for _ in $(seq 60); do kubectl -n "$ns" get deploy tools >/dev/null 2>&1 && break; sleep 2; done
kubectl -n "$ns" rollout status deploy/tools --timeout=180s >/dev/null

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

if kubectl get namespace tools-check >/dev/null 2>&1; then
  echo "tools-gateway-check: namespace tools-check still exists" >&2
  status=1
else
  echo "namespace tools-check: deleted"
fi
exit $status
