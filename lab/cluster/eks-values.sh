#!/usr/bin/env bash
# Writes lab/out/eks.json: the network facts about the anvil-lab EKS cluster that egress.py,
# kagent-auth.yaml and namer.yaml need. Read-only: kubectl get, `tofu output` in the anvil
# repo's infra/eks (never plan or apply there) and EC2 describe calls.
#   ANVIL_EKS     the anvil repo's infra/eks   (default ~/anvil/infra/eks)
#   KUBE_CONTEXT  the kubeconfig context       (default anvil-lab)
#   AWS_PROFILE   the profile for tofu and EC2 (default lyzrd)
#
# --check re-reads everything, writes nothing, and exits 1 if lab/out/eks.json or
# lab/cluster/egress.yaml no longer match the cluster (the EKS control plane's ENIs are rotated by
# AWS, interface endpoints can be recreated, Services come and go). Run it before applying
# egress.yaml and after any cluster or VPC change; if it fails, rerun this script without
# --check, then `python3 lab/cluster/egress.py`.
set -euo pipefail
check=false; [ "${1:-}" = "--check" ] && check=true
here=$(cd "$(dirname "$0")" && pwd)
ctx=${KUBE_CONTEXT:-anvil-lab}
eks=${ANVIL_EKS:-$HOME/anvil/infra/eks}
export AWS_PROFILE=${AWS_PROFILE:-lyzrd}
region=us-east-2
k() { kubectl --context "$ctx" "$@"; }
if command -v aws >/dev/null; then aws() { command aws "$@"; }; else aws() { nix shell nixpkgs#awscli2 -c aws "$@"; }; fi
tofu_out=$(cd "$eks" && nix shell nixpkgs#opentofu -c tofu output -json)

vpc_id=$(jq -r .vpc_id.value <<<"$tofu_out")
subnet_ids=$(jq -r '.node_subnet_ids.value[]' <<<"$tofu_out")
vpc_cidr=$(aws ec2 describe-vpcs --region $region --vpc-ids "$vpc_id" --query 'Vpcs[0].CidrBlock' --output text)
# Pods take their addresses from the node subnets (VPC CNI, no custom networking).
# shellcheck disable=SC2086
node_subnets=$(aws ec2 describe-subnets --region $region --subnet-ids $subnet_ids --query 'Subnets[].CidrBlock' --output json)

# The Service CIDR (the cluster's ServiceCIDR object) and the kubernetes Service's address.
api_svc=$(k get svc kubernetes -n default -o jsonpath='{.spec.clusterIP}')
service_cidr=$(k get servicecidr kubernetes -o jsonpath='{.spec.cidrs[0]}')
# Services outside the namespaces Botabot runs in (egress.py lists them): their ClusterIPs are
# carved out of the Service CIDR in egress.yaml, so a sandbox can't reach spire-server and the like
# through a Service address. kube-dns and the API server's Service stay reachable.
policed=$(python3 "$here/egress.py" --list-namespaces | jq -R . | jq -sc .)
other_services=$(k get svc -A -o json | jq -c --argjson ns "$policed" '
  [.items[] | select(.spec.clusterIP != null and .spec.clusterIP != "None")
   | select((.metadata.namespace as $n | $ns | index($n)) == null)
   | select((.metadata.namespace == "default" and .metadata.name == "kubernetes")
            or (.metadata.namespace == "kube-system" and .metadata.name == "kube-dns") | not)
   | {namespace: .metadata.namespace, name: .metadata.name, ip: .spec.clusterIP}] | sort_by(.namespace, .name)')
# The EKS control plane's ENIs: where the Service address DNATs to.
api_ips=$(k get endpoints kubernetes -n default -o json | jq -c '[.subsets[].addresses[].ip]')

# VPC base address + 2 is the Route 53 resolver.
dns_resolver=$(awk -F'[./]' '{print $1"."$2"."$3"."$4+2}' <<<"$vpc_cidr")

# Interface endpoint ENIs by service: ecr.api, ecr.dkr, sts, sqs, eks-auth.
endpoint_ips=$(
  aws ec2 describe-vpc-endpoints --region $region --filters Name=vpc-id,Values="$vpc_id" Name=vpc-endpoint-type,Values=Interface \
    --query 'VpcEndpoints[].[ServiceName,NetworkInterfaceIds[]]' --output json |
  jq -c '[.[] | {key: (.[0] | sub("^com\\.amazonaws\\.[a-z0-9-]+\\."; "")), enis: .[1]}]' > "${TMPDIR:-/tmp}/eks-values-enis.$$"
  for svc in $(jq -r '.[].key' "${TMPDIR:-/tmp}/eks-values-enis.$$"); do
    enis=$(jq -r --arg s "$svc" '.[] | select(.key == $s) | .enis[]' "${TMPDIR:-/tmp}/eks-values-enis.$$")
    # shellcheck disable=SC2086
    aws ec2 describe-network-interfaces --region $region --network-interface-ids $enis \
      --query 'NetworkInterfaces[].PrivateIpAddress' --output json | jq -c --arg s "$svc" '{($s): .}'
  done | jq -sc 'add'
)
rm -f "${TMPDIR:-/tmp}/eks-values-enis.$$"

# The cluster's own service-account issuer is public on EKS, so a verifier can fetch its keys.
oidc=$(k get --raw /.well-known/openid-configuration)
sa_issuer=$(jq -r .issuer <<<"$oidc")
sa_jwks_uri=$(jq -r .jwks_uri <<<"$oidc")
sa_jwks=$(k get --raw /openid/v1/jwks | jq -c .)

mkdir -p "$here/../out"
new=$(mktemp)
jq -n --arg vpc_cidr "$vpc_cidr" --argjson node_subnet_cidrs "$node_subnets" --arg service_cidr "$service_cidr" \
  --arg api_service_ip "$api_svc" --argjson api_endpoint_ips "$api_ips" --argjson other_services "$other_services" --arg dns_resolver "$dns_resolver" \
  --argjson endpoint_ips "$endpoint_ips" --arg sa_issuer "$sa_issuer" --arg sa_jwks_uri "$sa_jwks_uri" \
  --argjson sa_jwks "$sa_jwks" \
  '{vpc_cidr: $vpc_cidr, node_subnet_cidrs: $node_subnet_cidrs, service_cidr: $service_cidr,
    api_service_ip: $api_service_ip, other_services: $other_services, api_endpoint_ips: $api_endpoint_ips, dns_resolver: $dns_resolver,
    endpoint_ips: $endpoint_ips, sqs_endpoint_ips: $endpoint_ips.sqs,
    sa_issuer: $sa_issuer, sa_jwks_uri: $sa_jwks_uri, sa_jwks: $sa_jwks}' > "$new"
if $check; then
  # The signing keys rotate on their own and nothing here reads them (namer fetches sa_jwks_uri).
  if ! diff <(jq -S 'del(.sa_jwks)' "$here/../out/eks.json") <(jq -S 'del(.sa_jwks)' "$new"); then
    echo "eks.json is stale: rerun lab/cluster/eks-values.sh, then python3 lab/cluster/egress.py" >&2; exit 1
  fi
  python3 "$here/egress.py" --check
  echo "eks.json and egress.yaml match the cluster"
else
  mv "$new" "$here/../out/eks.json"
  echo "wrote lab/out/eks.json"
fi
