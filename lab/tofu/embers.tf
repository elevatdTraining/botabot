# ---------------------------------------------------------------------------
# Embers: personal agents with an Entra identity of their own (lab/embers/*.md)
# ---------------------------------------------------------------------------
#
# Each ember file gives, for the ember <name>:
#   - an agent identity botabot-lab-ember-<name>, from Botabot's blueprint (agents.tf);
#   - an agent user <name>@insightfullens.com whose parent is that agent identity, sponsored by
#     the file's `sponsor`, with one license (var.ember_license_sku) for its mailbox and Teams;
#   - one admin-consented delegated grant on Microsoft Graph, exactly local.ember_graph_scopes;
#   - the server's Botabot.User role for the agent user (main.tf), so kagent accepts its token.
# The agent user has no password and no key: it signs in only through its agent identity
# (blueprint's SPIRE credential → agent identity → user_fic), so no secret exists anywhere.
#
# And one identity that is not an ember: "Botabot approvals" (botabot-lab-approvals), the only
# thing that sends an ember's approved mail, as the sponsor (Mail.Send, and Teams replies from the sponsor: ChatMessage.Send, Chat.Create).
#
# The agent identities and agent users are made by agentid.sh (see agents.tf for why).

variable "ember_license_sku" {
  description = "skuPartNumber of the license each ember's agent user gets (Exchange Online + Teams)."
  type        = string
  default     = "O365_BUSINESS_ESSENTIALS" # Microsoft 365 Business Basic
}

locals {
  # Every lab/embers/*.md that starts with a `---` line (front matter), but the shared
  # preamble; other .md files there (m365-setup.md) are notes, not embers. Same rule as
  # ember.py's ember_files. Front matter is plain YAML between the first two `---` lines:
  # {name, sponsor, kind, listens, can}.
  ember_files = [
    for f in fileset("${path.module}/../embers", "*.md") : f
    if f != "preamble.md" && startswith(file("${path.module}/../embers/${f}"), "---\n")
  ]
  embers = {
    for f in local.ember_files :
    lower(yamldecode(split("---", file("${path.module}/../embers/${f}"))[1]).name) =>
    yamldecode(split("---", file("${path.module}/../embers/${f}"))[1])
  }
  ember_domain = "insightfullens.com"
  ember_upns   = { for k, e in local.embers : k => "${k}@${local.ember_domain}" }

  # The ceiling for every ember (plan Global Constraints): reads mail, never writes or sends it.
  ember_graph_scopes = "Mail.Read Mail.Read.Shared Chat.Read Chat.Create ChatMessage.Send Calendars.ReadBasic Calendars.ReadWrite.Shared User.ReadBasic.All"

  # Agent identity key (displayName botabot-lab-<key>) → Graph scopes.
  ember_identities = merge(
    { for k, e in local.embers : "ember-${k}" => local.ember_graph_scopes },
    { approvals = "Mail.Send ChatMessage.Send Chat.Create" },
  )
}

# The sponsors, by UPN from the ember files.
data "azuread_user" "ember_sponsor" {
  for_each            = local.embers
  user_principal_name = each.value.sponsor
}

# ---------------------------------------------------------------------------
# Agent identities (script), read back, and their one grant each
# ---------------------------------------------------------------------------

