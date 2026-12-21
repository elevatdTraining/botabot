# ---------------------------------------------------------------------------
# Entra Agent ID: one blueprint for Botabot, one agent identity per kagent agent
# ---------------------------------------------------------------------------
#
# How the objects are made: the blueprint, its blueprint principal and the agent identities
# are created by a SCRIPT (agentid.sh, az rest), run from terraform_data provisioners, and
# read back with msgraph_resource data sources. The blueprint create (POST /applications
# with @odata.type Microsoft.Graph.AgentIdentityBlueprint) needs the `OData-Version: 4.0`
# header, and msgraph_resource 0.6 has no way to send a header on create: its Create call
# passes only query parameters and retry options (internal/services/msgraph_resource.go),
# and its client sets only Accept plus options.Headers, which nothing on msgraph_resource
# fills. Everything else here (the blueprint's scope, URI and redirect, the permission
# grants, the federated credential) is plain Graph, so it's msgraph resources.
#
# The broker's credential has no secret: a user-assigned managed identity on the lab VM
# (attached by `lab/vm.sh identity`) is the blueprint's federated credential. The broker
# gets its token from the VM's metadata service, so anything that reaches IMDS can mint any
# agent's token: egress allows IMDS for ms-broker only.
#
# Needs (beyond main.tf): an az CLI login with a subscription that holds botabot-lab-rg
# (`lab/vm.sh create` makes it), and Graph rights to create applications and grants.
#
#   tofu apply                      # creates everything below and lab/out/agents.env
#   tofu destroy                    # the script deletes AND purges the Agent ID objects

provider "msgraph" {}

provider "azurerm" {
  features {}
  # Subscription: ARM_SUBSCRIPTION_ID, else the az CLI's current account.
  resource_provider_registrations = "none"
}

variable "lab_resource_group" {
  description = "Resource group of the lab VM (lab/vm.sh creates it); the broker's managed identity lives there."
  type        = string
  default     = "botabot-lab-rg"
}

locals {
  blueprint_name = "${var.prefix}-agents"

  # kagent agent → agent identity (displayName botabot-lab-<key>).
  agent_identities = {
    assistant        = "kagent/assistant"
    mail             = "kagent/mail"
    probe            = "kagent/probe"
    "delegate-probe" = "kagent/delegate-probe"
    "mail-probe"     = "kagent/mail-probe"
  }

  # The hard ceiling: each agent identity may get exactly these delegated permissions, admin-
  # consented for everyone. Agent identities can't consent interactively, so nothing else gets in.
  agent_grants = {
    mail             = { resource = data.azuread_service_principal.msgraph.object_id, scope = "Mail.Read" }
    "mail-probe"     = { resource = data.azuread_service_principal.msgraph.object_id, scope = "Mail.Read" }
    assistant        = { resource = azuread_service_principal.server.object_id, scope = "access_as_user" }
    probe            = { resource = azuread_service_principal.server.object_id, scope = "access_as_user" }
    "delegate-probe" = { resource = azuread_service_principal.server.object_id, scope = "access_as_user" }
  }

  azure_cli_app_id = "04b07795-8ddb-461a-bbee-02f9e1bf7b46"
  server_scope     = "api://${azuread_application.server.client_id}/access_as_user"
}

# ---------------------------------------------------------------------------
# Blueprint and blueprint principal (script)
# ---------------------------------------------------------------------------

# Owners and sponsors are set only when the script creates an object: changing local.owners
# later updates this input but does not re-run the script or change existing objects.
resource "terraform_data" "blueprint" {
  triggers_replace = [local.blueprint_name]
  # Destroy-time provisioners may only use self, so everything they need is in input.
  input = {
    script = "${path.module}/agentid.sh"
    name   = local.blueprint_name
    owners = join(",", local.owners)
  }

  provisioner "local-exec" {
    command = "\"$SCRIPT\" blueprint-apply \"$NAME\" \"$OWNERS\""
    environment = {
      SCRIPT = self.input.script
      NAME   = self.input.name
      OWNERS = self.input.owners
    }
  }

  provisioner "local-exec" {
    when    = destroy
    command = "\"$SCRIPT\" blueprint-destroy \"$NAME\""
    environment = {
      SCRIPT = self.input.script
      NAME   = self.input.name
    }
  }
}

