#!/usr/bin/env python3
"""Writes lab/cluster/egress.yaml: no internet from the cluster except named pods.

Reads the VPC's ranges from lab/out/eks.json (run lab/cluster/eks-values.sh first)."""
import ipaddress, json, pathlib, sys

here = pathlib.Path(__file__).parent

# Botabot's namespaces: each gets a default-deny egress policy below. The platform's namespaces
# (kube-system, kube-public, kube-node-lease, spire-*, cert-manager) belong to the anvil platform and
# are neither policed nor reachable from here (see UNPOLICED). podcertificate-controller-system is
# Substrate's, but we policed it on kind and it needs only the API server, so it stays.
NAMESPACES = ["agentgateway-system", "ate-system", "attic", "attic-push", "charts", "default", "delegate", "events", "git-broker",
              "kagent", "llm-guard", "mail", "meter", "podcertificate-controller-system", "polygon", "tailscale"]
UNPOLICED = ["cert-manager", "kube-node-lease", "kube-public", "kube-system", "spire-mgmt", "spire-server",
             "spire-system"]
if "--list-namespaces" in sys.argv:
    print("\n".join(NAMESPACES))
    sys.exit(0)
# The VPC's ranges, from lab/cluster/eks-values.sh (kubectl and tofu output, read-only).
EKS = json.loads((here / ".." / "out" / "eks.json").read_text())

# "In-cluster" is an allowlist of destinations, not a range of addresses (pods take VPC addresses
# from the node subnets, next to the node, the VPC's resolver and its interface endpoints, so a
# subnet rule would admit all of them, and whatever lands there later):
#   - the pods of Botabot's namespaces, by namespaceSelector (the policy agent keeps live pod IPs);
#   - DNS: CoreDNS in kube-system, port 53 only;
#   - Services need no rule of their own: for every namespaceSelector peer the AWS network policy
#     controller also admits the ClusterIPs of the (non-headless) Services in the selected
#     namespaces that match the peer's podSelector, and CoreDNS's. So Service addresses are open
#     exactly where the pods are, and a Service in spire-server or cert-manager is not. No rule
#     names the Service CIDR (verify after apply: head comment);
#   - the Kubernetes API, 443 only: the kubernetes Service and the EKS control plane's ENIs.
# Nothing else in the node subnet, the node itself included, is reachable.
API_SERVICE = EKS["api_service_ip"] + "/32" if "api_service_ip" in EKS else None
API_ENDPOINTS = [ip + "/32" for ip in EKS.get("api_endpoint_ips", [])]
ENDPOINT_IPS = {svc: [ip + "/32" for ip in ips] for svc, ips in EKS.get("endpoint_ips", {}).items()}
HTTPS = [{"protocol": "TCP", "port": 443}]
PUBLIC = {"cidr": "0.0.0.0/0", "except": ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
          "169.254.0.0/16", "100.64.0.0/10"]}  # private ranges (the VPC), link-local (IMDS, Pod Identity), tailnet
# EKS Pod Identity's agent: the one link-local address a pod with a Pod Identity association needs.
# 169.254.169.254 (IMDS) stays refused for everyone: PUBLIC excludes 169.254.0.0/16, and anvil's
# deny-instance-metadata ClusterNetworkPolicy drops it whatever a namespace policy says.
POD_IDENTITY_IP = "169.254.170.23/32"
POD_IDENTITY = {"to": [{"ipBlock": {"cidr": POD_IDENTITY_IP}}], "ports": [{"protocol": "TCP", "port": 80}]}
def pods(ns, labels):
    return {"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": ns}},
            "podSelector": {"matchLabels": labels}}
