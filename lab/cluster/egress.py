#!/usr/bin/env python3
"""Writes lab/cluster/egress.yaml: no internet from the cluster except named pods.

Reads the VPC's ranges from lab/out/eks.json (run lab/cluster/eks-values.sh first)."""
import ipaddress, json, pathlib

here = pathlib.Path(__file__).parent
EKS = json.loads((here / ".." / "out" / "eks.json").read_text())

# Namespaces we run get a default-deny egress policy. The platform's own namespaces that are not
# listed (spire-system, spire-server, spire-mgmt, cert-manager) are deliberately unpolicied: see
# UNPOLICED and the header.
NAMESPACES = ["agentgateway-system", "ate-system", "attic", "charts", "default", "delegate", "git-broker", "kagent",
              "kube-node-lease", "kube-public", "kube-system", "llm-guard", "mail", "meter",
              "podcertificate-controller-system", "polygon", "tailscale"]
UNPOLICED = ["cert-manager", "spire-mgmt", "spire-server", "spire-system"]
# kube-system: CoreDNS and the EBS CSI controller are the pod-network pods there (aws-node,
# kube-proxy, the Pod Identity agent and ebs-csi-node are host-network: NetworkPolicy doesn't apply
# to them). CoreDNS gets in-cluster plus its upstream, the VPC resolver (VPC base + 2); the EBS CSI
# controller gets the EC2 API (public HTTPS) and Pod Identity.
#
# Pods take VPC addresses from the node subnets, so "the pod network" is the node subnets. The
# Service CIDR and the EKS control plane's ENIs (where the kubernetes Service lands) are the rest
# of "in-cluster". The VPC resolver and the interface endpoints (ecr, sts, sqs, eks-auth) sit
# inside the node subnet, so they are carved out of it with `except` and opened one rule at a time.
DNS_RESOLVER = EKS["dns_resolver"] + "/32"
ENDPOINT_IPS = {svc: [ip + "/32" for ip in ips] for svc, ips in EKS["endpoint_ips"].items()}
CARVED_OUT = [DNS_RESOLVER] + [ip for ips in ENDPOINT_IPS.values() for ip in ips]
API_SERVICE = EKS["api_service_ip"] + "/32"
API_ENDPOINTS = [ip + "/32" for ip in EKS["api_endpoint_ips"]]


def subnet_block(cidr):
    inside = [x for x in CARVED_OUT if ipaddress.ip_network(x).subnet_of(ipaddress.ip_network(cidr))]
    return {"cidr": cidr, "except": inside} if inside else {"cidr": cidr}


IN_CLUSTER = ([subnet_block(c) for c in EKS["node_subnet_cidrs"]]
              + [{"cidr": EKS["service_cidr"]}] + [{"cidr": a} for a in API_ENDPOINTS])
PUBLIC = {"cidr": "0.0.0.0/0", "except": ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16",
          "169.254.0.0/16", "100.64.0.0/10"]}  # private ranges (the VPC), link-local (IMDS, Pod Identity), tailnet
HTTPS = [{"protocol": "TCP", "port": 443}]
# EKS Pod Identity's agent: the one link-local address a pod with a Pod Identity association needs.
# 169.254.169.254 (IMDS) stays refused for everyone: PUBLIC excludes 169.254.0.0/16, and anvil's
# deny-instance-metadata ClusterNetworkPolicy drops it whatever a namespace policy says.
POD_IDENTITY = {"to": [{"ipBlock": {"cidr": "169.254.170.23/32"}}], "ports": [{"protocol": "TCP", "port": 80}]}
def pods(ns, labels):
    return {"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": ns}},
            "podSelector": {"matchLabels": labels}}
DNS = {"to": [pods("kube-system", {"k8s-app": "kube-dns"})],
       "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]}
# Namespaces whose in-cluster reach is narrower than IN_CLUSTER: (namespace, egress rules).
NARROW = {
    # delegate-mcp: the kagent gateway (A2A as the person), the broker's taint API, and the
    # Kubernetes API (its child conversations' ConfigMaps; the Service IP and, after DNAT, the
    # control plane's ENIs on 443), nothing else.
    "delegate": [DNS,
                 {"to": [pods("agentgateway-system", {"gateway.networking.k8s.io/gateway-name": "kagent"})],
                  "ports": [{"protocol": "TCP", "port": 8083}]},
                 {"to": [pods("mail", {"app": "ms-broker"})], "ports": [{"protocol": "TCP", "port": 8083}]},
                 {"to": [{"ipBlock": {"cidr": API_SERVICE}}], "ports": HTTPS},
                 {"to": [{"ipBlock": {"cidr": a}} for a in API_ENDPOINTS], "ports": HTTPS},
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
    # CoreDNS's upstream is the VPC resolver (carved out of the node subnet).
    ("kube-system", {"matchLabels": {"k8s-app": "kube-dns"}}, [],
     [{"to": [{"ipBlock": {"cidr": DNS_RESOLVER}}],
       "ports": [{"protocol": "UDP", "port": 53}, {"protocol": "TCP", "port": 53}]}]),
    # The EBS CSI controller: the EC2 API (public, through the NAT) with its Pod Identity role.
    ("kube-system", {"matchLabels": {"app": "ebs-csi-controller"}}, HTTPS, [POD_IDENTITY]),
    # atelet pulls runtime images itself: ECR through the VPC's interface endpoints (the carved-out
    # ecr.api and ecr.dkr addresses; layers come from S3, public addresses through the gateway
    # endpoint) and keeps snapshots in S3. Credentials: Pod Identity.
    ("ate-system", {"matchLabels": {"app": "atelet"}}, HTTPS,
     [POD_IDENTITY,
      {"to": [{"ipBlock": {"cidr": ip}} for svc in ("ecr.api", "ecr.dkr") for ip in ENDPOINT_IPS[svc]],
       "ports": HTTPS}]),
    # The API server keeps its state in S3 (Pod Identity again).
    ("ate-system", {"matchLabels": {"app": "ate-api-server"}}, HTTPS, [POD_IDENTITY]),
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
        docs.append(np("egress-in-cluster", ns, {}, [{"to": [{"ipBlock": b} for b in IN_CLUSTER]}]))
names = {}
for ns, sel, ports, extra in INTERNET:
    if ports:
        rules = [{"to": [{"ipBlock": PUBLIC}], "ports": ports}] + extra
        base = "egress-internet"
    else:
        rules = extra
        base = "egress-dns-upstream"
    # One policy per (namespace, selector): a second pod set in a namespace gets its app's name.
    app = (sel.get("matchLabels", {}).get("app") or sel.get("matchLabels", {}).get("k8s-app") or "") if sel else ""
    name = base if (ns, base) not in names else f"{base}-{app}"
    names[(ns, base)] = True
    docs.append(np(name, ns, sel, rules))

head = (here / "egress.head").read_text()
(here / "egress.yaml").write_text(head + "".join("---\n" + json.dumps(d) + "\n" for d in docs))
print(f"wrote {len(docs)} policies")