# The typed collection, the same one agentid.sh looks up (so a plain app can never match).
data "msgraph_resource" "blueprint" {
  url = "applications/microsoft.graph.agentIdentityBlueprint"
  query_parameters = {
    "$filter" = ["displayName eq '${local.blueprint_name}'"]
  }
  response_export_values = {
    id     = "value[0].id"
    app_id = "value[0].appId"
  }
  depends_on = [terraform_data.blueprint]
}

locals {
  blueprint_id     = data.msgraph_resource.blueprint.output.id
  blueprint_app_id = data.msgraph_resource.blueprint.output.app_id
}

# ---------------------------------------------------------------------------
# The blueprint as an API: people link to api://<blueprint>/access_as_user once, through the link
# client (link.tf). Botabot and Azure CLI may ask for it without consent.
# ---------------------------------------------------------------------------

resource "random_uuid" "blueprint_scope" {}

locals {
  # Defined once: both PATCHes below send it, because a PATCH replaces the whole `api` object.
  blueprint_scopes = [{
    id                      = random_uuid.blueprint_scope.result
    value                   = "access_as_user"
    type                    = "User"
    isEnabled               = true
    adminConsentDisplayName = "Let Botabot's agents work as the signed-in user"
    adminConsentDescription = "Lets Botabot's agents read the user's mail and ask other agents for help, as the user, within each agent's own permissions."
    userConsentDisplayName  = "Let Botabot's agents work for you"
    userConsentDescription  = "Lets Botabot's agents read your mail and ask other agents for help, as you, within each agent's own permissions."
  }]
}

# Two PATCHes: Graph rejects preAuthorizedApplications that name a scope created in the same
# request (400 "Permission Id that cannot be found in the AppPermissions sets"), so the scope
# goes first and the preauthorization second.
resource "msgraph_update_resource" "blueprint_api" {
  url = "applications/${local.blueprint_id}"
  body = {
    identifierUris = ["api://${local.blueprint_app_id}"]
    api = {
      requestedAccessTokenVersion = 2
      oauth2PermissionScopes      = local.blueprint_scopes
    }
    # No redirect: the blueprint can't be an authorization-code client (AADSTS82018). People
    # link through botabot-lab-link (link.tf), which owns the callback. An explicit empty list,
    # because leaving `web` out of the PATCH would keep the redirect registered earlier.
    web = {
      redirectUris = []
    }
  }
}

resource "msgraph_update_resource" "blueprint_preauth" {
  url = "applications/${local.blueprint_id}"
  body = {
    api = {
      requestedAccessTokenVersion = 2
      oauth2PermissionScopes      = local.blueprint_scopes
      # Sorted: Graph returns preAuthorizedApplications ordered by appId, so any other order
      # shows up as a permanent diff in every plan.
      preAuthorizedApplications = [
        for app in sort([azuread_application.botabot.client_id, local.azure_cli_app_id]) : {
          appId                  = app
          delegatedPermissionIds = [random_uuid.blueprint_scope.result]
        }
      ]
    }
  }
  depends_on = [msgraph_update_resource.blueprint_api]
  # A change to blueprint_api re-PATCHes api{} and can drop the preauthorized apps: re-apply
  # these after it every time (Task 2 review).
  lifecycle {
    replace_triggered_by = [msgraph_update_resource.blueprint_api]
  }
}

# ---------------------------------------------------------------------------
# Agent identities (script) and their permission grants
# ---------------------------------------------------------------------------

# Sponsors, as for the blueprint, are set only at creation.
resource "terraform_data" "agent" {
  for_each         = local.agent_identities
  triggers_replace = ["${var.prefix}-${each.key}"]
  input = {
    script    = "${path.module}/agentid.sh"
    name      = "${var.prefix}-${each.key}"
    blueprint = local.blueprint_name
    sponsors  = join(",", local.owners)
  }

  provisioner "local-exec" {
    command = "\"$SCRIPT\" agent-apply \"$NAME\" \"$BLUEPRINT\" \"$SPONSORS\""
    environment = {
      SCRIPT    = self.input.script
      NAME      = self.input.name
      BLUEPRINT = self.input.blueprint
      SPONSORS  = self.input.sponsors
    }
  }

  provisioner "local-exec" {
    when    = destroy
    command = "\"$SCRIPT\" agent-destroy \"$NAME\""
    environment = {
      SCRIPT = self.input.script
      NAME   = self.input.name
    }
  }

  # Agent identities go before the blueprint on destroy.
  depends_on = [terraform_data.blueprint]
}

