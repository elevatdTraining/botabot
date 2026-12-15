#!/usr/bin/env bash
# An amd64 Azure VM for the kagent 1.0 lab (kind + Substrate need gVisor, which is unreliable
# on Apple-silicon Docker). SSH is open only to your current public IP; everything else is
# reached through an SSH tunnel. The VM stops itself every night.
#
#   lab/vm.sh create     # resource group, VM, nightly auto-shutdown, then installs Docker + tools
#   lab/vm.sh identity   # attach the broker's managed identity (made by lab/tofu, agents.tf) to the VM
#   lab/vm.sh ssh        # shell on the VM (over Tailscale once it's on your tailnet)
#   lab/vm.sh tailnet    # serve the lab's UIs and kagent on your tailnet (after `tailscale up`)
#   lab/vm.sh images     # build our images (ms-broker, delegate-mcp, mail-mcp, git-broker, meter, namer, charts-mcp) on the VM
#                        # from the committed tree (git archive HEAD) and load them into kind
#   lab/vm.sh tunnel     # without Tailscale: forward the lab's ports to localhost (TUNNEL_PORTS)
#   lab/vm.sh allow-ip   # without Tailscale: re-open public SSH for your current IP
#   lab/vm.sh start | stop | status
#   lab/vm.sh destroy    # deletes the whole resource group
#
# Run inside `nix develop .#lab` after `az login`. Override with the variables below.
set -euo pipefail

SUBSCRIPTION=${SUBSCRIPTION:-$(az account show --query id -o tsv)}
LOCATION=${LOCATION:-eastus}
RG=${RG:-botabot-lab-rg}
VM=${VM:-botabot-lab}
# Dasv7 (AMD, 8 vCPU / 32 GB): new pay-as-you-go subscriptions often have no Dasv5 quota.
VM_SIZE=${VM_SIZE:-Standard_D8as_v7}
DISK_CONTROLLER=${DISK_CONTROLLER:-NVMe}   # v6/v7 sizes only offer NVMe
IMAGE=${IMAGE:-Canonical:ubuntu-24_04-lts:server:latest}
DISK_GB=${DISK_GB:-128}
ADMIN=${ADMIN:-botabot}
SSH_KEY=${SSH_KEY:-$HOME/.ssh/id_ed25519.pub}
SHUTDOWN_UTC=${SHUTDOWN_UTC:-0400}     # 11pm US Eastern (standard time)
TUNNEL_PORTS=${TUNNEL_PORTS:-"8080 8083"}  # agentgateway, kagent controller
# The VM's name on your tailnet. When it answers, ssh goes there instead of the public IP.
TAILNET_HOST=${TAILNET_HOST:-botabot-lab}

