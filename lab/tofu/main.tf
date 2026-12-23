# Entra ID setup for the Botabot + kagent + agentgateway lab.
#
# Works on a free Entra tenant. Entra *Agent ID* (agent identity blueprints) needs
# Frontier / Agent 365 licensing, so each agent is modelled as a regular app
# registration with the same token shape: the user's token is issued *to the
# agent's API*, and the agent can later OBO-exchange it for downstream tokens.
#
#   az login --tenant <your-tenant> --allow-no-subscriptions
#   tofu init && tofu apply

terraform {
  required_version = ">= 1.8"
  required_providers {
    azuread = { source = "hashicorp/azuread", version = "~> 3.10" }
    random  = { source = "hashicorp/random", version = "~> 3.7" }
    local   = { source = "hashicorp/local", version = "~> 2.5" }
    # Entra Agent ID objects (agents.tf): azuread has no Agent ID resources.
    msgraph = { source = "microsoft/msgraph", version = "~> 0.6" }
  }
}

provider "azuread" {}

variable "prefix" {
  description = "Prefix for every object this lab creates."
  type        = string
  default     = "botabot-lab"
}

variable "agents" {
  description = "kagent agents to protect, keyed by a short name, value = namespace/name."
  type        = map(string)
  default = {
    k8s = "kagent/k8s-agent"
  }
}

variable "create_outsider" {
  description = "Create a test user who is NOT in the operators group (to see a 403)."
  type        = bool
  default     = true
}

data "azuread_client_config" "current" {}

data "azuread_domains" "initial" {
  only_initial = true
}

data "azuread_application_published_app_ids" "well_known" {}

data "azuread_service_principal" "msgraph" {
  client_id = data.azuread_application_published_app_ids.well_known.result["MicrosoftGraph"]
}

locals {
  owners     = [data.azuread_client_config.current.object_id]
  domain     = data.azuread_domains.initial.domains[0].domain_name
  tenant_id  = data.azuread_client_config.current.tenant_id
  graph_oidc = ["openid", "profile", "offline_access", "User.Read"]
}

# ---------------------------------------------------------------------------
# Who may use the agents
# ---------------------------------------------------------------------------

resource "azuread_group" "operators" {
  display_name     = "${var.prefix}-operators"
  description      = "Allowed through agentgateway to the lab's kagent agents."
  security_enabled = true
  owners           = local.owners
  members          = local.owners
}

resource "random_password" "outsider" {
  count   = var.create_outsider ? 1 : 0
  length  = 24
  special = true
}

resource "azuread_user" "outsider" {
  count                 = var.create_outsider ? 1 : 0
  user_principal_name   = "${var.prefix}-outsider@${local.domain}"
  display_name          = "Botabot lab outsider"
  password              = random_password.outsider[0].result
  force_password_change = false
  # Microsoft 365 setup moved it to the tenant's custom domain; keep whatever it has now.
  lifecycle {
    ignore_changes = [user_principal_name]
  }
}

# ---------------------------------------------------------------------------
# Downstream API the agents call on the user's behalf (phase 2: OBO demo)
# ---------------------------------------------------------------------------

resource "random_uuid" "whoami_scope" {}

resource "azuread_application" "whoami" {
  display_name     = "${var.prefix}-whoami-api"
  sign_in_audience = "AzureADMyOrg"
  owners           = local.owners

  # The URI is set by azuread_application_identifier_uri; don't let this resource remove it.
  lifecycle {
    ignore_changes = [identifier_uris]
  }

  api {
    requested_access_token_version = 2
    oauth2_permission_scope {
      id                         = random_uuid.whoami_scope.result
      value                      = "access_as_user"
      type                       = "User"
      enabled                    = true
      admin_consent_display_name = "Call whoami as the signed-in user"
      admin_consent_description  = "Lets an agent call the whoami demo API on behalf of the user."
      user_consent_display_name  = "Call whoami as you"
      user_consent_description   = "Lets an agent call the whoami demo API on your behalf."
    }
  }
}

resource "azuread_application_identifier_uri" "whoami" {
  application_id = azuread_application.whoami.id
  identifier_uri = "api://${azuread_application.whoami.client_id}"
}

resource "azuread_service_principal" "whoami" {
  client_id = azuread_application.whoami.client_id
  owners    = local.owners
}