# Only agent identities (the cast): botabot-lab-mail is also the plain mail app's principal.
data "msgraph_resource" "agent" {
  for_each    = local.agent_identities
  url         = "servicePrincipals/microsoft.graph.agentIdentity"
  api_version = "beta"
  query_parameters = {
    "$filter" = ["displayName eq '${var.prefix}-${each.key}'"]
  }
  response_export_values = {
    id = "value[0].id"
  }
  depends_on = [terraform_data.agent]
}

locals {
  # The agentIdentity cast has NO appId field, and its agentAppId is the BLUEPRINT's appId (the
  # same for all five), so never use it. For an agent identity id == appId (checked live: v1.0
  # servicePrincipals/{id}?$select=appId,id), so AGENT_IDS (the token requests' client_id) is
  # the object id.
  agent_app_ids    = { for k, d in data.msgraph_resource.agent : k => d.output.id }
  agent_object_ids = { for k, d in data.msgraph_resource.agent : k => d.output.id }
}

resource "msgraph_resource" "agent_grant" {
  for_each = local.agent_grants
  url      = "oauth2PermissionGrants"
  body = {
    clientId    = local.agent_object_ids[each.key]
    consentType = "AllPrincipals"
    resourceId  = each.value.resource
    scope       = each.value.scope
  }
}

# ---------------------------------------------------------------------------
# The blueprint's credential: the broker's managed identity, federated (no secret)
# ---------------------------------------------------------------------------

data "azurerm_resource_group" "lab" {
  name = var.lab_resource_group
}

resource "azurerm_user_assigned_identity" "broker" {
  name                = "${var.prefix}-broker"
  resource_group_name = data.azurerm_resource_group.lab.name
  location            = data.azurerm_resource_group.lab.location
  tags                = { purpose = "botabot-lab" }
}

resource "msgraph_resource" "blueprint_credential" {
  url = "applications/${local.blueprint_id}/federatedIdentityCredentials"
  body = {
    name        = "${var.prefix}-broker"
    description = "The lab VM's managed identity (ms-broker gets its token from IMDS)."
    issuer      = "https://login.microsoftonline.com/${local.tenant_id}/v2.0"
    subject     = azurerm_user_assigned_identity.broker.principal_id
    audiences   = ["api://AzureADTokenExchange"]
  }
}

# The same blueprint, trusting ms-broker's SPIRE JWT-SVID on anvil-lab (lab-on-eks). Kept next
# to the managed identity's credential above until that is retired (Task 9).
locals {
  spire_issuer  = "https://oidc.lab.anvilruntime.com"
  spire_subject = "spiffe://lab.anvilruntime.com/ns/mail/sa/ms-broker"
}

resource "msgraph_resource" "blueprint_credential_spire" {
  url = "applications/${local.blueprint_id}/federatedIdentityCredentials"
  body = {
    name        = "${var.prefix}-broker-spire"
    description = "ms-broker's SPIRE JWT-SVID on the anvil-lab EKS cluster."
    issuer      = local.spire_issuer
    subject     = local.spire_subject
    audiences   = ["api://AzureADTokenExchange"]
  }
}

# ---------------------------------------------------------------------------
# Outputs, and lab/out/agents.env for the broker (no secrets in it)
# ---------------------------------------------------------------------------

locals {
  agent_ids_setting = join(",", [
    for k, agent in local.agent_identities : "${agent}=${local.agent_app_ids[k]}"
  ])
}

resource "local_sensitive_file" "agents_env" {
  filename        = "${path.module}/../out/agents.env"
  file_permission = "0600"
  content = join("\n", [
    "BLUEPRINT_APP_ID=${local.blueprint_app_id}",
    "TENANT_ID=${local.tenant_id}",
    "UAMI_CLIENT_ID=${azurerm_user_assigned_identity.broker.client_id}",
    "AGENT_IDS=${local.agent_ids_setting}",
    "SERVER_SCOPE=${local.server_scope}",
    "CALLBACK_URL=${local.link_callback_url}",
    "LINK_APP_ID=${azuread_application.link.client_id}",
    "",
  ])
}

output "blueprint_app_id" {
  value = local.blueprint_app_id
}

output "uami_client_id" {
  value = azurerm_user_assigned_identity.broker.client_id
}

output "uami_id" {
  description = "Resource id of the broker's managed identity (lab/vm.sh identity attaches it)."
  value       = azurerm_user_assigned_identity.broker.id
}

output "agent_ids" {
  value = local.agent_ids_setting
}

output "server_scope" {
  value = local.server_scope
}

output "callback_url" {
  value = local.link_callback_url
}