# Sponsors are set only at creation, as in agents.tf. An ember's identity is sponsored by its
# sponsor; the approvals identity by the lab's owners.
resource "terraform_data" "ember_agent" {
  for_each         = local.ember_identities
  triggers_replace = ["${var.prefix}-${each.key}"]
  input = {
    script    = "${path.module}/agentid.sh"
    name      = "${var.prefix}-${each.key}"
    blueprint = local.blueprint_name
    sponsors = (startswith(each.key, "ember-")
      ? data.azuread_user.ember_sponsor[trimprefix(each.key, "ember-")].object_id
    : join(",", local.owners))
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

  depends_on = [terraform_data.blueprint]
}

data "msgraph_resource" "ember_agent" {
  for_each    = local.ember_identities
  url         = "servicePrincipals/microsoft.graph.agentIdentity"
  api_version = "beta"
  query_parameters = {
    "$filter" = ["displayName eq '${var.prefix}-${each.key}'"]
  }
  response_export_values = {
    id = "value[0].id"
  }
  depends_on = [terraform_data.ember_agent]
}

locals {
  # For an agent identity id == appId (agents.tf).
  ember_agent_ids = { for k, d in data.msgraph_resource.ember_agent : k => d.output.id }
}

resource "msgraph_resource" "ember_grant" {
  for_each = local.ember_identities
  url      = "oauth2PermissionGrants"
  body = {
    clientId    = local.ember_agent_ids[each.key]
    consentType = "AllPrincipals"
    resourceId  = data.azuread_service_principal.msgraph.object_id
    scope       = each.value
  }
}

# ---------------------------------------------------------------------------
# Agent users (script), read back, and their license
# ---------------------------------------------------------------------------

# The sponsor is set only at creation. Destroy deletes and purges the agent user.
resource "terraform_data" "ember_user" {
  for_each         = local.embers
  triggers_replace = [local.ember_upns[each.key]]
  input = {
    script  = "${path.module}/agentid.sh"
    name    = each.value.name
    upn     = local.ember_upns[each.key]
    parent  = local.ember_agent_ids["ember-${each.key}"]
    sponsor = data.azuread_user.ember_sponsor[each.key].object_id
  }

  provisioner "local-exec" {
    command = "\"$SCRIPT\" agent-user-apply \"$NAME\" \"$UPN\" \"$PARENT\" \"$SPONSOR\""
    environment = {
      SCRIPT  = self.input.script
      NAME    = self.input.name
      UPN     = self.input.upn
      PARENT  = self.input.parent
      SPONSOR = self.input.sponsor
    }
  }

  provisioner "local-exec" {
    when    = destroy
    command = "\"$SCRIPT\" agent-user-destroy \"$UPN\""
    environment = {
      SCRIPT = self.input.script
      UPN    = self.input.upn
    }
  }

  # Agent users go before their agent identities on destroy.
  depends_on = [terraform_data.ember_agent]
}

data "msgraph_resource" "ember_user" {
  for_each    = local.embers
  url         = "users"
  api_version = "beta"
  query_parameters = {
    "$filter" = ["userPrincipalName eq '${local.ember_upns[each.key]}'"]
    "$select" = ["id,identityParentId"]
  }
  response_export_values = {
    id     = "value[0].id"
    parent = "value[0].identityParentId"
  }
  depends_on = [terraform_data.ember_user]
  lifecycle {
    postcondition {
      condition     = self.output.parent == local.ember_agent_ids["ember-${each.key}"]
      error_message = "${local.ember_upns[each.key]} is not the agent user of ${var.prefix}-ember-${each.key}."
    }
  }
}

locals {
  ember_user_ids = { for k, d in data.msgraph_resource.ember_user : k => d.output.id }
}

# The license's skuId, by part number (never a hard-coded GUID).
data "msgraph_resource" "subscribed_skus" {
  url = "subscribedSkus"
  response_export_values = {
    sku_id = "value[?skuPartNumber=='${var.ember_license_sku}'].skuId | [0]"
  }
  lifecycle {
    postcondition {
      condition     = self.output.sku_id != null
      error_message = "The tenant has no subscribed SKU ${var.ember_license_sku}."
    }
  }
}

# POST /v1.0/users/{id}/assignLicense. Runs on create; deleting the agent user frees the license.
resource "msgraph_resource_action" "ember_license" {
  for_each     = local.embers
  resource_url = "users/${local.ember_user_ids[each.key]}"
  action       = "assignLicense"
  method       = "POST"
  body = {
    addLicenses    = [{ skuId = data.msgraph_resource.subscribed_skus.output.sku_id }]
    removeLicenses = []
  }
}

# ---------------------------------------------------------------------------
# lab/out/embers.env for ms-broker (ids only, no secrets)
# ---------------------------------------------------------------------------

locals {
  # <name>=<agent identity appId>:<agent user oid>:<sponsor oid>,...
  ember_ids_setting = join(",", [
    for k, e in local.embers :
    "${k}=${local.ember_agent_ids["ember-${k}"]}:${local.ember_user_ids[k]}:${data.azuread_user.ember_sponsor[k].object_id}"
  ])
}

resource "local_file" "embers_env" {
  filename        = "${path.module}/../out/embers.env"
  file_permission = "0644"
  content = join("\n", [
    "EMBER_IDS=${local.ember_ids_setting}",
    "APPROVALS_APP_ID=${local.ember_agent_ids["approvals"]}",
    "",
  ])
}

output "ember_ids" {
  value = local.ember_ids_setting
}