# ---------------------------------------------------------------------------
# One API app per kagent agent (stand-in for an Entra agent identity)
# ---------------------------------------------------------------------------

resource "random_uuid" "agent_scope" {
  for_each = var.agents
}

resource "azuread_application" "agent" {
  for_each         = var.agents
  display_name     = "${var.prefix}-agent-${each.key}"
  sign_in_audience = "AzureADMyOrg"
  owners           = local.owners
  notes            = "kagent agent ${each.value}"

  # The URI is set by azuread_application_identifier_uri; don't let this resource remove it.
  lifecycle {
    ignore_changes = [identifier_uris]
  }

  # Put the user's security-group IDs in access tokens issued to this API,
  # so agentgateway can authorize on `groups`.
  group_membership_claims = ["SecurityGroup"]

  api {
    requested_access_token_version = 2
    oauth2_permission_scope {
      id                         = random_uuid.agent_scope[each.key].result
      value                      = "access_as_user"
      type                       = "User"
      enabled                    = true
      admin_consent_display_name = "Use ${each.value} as the signed-in user"
      admin_consent_description  = "Lets Botabot send work to the ${each.value} agent on behalf of the user."
      user_consent_display_name  = "Use ${each.value} as you"
      user_consent_description   = "Lets Botabot send work to the ${each.value} agent on your behalf."
    }
  }

  # The agent may exchange the user's token (OBO) for the whoami API.
  required_resource_access {
    resource_app_id = azuread_application.whoami.client_id
    resource_access {
      id   = random_uuid.whoami_scope.result
      type = "Scope"
    }
  }
}

resource "azuread_application_identifier_uri" "agent" {
  for_each       = var.agents
  application_id = azuread_application.agent[each.key].id
  identifier_uri = "api://${azuread_application.agent[each.key].client_id}"
}

resource "azuread_service_principal" "agent" {
  for_each  = var.agents
  client_id = azuread_application.agent[each.key].client_id
  owners    = local.owners
}

# Let the Azure CLI request tokens for the agent API, so lab/smoke.sh can test
# the gateway with `az account get-access-token --scope api://<agent>/access_as_user`.
resource "azuread_application_pre_authorized" "azure_cli" {
  for_each             = var.agents
  application_id       = azuread_application.agent[each.key].id
  authorized_client_id = "04b07795-8ddb-461a-bbee-02f9e1bf7b46" # Microsoft Azure CLI
  permission_ids       = [random_uuid.agent_scope[each.key].result]
}

# Admin consent: agent -> whoami (so OBO works without a user consent prompt).
resource "azuread_service_principal_delegated_permission_grant" "agent_whoami" {
  for_each                             = var.agents
  service_principal_object_id          = azuread_service_principal.agent[each.key].object_id
  resource_service_principal_object_id = azuread_service_principal.whoami.object_id
  claim_values                         = ["access_as_user"]
}

# ---------------------------------------------------------------------------
# Botabot server API: the app signs in to this; the server checks the token's
# audience and the Botabot.User role, then talks to kagent for the user.
# ---------------------------------------------------------------------------

resource "random_uuid" "server_scope" {}
resource "random_uuid" "server_role_user" {}
resource "random_uuid" "server_role_admin" {}

resource "azuread_application" "server" {
  display_name     = "${var.prefix}-server"
  sign_in_audience = "AzureADMyOrg"
  owners           = local.owners
  notes            = "Botabot server API (Stage 1)"

  # The URI is set by azuread_application_identifier_uri; don't let this resource remove it.
  lifecycle {
    ignore_changes = [identifier_uris]
  }

  api {
    requested_access_token_version = 2
    oauth2_permission_scope {
      id                         = random_uuid.server_scope.result
      value                      = "access_as_user"
      type                       = "User"
      enabled                    = true
      admin_consent_display_name = "Use Botabot as the signed-in user"
      admin_consent_description  = "Lets the Botabot app call the Botabot server for the user."
      user_consent_display_name  = "Use Botabot as you"
      user_consent_description   = "Lets the Botabot app call the Botabot server for you."
    }
  }

  app_role {
    id                   = random_uuid.server_role_user.result
    value                = "Botabot.User"
    display_name         = "Botabot user"
    description          = "May use the Botabot server."
    allowed_member_types = ["User"]
    enabled              = true
  }

  app_role {
    id                   = random_uuid.server_role_admin.result
    value                = "Botabot.Admin"
    display_name         = "Botabot admin"
    description          = "May manage the Botabot server's agent catalog."
    allowed_member_types = ["User"]
    enabled              = true
  }
}

