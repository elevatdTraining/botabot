#!/usr/bin/env python3
"""Writes lab/cluster/egress.yaml: no internet from the cluster except named pods."""
import json, pathlib

NAMESPACES = ["agentgateway-system", "ate-system", "attic", "charts", "default", "delegate", "git-broker", "kagent",
              "kube-node-lease", "kube-public", "kube-system", "llm-guard", "local-path-storage", "mail", "meter",
              "podcertificate-controller-system", "polygon", "tailscale"]
# kube-system: only CoreDNS is a pod-network pod there (etcd, the API server, controller manager,
# scheduler, kindnet and kube-proxy are host-network: NetworkPolicy doesn't apply to them, and they
# already have the node's own access). CoreDNS gets in-cluster plus its upstream, the kind
# network's resolver (the node's /etc/resolv.conf).
NODE_DNS = "172.18.0.1/32"
DOCKER_DNS = "127.0.0.11/32"
IN_CLUSTER = ["10.244.0.0/16", "10.96.0.0/16", "172.18.0.2/32"]   # pods, services, node (API server)
PUBLIC = {"cidr": "0.0.0.0/0", "except": ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
          "169.254.0.0/16", "100.64.0.0/10", "168.63.129.16/32"]}  # + Azure metadata and wireserver
HTTPS = [{"protocol": "TCP", "port": 443}]
IMDS = "169.254.169.254/32"   # the VM's metadata service: the broker's managed identity token
def pods(ns, labels):
    return {"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": ns}},
            "podSelector": {"matchLabels": labels}}
DNS = {"to": [pods("kube-system", {"k8s-app": "kube-dns"})],
       "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]}
# Namespaces whose in-cluster reach is narrower than IN_CLUSTER: (namespace, egress rules).
NARROW = {
    # delegate-mcp: the kagent gateway (A2A as the person), the broker's taint API, and the
    # Kubernetes API (its child conversations' ConfigMaps; the Service IP and, after DNAT, the
    # node's API server port), nothing else.
    "delegate": [DNS,
                 {"to": [pods("agentgateway-system", {"gateway.networking.k8s.io/gateway-name": "kagent"})],
                  "ports": [{"protocol": "TCP", "port": 8083}]},
                 {"to": [pods("mail", {"app": "ms-broker"})], "ports": [{"protocol": "TCP", "port": 8083}]},
                 {"to": [{"ipBlock": {"cidr": "10.96.0.1/32"}}], "ports": [{"protocol": "TCP", "port": 443}]},
                 {"to": [{"ipBlock": {"cidr": "172.18.0.2/32"}}], "ports": [{"protocol": "TCP", "port": 6443}]},
                 # meter's internal port: one report per new child conversation (meter.yaml).
                 {"to": [pods("meter", {"app": "meter"})], "ports": [{"protocol": "TCP", "port": 9102}]}],
    # meter (and namer, namer.yaml): only the kagent gateway (ownership checks with the caller's
    # own token). namer's extra reach (the llm gateway's namer route, meter :9102) is its own
    # policy in namer.yaml, for that pod only.
    "meter": [DNS,
              {"to": [pods("agentgateway-system", {"gateway.networking.k8s.io/gateway-name": "kagent"})],
               "ports": [{"protocol": "TCP", "port": 8083}]}],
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
    # Only ms-broker may reach IMDS (anything that can could mint any agent's token); PUBLIC
    # excludes 169.254.0.0/16 for everyone else.
    ("mail", {"matchLabels": {"app": "ms-broker"}}, [],
     [{"to": [{"ipBlock": {"cidr": IMDS}}], "ports": [{"protocol": "TCP", "port": 80}]}]),
    ("kube-system", {"matchLabels": {"k8s-app": "kube-dns"}}, [],
     [{"to": [{"ipBlock": {"cidr": NODE_DNS}}],
       "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]},
      # The node DNATs 172.18.0.1:53 to Docker's embedded resolver (127.0.0.11, a port Docker
      # picks at start), and the policy sees the address after DNAT.
      {"to": [{"ipBlock": {"cidr": DOCKER_DNS}}]}]),
    ("ate-system", {"matchLabels": {"app": "atelet"}}, HTTPS,
     [{"to": [{"ipBlock": {"cidr": "172.18.0.250/32"}}], "ports": [{"protocol": "TCP", "port": 5000}]}]),
    ("tailscale", {}, HTTPS + [{"protocol": "TCP", "port": 80}, {"protocol": "UDP", "port": 3478},
                               {"protocol": "UDP", "port": 41641}], []),
]

def np(name, ns, selector, egress=None):
    spec = {"podSelector": selector, "policyTypes": ["Egress"]}
    if egress is not None:
        spec["egress"] = egress
    return {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy",
            "metadata": {"name": name, "namespace": ns, "labels": {"botabot.dev/policy": "egress"}},
            "spec": spec}

docs = []
for ns in NAMESPACES:
    docs.append(np("egress-default-deny", ns, {}))
    if ns in NO_EGRESS:
        continue
    if ns in NARROW:
        docs.append(np("egress-in-cluster", ns, {}, NARROW[ns]))
    else:
        docs.append(np("egress-in-cluster", ns, {}, [{"to": [{"ipBlock": {"cidr": c}} for c in IN_CLUSTER]}]))
for ns, sel, ports, extra in INTERNET:
    if ports:
        docs.append(np("egress-internet", ns, sel, [{"to": [{"ipBlock": PUBLIC}], "ports": ports}] + extra))
    else:
        docs.append(np("egress-imds" if ns == "mail" else "egress-dns-upstream", ns, sel, extra))

here = pathlib.Path(__file__).parent
head = (here / "egress.head").read_text()
(here / "egress.yaml").write_text(head + "".join("---\n" + json.dumps(d) + "\n" for d in docs))
print(f"wrote {len(docs)} policies")