az() { command az "$@" --subscription "$SUBSCRIPTION"; }
say() { printf '\n\033[1;33m==> %s\033[0m\n' "$*"; }
my_ip() { curl -fsS https://api.ipify.org; }
vm_ip() { az vm show -d -g "$RG" -n "$VM" --query publicIps -o tsv; }
vm_host() {
  # tailscale ping can miss its timeout over a relay, so also try the ssh port directly.
  if { command -v tailscale >/dev/null && tailscale ping -c 1 --timeout 3s "$TAILNET_HOST" >/dev/null 2>&1; } ||
    nc -z -w 5 "$TAILNET_HOST" 22 >/dev/null 2>&1; then
    echo "$TAILNET_HOST"
  else
    vm_ip
  fi
}
ssh_vm() { ssh -o StrictHostKeyChecking=accept-new "$ADMIN@$(vm_host)" "$@"; }

# The user-assigned managed identity ms-broker uses as the Agent ID blueprint's credential.
# lab/tofu (agents.tf) creates it in $RG, so it exists only after `tofu apply`, which needs the
# resource group that `create` makes. Attaching is idempotent.
BROKER_IDENTITY=${BROKER_IDENTITY:-botabot-lab-broker}
attach_identity() {
  local id
  id=$(az identity show -g "$RG" -n "$BROKER_IDENTITY" --query id -o tsv 2>/dev/null) || id=
  if [[ -z $id ]]; then
    echo "managed identity $BROKER_IDENTITY not found in $RG: run tofu apply in lab/tofu, then lab/vm.sh identity"
    return 0
  fi
  az vm identity assign -g "$RG" -n "$VM" --identities "$id" -o none
  echo "managed identity $BROKER_IDENTITY attached to $VM"
}

# Image tags lab/cluster/*.yaml expect. Built from HEAD, never the working tree, so lab/out (live
# credentials) can't reach the VM; each Dockerfile's .dockerignore narrows the context further.
IMAGES=${IMAGES:-"ms-broker:0.4.4 delegate-mcp:0.8.1 mail-mcp:0.2 git-broker:0.7 meter:0.1.4 namer:0.1.1 charts-mcp:0.2.0"}
build_images() {
  local tgz dir
  tgz=$(mktemp -t botabot-images.XXXXXX)
  git -C "$(dirname "$0")/.." archive --format=tar.gz -o "$tgz" HEAD \
    Cargo.toml Cargo.lock server/Cargo.toml connectors lab/git-broker
  dir=images-$(date +%s)
  ssh_vm "mkdir -p ~/$dir && tar xzf - -C ~/$dir" <"$tgz"
  rm -f "$tgz"
  ssh_vm "DIR=~/$dir IMAGES='$IMAGES' bash -s" <<'REMOTE'
set -euo pipefail
cd "$DIR"
tags=()
for img in $IMAGES; do
  name=${img%%:*}
  case $name in
    ms-broker) docker build -q -f connectors/ms-broker/Dockerfile -t "botabot/$img" . ;;
    delegate-mcp) docker build -q -f connectors/delegate/Dockerfile -t "botabot/$img" . ;;
    mail-mcp) docker build -q -f connectors/mail/Dockerfile -t "botabot/$img" . ;;
    git-broker) docker build -q -t "botabot/$img" lab/git-broker ;;
    meter) docker build -q -f connectors/meter/Dockerfile -t "botabot/$img" . ;;
    namer) docker build -q -f connectors/meter/Dockerfile --target namer -t "botabot/$img" . ;;
    charts-mcp) docker build -q -f connectors/charts/Dockerfile -t "botabot/$img" . ;;
    *) echo "unknown image $img" >&2; exit 1 ;;
  esac
  tags+=("botabot/$img")
done
kind load docker-image --name botabot-lab "${tags[@]}"
cd && rm -rf "$DIR"
REMOTE
}

allow_ip() {
  local ip; ip=$(my_ip)
  az network nsg rule create -g "$RG" --nsg-name "${VM}NSG" -n ssh-from-me --priority 1000 \
    --access Allow --protocol Tcp --direction Inbound --destination-port-ranges 22 \
    --source-address-prefixes "$ip/32" -o none
  echo "SSH allowed from $ip only"
}

case ${1:-} in
create)
  for p in Microsoft.Compute Microsoft.Network; do
    [[ $(az provider show -n $p --query registrationState -o tsv) == Registered ]] ||
      { echo "waiting for $p registration..."; az provider register -n $p --wait; }
  done
  say "resource group $RG ($LOCATION)"
  az group create -n "$RG" -l "$LOCATION" --tags purpose=botabot-lab -o none
  say "VM $VM ($VM_SIZE, $IMAGE)"
  az vm create -g "$RG" -n "$VM" --size "$VM_SIZE" --image "$IMAGE" \
    --admin-username "$ADMIN" --ssh-key-values "$SSH_KEY" \
    --os-disk-size-gb "$DISK_GB" --storage-sku Premium_LRS --disk-controller-type "$DISK_CONTROLLER" \
    --public-ip-sku Standard --nsg-rule NONE --tags purpose=botabot-lab -o none
  allow_ip
  az vm auto-shutdown -g "$RG" -n "$VM" --time "$SHUTDOWN_UTC" -o none
  echo "auto-shutdown daily at $SHUTDOWN_UTC UTC"
  attach_identity
  say "installing Docker, kind, kubectl, helm on the VM"
  ssh_vm 'bash -s' <<'REMOTE'
set -euo pipefail
sudo apt-get update -qq
# docker-buildx: `docker build` with a per-Dockerfile .dockerignore (connectors/polygon keeps secrets out of the context).
sudo apt-get install -y -qq docker.io docker-buildx jq curl git postgresql-client >/dev/null
sudo usermod -aG docker "$USER"
# Many pods (Substrate, kagent, gVisor workers) watch files; kind's defaults run out.
echo 'fs.inotify.max_user_watches=1048576
fs.inotify.max_user_instances=8192' | sudo tee /etc/sysctl.d/90-kind.conf >/dev/null
sudo sysctl --system >/dev/null
curl -fsSLo /tmp/kind https://kind.sigs.k8s.io/dl/v0.33.0/kind-linux-amd64 && sudo install /tmp/kind /usr/local/bin/kind
curl -fsSLo /tmp/kubectl "https://dl.k8s.io/release/v1.37.0/bin/linux/amd64/kubectl" && sudo install /tmp/kubectl /usr/local/bin/kubectl
curl -fsSL https://raw.githubusercontent.com/helm/helm/main/scripts/get-helm-3 | bash >/dev/null
kind version; kubectl version --client | head -1; helm version --short
REMOTE
  say "done: $(vm_ip). Next: lab/vm.sh ssh"
  ;;
