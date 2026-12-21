#!/usr/bin/env bash
# Writes lab/out/eks.json: the network facts about the anvil-lab EKS cluster that egress.py,
# kagent-auth.yaml and namer.yaml need. Read-only: kubectl get, `tofu output` in the anvil
# repo's infra/eks (never plan or apply there) and EC2 describe calls.
#   ANVIL_EKS     the anvil repo's infra/eks   (default ~/anvil/infra/eks)
#   KUBE_CONTEXT  the kubeconfig context       (default anvil-lab)
#   AWS_PROFILE   the profile for tofu and EC2 (default lyzrd)
set -euo pipefail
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

# The Service CIDR: the kubernetes Service's address is its first host. EKS picks a /16.
api_svc=$(k get svc kubernetes -n default -o jsonpath='{.spec.clusterIP}')
service_cidr=$(awk -F. '{print $1"."$2".0.0/16"}' <<<"$api_svc")
# The EKS control plane's ENIs: where the Service address DNATs to.
api_ips=$(k get endpoints kubernetes -n default -o json | jq -c '[.subsets[].addresses[].ip]')

# Node addresses: the kubelet's readiness probes come from them (pods share the node subnet, so
# the subnet itself would be far too wide for an ingress rule).
node_ips=$(k get nodes -o json | jq -c '[.items[].status.addresses[] | select(.type == "InternalIP") | .address]')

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
jq -n --arg vpc_cidr "$vpc_cidr" --argjson node_subnet_cidrs "$node_subnets" --arg service_cidr "$service_cidr" \
  --arg api_service_ip "$api_svc" --argjson api_endpoint_ips "$api_ips" --argjson node_ips "$node_ips" --arg dns_resolver "$dns_resolver" \
  --argjson endpoint_ips "$endpoint_ips" --arg sa_issuer "$sa_issuer" --arg sa_jwks_uri "$sa_jwks_uri" \
  --argjson sa_jwks "$sa_jwks" \
  '{vpc_cidr: $vpc_cidr, node_subnet_cidrs: $node_subnet_cidrs, node_ips: $node_ips, service_cidr: $service_cidr,
    api_service_ip: $api_service_ip, api_endpoint_ips: $api_endpoint_ips, dns_resolver: $dns_resolver,
    endpoint_ips: $endpoint_ips, sqs_endpoint_ips: $endpoint_ips.sqs,
    sa_issuer: $sa_issuer, sa_jwks_uri: $sa_jwks_uri, sa_jwks: $sa_jwks}' > "$here/../out/eks.json"
echo "wrote lab/out/eks.json"