DNS = {"to": [pods("kube-system", {"k8s-app": "kube-dns"})],
       "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]}
API = [{"to": [{"ipBlock": {"cidr": API_SERVICE}}] + [{"ipBlock": {"cidr": a}} for a in API_ENDPOINTS], "ports": HTTPS}] if API_SERVICE else []
IN_CLUSTER = [DNS,
              {"to": [{"namespaceSelector": {"matchExpressions": [
                  {"key": "kubernetes.io/metadata.name", "operator": "In", "values": NAMESPACES}]}}]},
              ] + API
# Namespaces whose in-cluster reach is narrower than IN_CLUSTER: (namespace, egress rules).
NARROW = {
    # delegate-mcp: the kagent gateway (A2A as the person), the broker's taint API, and the
    # Kubernetes API (its child conversations' ConfigMaps; the Service IP and, after DNAT, the
    # control plane's ENIs on 443), nothing else.
    "delegate": [DNS,
                 {"to": [pods("agentgateway-system", {"gateway.networking.k8s.io/gateway-name": "kagent"})],
                  "ports": [{"protocol": "TCP", "port": 8083}]},
                 {"to": [pods("mail", {"app": "ms-broker"})], "ports": [{"protocol": "TCP", "port": 8083}]},
                 *API,
                 # meter's internal port: one report per new child conversation (meter.yaml).
                 {"to": [pods("meter", {"app": "meter"})], "ports": [{"protocol": "TCP", "port": 9102}]}],
    # meter (and namer, namer.yaml): only the kagent gateway (ownership checks with the caller's
    # own token). namer's extra reach (the llm gateway's namer route, meter :9102) is its own
    # policy in namer.yaml, for that pod only.
    # attic-push (lab/attic/push-job.yaml): the trusted builder's Job. Attic on its port and
    # nothing else in the cluster (no API server: its token isn't mounted); the internet on 443 for
    # the build is its own policy below.
    "attic-push": [DNS,
                   {"to": [pods("attic", {"app": "attic"})], "ports": [{"protocol": "TCP", "port": 8080}]}],
    "meter": [DNS,
              {"to": [pods("agentgateway-system", {"gateway.networking.k8s.io/gateway-name": "kagent"})],
               "ports": [{"protocol": "TCP", "port": 8083}]}],
    # events (events.yaml): DNS only in the cluster. The event broker's only other reach is AWS,
    # below (AWS_ONLY): it calls nothing in the cluster, the kagent gateway calls it.
    "events": [DNS],
}
# Namespaces with no egress at all, not even DNS: only the default deny. attic (lab/attic) serves
# from local storage and dials nothing. charts-mcp (charts.yaml)
# only answers the tools gateway; it never dials anything.
NO_EGRESS = {"attic", "charts"}
# (namespace, pod selector, ports, extra egress rules)
INTERNET = [
    ("agentgateway-system", {}, HTTPS, []),
    ("polygon", {"matchLabels": {"app": "polygon-mcp"}}, HTTPS, []),
    ("git-broker", {"matchLabels": {"app": "git-broker"}}, HTTPS, []),
    ("mail", {"matchExpressions": [{"key": "app", "operator": "In", "values": ["mail-mcp", "ms-broker"]}]},
     HTTPS, []),
    # atelet pulls runtime images itself: ECR through the VPC's interface endpoints (the carved-out
    # ecr.api and ecr.dkr addresses; layers come from S3, public addresses through the gateway
    # endpoint) and keeps snapshots in S3. Credentials: Pod Identity.
    ("ate-system", {"matchLabels": {"app": "atelet"}}, HTTPS,
     [POD_IDENTITY,
      {"to": [{"ipBlock": {"cidr": ip}} for svc in ("ecr.api", "ecr.dkr") for ip in ENDPOINT_IPS[svc]],
       "ports": HTTPS}]),
    # The API server keeps its state in S3 (Pod Identity again).
    ("ate-system", {"matchLabels": {"app": "ate-api-server"}}, HTTPS, [POD_IDENTITY]),
    # The builder fetches sources and substitutes from cache.nixos.org and GitHub (HTTPS only).
    ("attic-push", {"matchLabels": {"app": "attic-push"}}, HTTPS, []),
    ("tailscale", {}, HTTPS + [{"protocol": "TCP", "port": 80}, {"protocol": "UDP", "port": 3478},
                               {"protocol": "UDP", "port": 41641}], []),
]

# Pods that reach AWS through the VPC's interface endpoints and nothing on the internet:
# (namespace, app label, extra egress rules). Named egress-aws-<app>.
#   events/event-broker: SQS through its interface endpoint (private DNS on, so
#   sqs.us-east-2.amazonaws.com resolves to the endpoint's ENI, TCP 443 only) and its credentials
#   from Pod Identity's agent (169.254.170.23:80; the agent itself calls eks-auth, not the pod).
AWS_ONLY = [
    ("events", "event-broker",
     [POD_IDENTITY, {"to": [{"ipBlock": {"cidr": ip}} for ip in ENDPOINT_IPS["sqs"]], "ports": HTTPS}]),
]


def np(name, ns, selector, egress=None):
    spec = {"podSelector": selector, "policyTypes": ["Egress"]}
    if egress is not None:
        spec["egress"] = egress
    return {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
            "metadata": {"name": name, "namespace": ns, "labels": {"botabot.dev/policy": "egress"}},
            "spec": spec}

def render():
    docs = []
    for ns in NAMESPACES:
        docs.append(np("egress-default-deny", ns, {}))
        if ns in NO_EGRESS:
            continue
        docs.append(np("egress-in-cluster", ns, {}, NARROW.get(ns, IN_CLUSTER)))
    seen = set()
    for ns, sel, ports, extra in INTERNET:
        rules = [{"to": [{"ipBlock": PUBLIC}], "ports": ports}] + extra
        # Named by the pods it applies to, so list order never renames a policy.
        ml = sel.get("matchLabels", {}) if sel else {}
        if ml:
            who = "-".join(ml.values())
        elif sel:
            who = "-".join(v for e in sel["matchExpressions"] for v in e["values"])
        else:
            who = "all"
        name = f"egress-internet-{who}"
        assert (ns, name) not in seen, (ns, name)
        seen.add((ns, name))
        docs.append(np(name, ns, sel, rules))
    for ns, app, rules in AWS_ONLY:
        name = f"egress-aws-{app}"
        assert (ns, name) not in seen, (ns, name)
        seen.add((ns, name))
        docs.append(np(name, ns, {"matchLabels": {"app": app}}, rules))
    return docs


def to_yaml(docs):
    return (here / "egress.head").read_text() + "".join("---\n" + json.dumps(d) + "\n" for d in docs)


def peers(doc):
    for rule in doc["spec"].get("egress", []):
        for peer in rule["to"]:
            yield peer


def check(docs):
    """Invariants of the isolation boundary. Raises AssertionError."""
    node_nets = [ipaddress.ip_network(c) for c in EKS["node_subnet_cidrs"]]
    platform = set(UNPOLICED)
    pod_identity_ok = {("ate-system", "atelet"), ("ate-system", "ate-api-server"), ("events", "event-broker")}
    https = [{"protocol": "TCP", "port": 443}]
    all_ecr = sum((ENDPOINT_IPS[k] for k in ("ecr.api", "ecr.dkr")), [])
    sqs = ENDPOINT_IPS["sqs"]
    for d in docs:
        ns, name = d["metadata"]["namespace"], d["metadata"]["name"]
        assert ns in NAMESPACES and ns not in platform, f"policy in a platform namespace: {ns}/{name}"
        for rule in d["spec"].get("egress", []):
            # A rule without `to` (or with an empty one) allows every destination.
            assert rule.get("to"), f"{ns}/{name}: egress rule with no destination"
            for peer in rule["to"]:
                block = peer.get("ipBlock")
                if block:
                    net = ipaddress.ip_network(block["cidr"])
                    assert net.version == 4
                    if net.prefixlen == 0:  # the internet: private ranges, link-local and the tailnet excepted
                        exc = set(block.get("except", []))
                        want = {"10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16"}
                        assert want <= exc, f"{ns}/{name}: PUBLIC lost an except {sorted(want - exc)}"
                        continue
                    assert net.prefixlen == 32, f"{ns}/{name}: ipBlock range {net} (the Service CIDR and node subnets included)"
                    assert str(net.network_address) != "169.254.169.254", f"{ns}/{name} names IMDS"
                    if block["cidr"] == POD_IDENTITY_IP:
                        sel = d["spec"]["podSelector"].get("matchLabels", {}).get("app")
                        assert (ns, sel) in pod_identity_ok, f"Pod Identity agent reachable from {ns}/{name}"
                        assert rule.get("ports") == [{"protocol": "TCP", "port": 80}], f"{ns}/{name}: Pod Identity not port 80 only"
                    elif block["cidr"] in API_ENDPOINTS + [API_SERVICE] + all_ecr + sqs:
                        assert rule.get("ports") == https, f"{ns}/{name}: {block['cidr']} not port 443 only"
                    else:
                        assert False, f"{ns}/{name}: unexpected address {net}"
                    continue
                ns_sel = peer.get("namespaceSelector")
                assert ns_sel, f"{ns}/{name}: peer without ipBlock or namespaceSelector"
                # Exactly one condition, on the namespace name, with named namespaces: never `{}`.
                assert set(ns_sel) == {"matchLabels"} or set(ns_sel) == {"matchExpressions"}, f"{ns}/{name}: namespaceSelector {ns_sel}"
                if "matchLabels" in ns_sel:
                    assert set(ns_sel["matchLabels"]) == {"kubernetes.io/metadata.name"}, f"{ns}/{name}: namespaceSelector {ns_sel}"
                    named = set(ns_sel["matchLabels"].values())
                else:
                    exprs = ns_sel["matchExpressions"]
                    assert len(exprs) == 1 and exprs[0]["key"] == "kubernetes.io/metadata.name" \
                        and exprs[0]["operator"] == "In", f"{ns}/{name}: namespaceSelector {ns_sel} is not an In list on the name"
                    named = set(exprs[0]["values"])
                assert named and "" not in named, f"{ns}/{name}: empty namespaceSelector"
                if named == {"kube-system"}:    # CoreDNS, and only CoreDNS
                    assert peer.get("podSelector") == {"matchLabels": {"k8s-app": "kube-dns"}}, f"{ns}/{name}: kube-system beyond DNS"
                else:
                    assert not named & platform, f"{ns}/{name} reaches platform namespaces {sorted(named & platform)}"
                    assert named <= set(NAMESPACES), f"{ns}/{name} reaches {sorted(named - set(NAMESPACES))}"
    # Interface endpoints: ecr.api and ecr.dkr for atelet only, sqs for the event broker only, the
    # rest (sts, eks-auth) for nobody.
    endpoint_users = {"ecr.api": ("ate-system", "atelet"), "ecr.dkr": ("ate-system", "atelet"),
                      "sqs": ("events", "event-broker")}
    for name, ips in ENDPOINT_IPS.items():
        for d in docs:
            for peer in peers(d):
                b = peer.get("ipBlock")
                if b and b["cidr"] in ips:
                    assert (d["metadata"]["namespace"], d["spec"]["podSelector"].get("matchLabels", {}).get("app")) == \
                        endpoint_users.get(name), f"{name} endpoint reachable from {d['metadata']['namespace']}/{d['metadata']['name']}"


if __name__ == "__main__":
    docs = render()
    if "--check" in sys.argv:
        check(docs)
        assert (here / "egress.yaml").read_text() == to_yaml(docs), "egress.yaml is stale: rerun lab/cluster/egress.py"
        print(f"egress: {len(docs)} policies, invariants hold, egress.yaml current")
    else:
        check(docs)
        (here / "egress.yaml").write_text(to_yaml(docs))
        print(f"wrote {len(docs)} policies")