ssh) shift; ssh_vm "$@" ;;
tunnel)
  args=(); for p in $TUNNEL_PORTS; do args+=(-L "$p:localhost:$p"); done
  echo "forwarding ${TUNNEL_PORTS// /, } to localhost (Ctrl-C to stop)"
  ssh -N "${args[@]}" "$ADMIN@$(vm_ip)"
  ;;
allow-ip) allow_ip ;;
identity) attach_identity ;;
images) build_images ;;
tailnet)
  # Port-forwards as services on the VM (localhost only), published on the tailnet by
  # `tailscale serve`: kagent through its agentgateway (8083, Entra sign-in required) and
  # agentgateway's admin UI (the svc:agentgateway Service). Nothing is opened to the internet. The kagent web UI
  # isn't published: it can't reach the controller until it has its own sign-in
  # (lab/cluster/kagent-auth.yaml).
  ssh_vm 'bash -s' <<'REMOTE'
set -euo pipefail
pf() {  # name namespace target local:remote
  sudo tee /etc/systemd/system/pf-$1.service >/dev/null <<UNIT
[Unit]
Description=kubectl port-forward $3 ($2) for the tailnet
After=docker.service
[Service]
User=$USER
Environment=KUBECONFIG=$HOME/.kube/config
ExecStart=/usr/local/bin/kubectl -n $2 port-forward --address 127.0.0.1 $3 $4
Restart=always
RestartSec=3
[Install]
WantedBy=multi-user.target
UNIT
}
pf kagent-controller agentgateway-system svc/kagent 18083:8083
pf agentgateway-admin agentgateway-system deploy/llm 15001:15000
sudo systemctl daemon-reload
sudo systemctl disable --now pf-kagent-ui 2>/dev/null || true
sudo systemctl enable --now pf-kagent-controller pf-agentgateway-admin
sudo tailscale serve --bg --http=8083 http://127.0.0.1:18083 >/dev/null
sudo tailscale serve --http=8080 off 2>/dev/null || true
sudo tailscale serve --http=15000 off 2>/dev/null || true
# agentgateway's admin UI as its own Tailscale Service, https://agentgateway.<tailnet>.ts.net
# (svc:agentgateway, defined in infra/tailnet; the VM must carry tag:botabot-lab to host it).
sudo tailscale serve --service=svc:agentgateway --https=443 http://127.0.0.1:15001 >/dev/null
# GitHub's sign-in redirect for git-broker, over HTTPS with the tailnet's certificate: only this
# one path is served on 443 (register https://<vm>.<tailnet>.ts.net/github/callback in the App).
sudo tailscale serve --bg --https=443 --set-path=/github/callback http://127.0.0.1:18083/github/callback >/dev/null
# Entra's sign-in redirect for Connect Microsoft 365 (ms-broker), the same way; the link app
# botabot-lab-link registers https://<vm>.<tailnet>.ts.net/link/m365/callback (lab/tofu/link.tf).
# The old mail app's /mail/callback is no longer served.
sudo tailscale serve --https=443 --set-path=/mail/callback off 2>/dev/null || true
sudo tailscale serve --bg --https=443 --set-path=/link/m365/callback http://127.0.0.1:18083/link/m365/callback >/dev/null
sudo tailscale serve status
REMOTE
  ;;
start) az vm start -g "$RG" -n "$VM" -o none && echo "started: $(vm_ip)" ;;
stop) az vm deallocate -g "$RG" -n "$VM" -o none && echo "stopped (deallocated, compute not billed)" ;;
status) az vm show -d -g "$RG" -n "$VM" --query "{power:powerState, ip:publicIps, size:hardwareProfile.vmSize}" -o table ;;
destroy)
  # This also deletes the broker's managed identity (lab/tofu state then needs a `tofu apply`).
  read -rp "Delete resource group $RG and everything in it? [y/N] " ok
  [[ $ok == [yY] ]] && az group delete -n "$RG" --yes --no-wait && echo "deleting $RG"
  ;;
*) sed -n '2,16p' "$0"; exit 1 ;;
esac
