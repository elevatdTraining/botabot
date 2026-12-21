# The tailnet itself, as code: the policy file (tags, grants, SSH, auto-approvers) and the
# OAuth clients that cluster operators use. Shared by personal devices and every cluster on the
# tailnet, so it lives apart from lab/tofu: tearing the lab down must never touch the tailnet.
#
# Provider auth: a hand-made "tofu" OAuth client (see README.md), passed as
# TAILSCALE_OAUTH_CLIENT_ID / TAILSCALE_OAUTH_CLIENT_SECRET (e.g. from infra/tailnet/.env).
#
# State holds OAuth client secrets: it is git-ignored, keep it that way.

terraform {
  required_version = ">= 1.8"
  required_providers {
    tailscale = { source = "tailscale/tailscale", version = "~> 0.30" }
    local     = { source = "hashicorp/local", version = "~> 2.5" }
  }
}

provider "tailscale" {
  tailnet = var.tailnet
}

variable "tailnet" {
  description = "Tailnet name, or \"-\" for the OAuth client's own tailnet."
  type        = string
  default     = "-"
}

# The whole policy file. tofu owns ALL of it: edit policy.hujson, never the admin console,
# or the next apply reverts your console edit. Imported verbatim first (README step 3).
resource "tailscale_acl" "policy" {
  acl                        = file("${path.module}/policy.hujson")
  overwrite_existing_content = false # import first; tofu refuses to clobber an unmanaged policy
  reset_acl_on_destroy       = false # destroying this stack leaves the policy as it was
}

# The botabot lab cluster's Tailscale operator. Tags must already exist in the policy.
resource "tailscale_oauth_client" "botabot_lab_operator" {
  description = "botabot-lab k8s operator"
  scopes      = ["devices:core", "auth_keys", "services"]
  tags        = ["tag:k8s-operator"]
  depends_on  = [tailscale_acl.policy]
}

resource "local_sensitive_file" "botabot_lab_operator" {
  filename        = "${path.module}/../../lab/out/tailscale.env"
  file_permission = "0600"
  content         = <<-EOT
    TS_OAUTH_CLIENT_ID=${tailscale_oauth_client.botabot_lab_operator.id}
    TS_OAUTH_CLIENT_SECRET=${tailscale_oauth_client.botabot_lab_operator.key}
  EOT
}

# anvil-lab's (EKS) Tailscale operator signs in keylessly, with an OpenID Connect trust
# credential made by hand in the admin console (Settings > Trust credentials), because this
# stack's tofu OAuth client can neither create nor see one (the API answers 404). No secret exists:
#   description  anvil lab k8s operator
#   issuer       https://oidc.eks.us-east-2.amazonaws.com/id/89D69A00087377314179C223842744B4
#   subject      system:serviceaccount:tailscale:operator
#   scopes       devices:core, auth_keys, services (write), tag:k8s-operator
#   client ID    TNw7wkrgps91CNTRL-k4tbzkZ1CG11CNTRL (audience api.tailscale.com/<client ID>)
# The anvil repo's infra/eks/install passes the client ID and audience to the operator.

# The botabot lab VM hosts Tailscale Services (below), and Service hosts must be tagged.
# Owner-only by the policy's grants: nothing but the owner reaches tag:botabot-lab.
data "tailscale_device" "botabot_lab" {
  hostname = "botabot-lab"
  wait_for = "30s"
}

resource "tailscale_device_tags" "botabot_lab" {
  device_id = data.tailscale_device.botabot_lab.node_id
  tags      = ["tag:botabot-lab"]
}

# agentgateway's admin UI, at https://agentgateway.<tailnet>.ts.net. It listens only on
# localhost inside its pod, so the VM port-forwards it and advertises this Service
# (lab/vm.sh tailnet); the policy's autoApprovers approve the VM as its host.
resource "tailscale_service" "agentgateway" {
  name    = "svc:agentgateway"
  comment = "botabot lab: agentgateway admin UI (owner-only)"
  ports   = ["tcp:443"]
  tags    = ["tag:botabot-lab"]
}
