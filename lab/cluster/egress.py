#!/usr/bin/env python3
"""Writes lab/cluster/egress.yaml: no internet from the cluster except named pods."""
import json, pathlib

NAMESPACES = ["agentgateway-system", "ate-system", "default", "git-broker", "kagent", "llm-guard",
              "local-path-storage", "mail", "podcertificate-controller-system", "polygon", "tailscale"]
IN_CLUSTER = ["10.244.0.0/16", "10.96.0.0/16", "172.18.0.2/32"]   # pods, services, node (API server)
PUBLIC = {"cidr": "0.0.0.0/0", "except": ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
          "169.254.0.0/16", "100.64.0.0/10", "168.63.129.16/32"]}  # + Azure metadata and wireserver
HTTPS = [{"protocol": "TCP", "port": 443}]
# (namespace, pod selector, ports, extra egress rules)
INTERNET = [
    ("agentgateway-system", {}, HTTPS, []),
    ("polygon", {"matchLabels": {"app": "polygon-mcp"}}, HTTPS, []),
    ("git-broker", {"matchLabels": {"app": "git-broker"}}, HTTPS, []),
    ("mail", {"matchExpressions": [{"key": "app", "operator": "In", "values": ["mail-mcp", "ms-broker"]}]},
     HTTPS, []),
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
    docs.append(np("egress-in-cluster", ns, {}, [{"to": [{"ipBlock": {"cidr": c}} for c in IN_CLUSTER]}]))
for ns, sel, ports, extra in INTERNET:
    docs.append(np("egress-internet", ns, sel, [{"to": [{"ipBlock": PUBLIC}], "ports": ports}] + extra))

here = pathlib.Path(__file__).parent
head = (here / "egress.head").read_text()
(here / "egress.yaml").write_text(head + "".join("---\n" + json.dumps(d) + "\n" for d in docs))
print(f"wrote {len(docs)} policies")