resource "azuread_application_identifier_uri" "server" {
  application_id = azuread_application.server.id
  identifier_uri = "api://${azuread_application.server.client_id}"
}

resource "azuread_service_principal" "server" {
  client_id = azuread_application.server.client_id
  owners    = local.owners
  # Only people assigned a role get a token for the server at all.
  app_role_assignment_required = true
}

# Let `az account get-access-token --scope api://<server>/access_as_user` work for testing.
resource "azuread_application_pre_authorized" "server_azure_cli" {
  application_id       = azuread_application.server.id
  authorized_client_id = "04b07795-8ddb-461a-bbee-02f9e1bf7b46" # Microsoft Azure CLI
  permission_ids       = [random_uuid.server_scope.result]
}

# Assigning a *group* to a role needs Entra ID P1, so the lab assigns its owners directly.
resource "azuread_app_role_assignment" "server_owner_user" {
  for_each            = toset(local.owners)
  app_role_id         = random_uuid.server_role_user.result
  principal_object_id = each.value
  resource_object_id  = azuread_service_principal.server.object_id
}

# Each ember's agent user (embers.tf) is a Botabot user too, so kagent's trusted proxy accepts
# the ember's own token.
resource "azuread_app_role_assignment" "server_ember_user" {
  for_each            = local.embers
  app_role_id         = random_uuid.server_role_user.result
  principal_object_id = local.ember_user_ids[each.key]
  resource_object_id  = azuread_service_principal.server.object_id
}

# The lab's owners are also its admins: /events (lab/cluster/events.yaml) needs Botabot.Admin.
resource "azuread_app_role_assignment" "server_owner_admin" {
  for_each            = toset(local.owners)
  app_role_id         = random_uuid.server_role_admin.result
  principal_object_id = each.value
  resource_object_id  = azuread_service_principal.server.object_id
}

# ---------------------------------------------------------------------------
# Botabot desktop app (public client, auth code + PKCE on a loopback port)
# ---------------------------------------------------------------------------

resource "azuread_application" "botabot" {
  display_name                   = "${var.prefix}-botabot"
  sign_in_audience               = "AzureADMyOrg"
  owners                         = local.owners
  fallback_public_client_enabled = true

  # Entra allows any port on http://localhost for native apps.
  public_client {
    redirect_uris = ["http://localhost"]
  }

  required_resource_access {
    resource_app_id = data.azuread_application_published_app_ids.well_known.result["MicrosoftGraph"]
    dynamic "resource_access" {
      for_each = ["openid", "profile", "offline_access", "User.Read"]
      content {
        id   = data.azuread_service_principal.msgraph.oauth2_permission_scope_ids[resource_access.value]
        type = "Scope"
      }
    }
  }

  required_resource_access {
    resource_app_id = azuread_application.server.client_id
    resource_access {
      id   = random_uuid.server_scope.result
      type = "Scope"
    }
  }

  dynamic "required_resource_access" {
    for_each = var.agents
    content {
      resource_app_id = azuread_application.agent[required_resource_access.key].client_id
      resource_access {
        id   = random_uuid.agent_scope[required_resource_access.key].result
        type = "Scope"
      }
    }
  }

  # The Agent ID blueprint's access_as_user (agents.tf): the app's approval token, sent with each
  # approve of an ember's card; "Botabot approvals" (an agent identity) takes only an assertion
  # issued to the blueprint for its on-behalf-of exchange.
  required_resource_access {
    resource_app_id = local.blueprint_app_id
    resource_access {
      id   = random_uuid.blueprint_scope.result
      type = "Scope"
    }
  }

  # The blueprint's scope must exist before an app may require it.
  depends_on = [msgraph_update_resource.blueprint_api]
}

resource "azuread_service_principal" "botabot" {
  client_id = azuread_application.botabot.client_id
  owners    = local.owners
}

# Admin consent so sign-in doesn't stop at a consent screen.
resource "azuread_service_principal_delegated_permission_grant" "botabot_graph" {
  service_principal_object_id          = azuread_service_principal.botabot.object_id
  resource_service_principal_object_id = data.azuread_service_principal.msgraph.object_id
  claim_values                         = local.graph_oidc
}

