# ---------------------------------------------------------------------------
# Mail: agents read a person's mail through Microsoft Graph, read-only, as that person
# ---------------------------------------------------------------------------
#
# Mail runs on Entra Agent ID (agents.tf, link.tf): people Connect Microsoft 365 once, through the
# link app, to the blueprint; ms-broker turns that link into the mail agent identity's own token
# (Graph Mail.Read, admin-consented on that identity only) and the mail gateway uses it as is.
# The plain botabot-lab-mail app (the gateway's OBO client and its secret) is retired.
#
# Read-only is still Entra's and Graph's doing: the mail agent identity's only Graph grant is
# delegated Mail.Read (agents.tf), which covers only the signed-in person's own mailbox.

# The lab's tailnet name: the Tailscale Ingress `botabot` on anvil-lab (lab/cluster/tailnet.yaml)
# serves the kagent gateway there, the broker's link callback and GitHub's callback included.
variable "tailnet_host" {
  description = "Tailnet DNS name of the lab's kagent gateway (Tailscale Ingress botabot, lab/cluster/tailnet.yaml); the broker's link callback is https://<this>/link/m365/callback (link client, link.tf)."
  type        = string
  default     = "botabot.snowy-geological.ts.net"
}

locals {
  # People link once, to the Agent ID blueprint, through the link client (link.tf).
  link_callback_url = "https://${var.tailnet_host}/link/m365/callback"
}

# ---------------------------------------------------------------------------
# The people whose mail the lab reads: existing Microsoft 365 users in this tenant, with
# mailboxes (Business Basic). Two, so the proof can show that one person's session can't
# read the other's mail.
# ---------------------------------------------------------------------------

variable "mail_users" {
  description = "UPNs of existing users with mailboxes who may use Botabot and connect Microsoft 365."
  type        = list(string)
  default     = ["sam@insightfullens.com", "jamie@insightfullens.com"]
}

data "azuread_user" "mail" {
  for_each            = toset(var.mail_users)
  user_principal_name = each.key
}

locals {
  # Owners (whoever runs tofu) already have Botabot.User from main.tf.
  mail_people = { for k, u in data.azuread_user.mail : k => u.object_id if !contains(local.owners, u.object_id) }
}

# They use Botabot (server role); connecting Microsoft 365 needs nothing more.
resource "azuread_app_role_assignment" "mail_users_server" {
  for_each            = local.mail_people
  app_role_id         = random_uuid.server_role_user.result
  principal_object_id = each.value
  resource_object_id  = azuread_service_principal.server.object_id
}

output "mail_users" {
  value = var.mail_users
}
