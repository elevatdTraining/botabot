# ---------------------------------------------------------------------------
# The link client: how a person links to the Agent ID blueprint, once
# ---------------------------------------------------------------------------
#
#   person ──(sign in, auth code + PKCE)──► botabot-lab-link ──► broker keeps a refresh token
#   broker ──(refresh grant as this app)──► token for api://<blueprint>/access_as_user (aud = blueprint)
#          ──► three-step exchange as the agent identities (agents.tf) ──► Graph / Botabot API
#
# Why a separate app: the blueprint itself can't be an authorization-code client. Entra refuses
# it at the authorize endpoint: AADSTS82018 "Response types other than none are not allowed for
# agent blueprints and agent Identities" (lab/agentid-link-check.sh, 2026-12-14).
#
# Credential: no secret. Like the blueprint, it trusts the broker's identity (the lab VM's managed
# identity, and ms-broker's SPIRE JWT-SVID on anvil-lab), so the broker redeems codes and
# refreshes with client_assertion = that token.
#
# Consent: admin-consented with AllPrincipals delegated grants (to the blueprint's access_as_user,
# and to Graph's openid + offline_access), not preAuthorizedApplications on the blueprint.
# Preauthorization covers only the blueprint's own scope, so openid/offline_access would still
# prompt; the grants cover both, need no third PATCH of the blueprint's `api` object (and its
# appId-ordering quirk), and are the pattern the retired plain mail app used.

resource "azuread_application" "link" {
  display_name     = "${var.prefix}-link"
  sign_in_audience = "AzureADMyOrg"
  owners           = local.owners
  notes            = "Botabot link client: people link once to the Agent ID blueprint's access_as_user; ms-broker keeps the refresh token."

  # The broker redeems the link's code here (confidential client: federated credential + PKCE).
  web {
    redirect_uris = [local.link_callback_url]
  }

  required_resource_access {
    resource_app_id = local.blueprint_app_id
    resource_access {
      id   = random_uuid.blueprint_scope.result
      type = "Scope"
    }
  }

  required_resource_access {
    resource_app_id = data.azuread_application_published_app_ids.well_known.result["MicrosoftGraph"]
    dynamic "resource_access" {
      for_each = ["openid", "offline_access"]
      content {
        id   = data.azuread_service_principal.msgraph.oauth2_permission_scope_ids[resource_access.value]
        type = "Scope"
      }
    }
  }

  # The blueprint's scope must exist before an app may require it.
  depends_on = [msgraph_update_resource.blueprint_api]
}

resource "azuread_service_principal" "link" {
  client_id = azuread_application.link.client_id
  owners    = local.owners
}

resource "azuread_application_federated_identity_credential" "link" {
  application_id = azuread_application.link.id
  display_name   = "${var.prefix}-broker"
  description    = "The lab VM's managed identity (ms-broker gets its token from IMDS)."
  issuer         = "https://login.microsoftonline.com/${local.tenant_id}/v2.0"
  subject        = azurerm_user_assigned_identity.broker.principal_id
  audiences      = ["api://AzureADTokenExchange"]
}

resource "azuread_application_federated_identity_credential" "link_spire" {
  application_id = azuread_application.link.id
  display_name   = "${var.prefix}-broker-spire"
  description    = "ms-broker's SPIRE JWT-SVID on the anvil-lab EKS cluster."
  issuer         = local.spire_issuer
  subject        = local.spire_subject
  audiences      = ["api://AzureADTokenExchange"]
}

# The blueprint principal (the resource side of the grant below).
data "msgraph_resource" "blueprint_principal" {
  url = "servicePrincipals"
  query_parameters = {
    "$filter" = ["appId eq '${local.blueprint_app_id}'"]
  }
  response_export_values = {
    id = "value[0].id"
  }
  depends_on = [terraform_data.blueprint]
}

resource "azuread_service_principal_delegated_permission_grant" "link_blueprint" {
  service_principal_object_id          = azuread_service_principal.link.object_id
  resource_service_principal_object_id = data.msgraph_resource.blueprint_principal.output.id
  claim_values                         = ["access_as_user"]
  depends_on                           = [msgraph_update_resource.blueprint_api]
}

resource "azuread_service_principal_delegated_permission_grant" "link_graph" {
  service_principal_object_id          = azuread_service_principal.link.object_id
  resource_service_principal_object_id = data.azuread_service_principal.msgraph.object_id
  claim_values                         = ["openid", "offline_access"]
}

output "link_app_id" {
  value = azuread_application.link.client_id
}