resource "azuread_service_principal_delegated_permission_grant" "botabot_server" {
  service_principal_object_id          = azuread_service_principal.botabot.object_id
  resource_service_principal_object_id = azuread_service_principal.server.object_id
  claim_values                         = ["access_as_user"]
}

# The approval token (api://<blueprint>/access_as_user), as the link client's grant (link.tf).
resource "azuread_service_principal_delegated_permission_grant" "botabot_blueprint" {
  service_principal_object_id          = azuread_service_principal.botabot.object_id
  resource_service_principal_object_id = data.msgraph_resource.blueprint_principal.output.id
  claim_values                         = ["access_as_user"]
  depends_on                           = [msgraph_update_resource.blueprint_api]
}

resource "azuread_service_principal_delegated_permission_grant" "botabot_agent" {
  for_each                             = var.agents
  service_principal_object_id          = azuread_service_principal.botabot.object_id
  resource_service_principal_object_id = azuread_service_principal.agent[each.key].object_id
  claim_values                         = ["access_as_user"]
}

# ---------------------------------------------------------------------------
# Outputs for the cluster scripts and for Botabot
# ---------------------------------------------------------------------------

locals {
  agent_outputs = {
    for k, ns_name in var.agents : k => {
      agent     = ns_name
      client_id = azuread_application.agent[k].client_id
      scope     = "api://${azuread_application.agent[k].client_id}/access_as_user"
    }
  }
}

# Consumed by lab/up.sh (gateway JWT + authorization policy).
resource "local_file" "lab_json" {
  filename        = "${path.module}/../out/lab.json"
  file_permission = "0644"
  content = jsonencode({
    tenant_id          = local.tenant_id
    issuer             = "https://login.microsoftonline.com/${local.tenant_id}/v2.0"
    jwks_uri           = "https://login.microsoftonline.com/${local.tenant_id}/discovery/v2.0/keys"
    operators_group_id = azuread_group.operators.object_id
    botabot_client_id  = azuread_application.botabot.client_id
    server = {
      client_id = azuread_application.server.client_id
      scope     = "api://${azuread_application.server.client_id}/access_as_user"
    }
    whoami = {
      client_id = azuread_application.whoami.client_id
      scope     = "api://${azuread_application.whoami.client_id}/access_as_user"
    }
    agents = local.agent_outputs
  })
}

# Consumed by Botabot (copy to auth.json in Botabot's config folder; lab/up.sh does this).
resource "local_file" "botabot_auth" {
  filename        = "${path.module}/../out/botabot-auth.json"
  file_permission = "0644"
  content = jsonencode({
    tenant_id = local.tenant_id
    client_id = azuread_application.botabot.client_id
    agent_scopes = {
      for k, a in local.agent_outputs : a.agent => a.scope
    }
    # The approval token's scope (src/auth.rs approval_scope): approving an ember's card.
    approval_scope = "api://${local.blueprint_app_id}/access_as_user"
  })
}

output "tenant_id" {
  value = local.tenant_id
}

output "botabot_client_id" {
  value = azuread_application.botabot.client_id
}

output "server" {
  value = {
    client_id = azuread_application.server.client_id
    scope     = "api://${azuread_application.server.client_id}/access_as_user"
  }
}

# Environment for `cargo run -p botabot-server` against this tenant.
resource "local_file" "server_env" {
  filename        = "${path.module}/../out/server.env"
  file_permission = "0644"
  content = join("\n", [
    "BOTABOT_TENANT_ID=${local.tenant_id}",
    "BOTABOT_SERVER_CLIENT_ID=${azuread_application.server.client_id}",
    "BOTABOT_DESKTOP_CLIENT_ID=${azuread_application.botabot.client_id}",
    "BOTABOT_SERVER_SCOPE=api://${azuread_application.server.client_id}/access_as_user",
    "BOTABOT_REQUIRED_ROLE=Botabot.User",
    "",
  ])
}

output "operators_group_id" {
  value = azuread_group.operators.object_id
}

output "agents" {
  value = local.agent_outputs
}

output "outsider_upn" {
  value = var.create_outsider ? azuread_user.outsider[0].user_principal_name : null
}

output "outsider_password" {
  value     = var.create_outsider ? random_password.outsider[0].result : null
  sensitive = true
}
