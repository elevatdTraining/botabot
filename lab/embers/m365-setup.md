# Microsoft 365 setup for Navi (Sam runs this himself)

Navi's mailbox is `navi@insightfullens.com`. You are the tenant admin; nothing here is automated.
Navi gets **no** FullAccess and **no** SendAs on its mailbox, and Navi cannot send mail as anyone.

## 1. Exchange Online PowerShell

```powershell
Connect-ExchangeOnline -UserPrincipalName sam@insightfullens.com

# Only people inside the tenant can mail Navi.
Set-Mailbox navi@insightfullens.com -RequireSenderAuthenticationEnabled $true

# Your calendar: Navi can edit it (Outlook: "Can edit").
Add-MailboxFolderPermission -Identity sam@insightfullens.com:\Calendar `
  -User navi@insightfullens.com -AccessRights Editor

# Your Inbox: Navi can read it (Outlook: "Reviewer").
Add-MailboxFolderPermission -Identity sam@insightfullens.com:\Inbox `
  -User navi@insightfullens.com -AccessRights Reviewer
```

If the check says the Inbox isn't reachable (Graph cannot open `mailFolders/inbox` as Navi), also
let Navi see the mailbox root:

```powershell
Add-MailboxFolderPermission -Identity sam@insightfullens.com:\ `
  -User navi@insightfullens.com -AccessRights Reviewer
# or, narrower: -AccessRights FolderVisible
```

If a permission already exists, use `Set-MailboxFolderPermission` with the same arguments.

Outlook equivalent: right-click the Calendar, Sharing permissions, add navi@, *Can edit*; right-click
Inbox, Properties, Permissions, add navi@, *Reviewer*.

## 2. Teams PowerShell: Navi is internal-only

```powershell
Connect-MicrosoftTeams

New-CsExternalAccessPolicy -Identity EmberInternalOnly `
  -EnableFederationAccess $false -EnablePublicCloudAccess $false -EnableTeamsConsumerAccess $false
Grant-CsExternalAccessPolicy -Identity navi@insightfullens.com -PolicyName EmberInternalOnly
```

Policies can take a few hours to apply. Whether they applied to an agent user is spike 4, part 2:
record the answer in the ledger.

## 3. Check

```sh
lab/embers/ember-check.sh setup
```

It reads only, using your `az` sign-in. The calendar check needs `Calendars.Read` on the az token; if it says 403, run `az login --scope https://graph.microsoft.com/Calendars.Read` and retry. Expected: every line `ok` (the Inbox line may say
`skipped` until `ms-broker ember-check` has an inbox probe). Graph cannot read the Exchange or Teams
settings above, so the script prints them as a reminder: confirm them yourself.
