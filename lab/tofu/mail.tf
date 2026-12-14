# ---------------------------------------------------------------------------
# Mail: agents read a person's mail through Microsoft Graph, read-only, as that person
# ---------------------------------------------------------------------------
#
#   Botabot ──(link mail: token for api://<mail>/access_as_user)──► broker (keeps a refresh token)
#   sandbox ──► tools gateway ── ext-auth → broker adds that person's mail token
#                              ── OBO (jwt-bearer) as this app → Graph token, Mail.Read only
#                              ──► mail connector ──► graph.microsoft.com
#
# Read-only is Entra's and Graph's doing, not only ours: this app is consented for delegated
# Mail.Read and nothing else, so OBO can never return a token that sends, moves or deletes
# mail, and delegated Mail.Read covers only the signed-in person's own mailbox.

# The VM's tailnet name: the broker's link callback is served there (tailscale serve, lab/vm.sh).
variable "vm_tailnet_host" {
  description = "Tailnet DNS name of the lab VM; the broker's link callbacks are https://<this>/link/m365/callback (link client, link.tf) and /mail/callback (this app, until it's retired)."
  type        = string
  default     = "botabot-lab.snowy-geological.ts.net"
}

locals {
  # The link redirect moves to the link client (link.tf): people link once, to the Agent ID
  # blueprint, at /link/m365/callback. This app keeps /mail/callback only so today's mail link
  # keeps working until the broker moves over and this app is retired.
  mail_callback_url = "https://${var.vm_tailnet_host}/mail/callback"
  link_callback_url = "https://${var.vm_tailnet_host}/link/m365/callback"
}

resource "random_uuid" "mail_scope" {}
resource "random_uuid" "mail_role_user" {}

resource "azuread_application" "mail" {
  display_name     = "${var.prefix}-mail"
  sign_in_audience = "AzureADMyOrg"
  owners           = local.owners
  notes            = "Botabot mail connector: OBO to Graph Mail.Read (read-only)"

  lifecycle {
    ignore_changes = [identifier_uris]
  }

  # The broker redeems the link's auth code here (confidential client: secret + PKCE).
  web {
    redirect_uris = [local.mail_callback_url]
  }

  api {
    requested_access_token_version = 2
    oauth2_permission_scope {
      id                         = random_uuid.mail_scope.result
      value                      = "access_as_user"
      type                       = "User"
      enabled                    = true
      admin_consent_display_name = "Let Botabot agents read the signed-in user's mail"
      admin_consent_description  = "Lets Botabot's agents read the user's mail, read-only, through the lab gateway."
      user_consent_display_name  = "Let Botabot agents read your mail"
      user_consent_description   = "Lets Botabot's agents read your mail. They can't send, move or delete it."
    }
  }

  app_role {
    id                   = random_uuid.mail_role_user.result
    value                = "Botabot.Mail"
    display_name         = "Botabot mail user"
    description          = "May let Botabot's agents read their mail."
    allowed_member_types = ["User"]
    enabled              = true
  }

  # Graph: Mail.Read (delegated) only. offline_access so the broker can keep a refresh token.
  required_resource_access {
    resource_app_id = data.azuread_application_published_app_ids.well_known.result["MicrosoftGraph"]
    dynamic "resource_access" {
      for_each = ["Mail.Read", "offline_access", "openid", "User.Read"]
      content {
        id   = data.azuread_service_principal.msgraph.oauth2_permission_scope_ids[resource_access.value]
        type = "Scope"
      }
    }
  }
}

resource "azuread_application_identifier_uri" "mail" {
  application_id = azuread_application.mail.id
  identifier_uri = "api://${azuread_application.mail.client_id}"
}

resource "azuread_service_principal" "mail" {
  client_id = azuread_application.mail.client_id
  owners    = local.owners
  # Only people given Botabot.Mail can link their mail at all.
  app_role_assignment_required = true
}

# Admin consent: this app may act as its users toward Graph, for exactly these scopes.
resource "azuread_service_principal_delegated_permission_grant" "mail_graph" {
  service_principal_object_id          = azuread_service_principal.mail.object_id
  resource_service_principal_object_id = data.azuread_service_principal.msgraph.object_id
  claim_values                         = ["Mail.Read", "offline_access", "openid", "User.Read"]
}

# The gateway's credential for the OBO exchange (lab/out/mail.env, mode 0600).
resource "azuread_application_password" "mail" {
  application_id = azuread_application.mail.id
  display_name   = "agentgateway OBO"
  end_date       = timeadd(timestamp(), "4320h") # 180 days; `tofu apply` again to rotate
  lifecycle {
    ignore_changes = [end_date]
  }
}

# Botabot (the desktop app) may ask for a token for the mail app (its required_resource_access
# is in main.tf), to hand the broker when you link mail. Admin-consented so linking doesn't stop
# at a consent screen.
resource "azuread_service_principal_delegated_permission_grant" "botabot_mail" {
  service_principal_object_id          = azuread_service_principal.botabot.object_id
  resource_service_principal_object_id = azuread_service_principal.mail.object_id
  claim_values                         = ["access_as_user"]
}

# ---------------------------------------------------------------------------
# The people whose mail the lab reads: existing Microsoft 365 users in this tenant, with
# mailboxes (Business Basic). Two, so the proof can show that one person's session can't
# read the other's mail.
# ---------------------------------------------------------------------------

variable "mail_users" {
  description = "UPNs of existing users with mailboxes who may link their mail to Botabot."
  type        = list(string)
  default     = ["sam@insightfullens.com", "jamie@insightfullens.com"]
}

data "azuread_user" "mail" {
  for_each            = toset(var.mail_users)
  user_principal_name = each.key
}

locals {
  # Owners (whoever runs tofu) already have Botabot.User from main.tf and get Botabot.Mail below.
  mail_people = { for k, u in data.azuread_user.mail : k => u.object_id if !contains(local.owners, u.object_id) }
}

# They use Botabot (server role) and may link their mail (mail role). So may you.
resource "azuread_app_role_assignment" "mail_users_server" {
  for_each            = local.mail_people
  app_role_id         = random_uuid.server_role_user.result
  principal_object_id = each.value
  resource_object_id  = azuread_service_principal.server.object_id
}

resource "azuread_app_role_assignment" "mail_users_mail" {
  for_each            = merge(local.mail_people, { for o in local.owners : "owner-${o}" => o })
  app_role_id         = random_uuid.mail_role_user.result
  principal_object_id = each.value
  resource_object_id  = azuread_service_principal.mail.object_id
}

resource "local_sensitive_file" "mail_env" {
  filename        = "${path.module}/../out/mail.env"
  file_permission = "0600"
  content = join("\n", [
    "MAIL_TENANT_ID=${local.tenant_id}",
    "MAIL_CLIENT_ID=${azuread_application.mail.client_id}",
    "MAIL_CLIENT_SECRET=${azuread_application_password.mail.value}",
    "MAIL_SCOPE=api://${azuread_application.mail.client_id}/access_as_user",
    "MAIL_TOKEN_ENDPOINT=https://login.microsoftonline.com/${local.tenant_id}/oauth2/v2.0/token",
    "CALLBACK_URL=${local.mail_callback_url}",
    "",
  ])
}

output "mail_users" {
  value = var.mail_users
}
