# infra/tailnet: the tailnet as code

OpenTofu owns the tailnet's **policy file** (tags, grants, SSH, auto-approvers) and the
**OAuth clients** cluster operators use. It is kept apart from `lab/tofu` on purpose: personal
devices and other clusters share this tailnet, so tearing the lab down must never touch it.

| Managed here | Not managed here |
| --- | --- |
| Policy file (`policy.hujson`, all of it) | Devices joining (people sign in; operators auth with their client) |
| OAuth client for the botabot-lab operator → `lab/out/tailscale.env` | The bootstrap "tofu" OAuth client (chicken and egg) |
| Later: DNS / MagicDNS, tailnet settings, device tags | Removing stale devices (one-off, admin console) |

**Rule once this is applied:** change the policy by editing `policy.hujson` and running
`tofu apply`, never in the admin console. A console edit gets reverted by the next apply.

## One-time setup

### 1. Create the bootstrap OAuth client (by hand, once)

The client needs a tag, because Auth Keys write requires one. It can only create keys and child
clients for its own tags or tags those tags own, so first give it a `tag:tofu` that owns the
k8s tags. In the admin console, open **Access controls** and add to `tagOwners`. Merge with
any existing entries and keep their owners. This is the only time you edit the policy by hand:

```jsonc
"tagOwners": {
  "tag:tofu":         ["autogroup:admin"],
  "tag:k8s-operator": ["autogroup:admin", "tag:tofu"],
  "tag:k8s":          ["tag:k8s-operator", "tag:tofu"],
},
```

Then go to **Settings → OAuth clients → Generate OAuth client**
(login.tailscale.com/admin/settings/oauth):

- Description: `tofu (infra/tailnet)`
- Scopes, **write** access: **Policy File**, **OAuth Keys**, **Devices: Core**, **Auth Keys**,
  **Services**. Add **DNS** too if you'll manage DNS here later.
- Tag: **`tag:tofu`** on each scope that asks for one.

Copy the ID and secret into `infra/tailnet/.env` (git-ignored). The secret is only shown once.

```sh
TAILSCALE_OAUTH_CLIENT_ID=...
TAILSCALE_OAUTH_CLIENT_SECRET=tskey-client-...
```

Why the extra scopes: an OAuth client can only create another client with scopes and tags it
holds itself. The operator's client needs Devices: Core, Auth Keys and Services, so this one
needs them too.

### 2. Pull in the current policy exactly as it is

```sh
nix develop .#lab
cd infra/tailnet
set -a; . ./.env; set +a
./fetch-policy.sh                     # writes policy.hujson, byte for byte
tofu init
tofu import tailscale_acl.policy acl
tofu plan -target=tailscale_acl.policy   # must say: No changes
```

Don't go on until that plan shows **no changes**. That proves tofu holds your real policy and
won't overwrite anything.

### 3. Check the operator tags in `policy.hujson`

Step 1 added `tag:tofu`, `tag:k8s-operator` and `tag:k8s` in the console, so the policy you
fetched already has them. Just confirm they're there. From now on, change them only here.

### 4. Allow only you to reach the lab's exposed services

The kagent UI trusts its proxy and does no sign-in of its own, so only admins should reach it.
Add a grant for your own login. Replace `<you>@github` with the login shown at the top right of
the admin console:

```jsonc
"grants": [
  // ... existing grants ...
  { "src": ["<you>@github"], "dst": ["tag:k8s"], "ip": ["443", "80"] },
],
```

If your policy still uses the older `"acls"` section with a catch-all
`{"action":"accept","src":["*"],"dst":["*:*"]}`, everyone on the tailnet can reach everything.
Narrowing that is the main cleanup this stack is for. Do it in a separate, reviewed apply.

### 5. Apply

```sh
tofu plan     # review: the policy diff (your step 3–4 edits) + 1 OAuth client + lab/out/tailscale.env
tofu apply
```

This writes `lab/out/tailscale.env` (mode 0600), which the lab's operator install reads.

## Tidying up (later, one at a time)

- Remove devices offline for months (admin console → Machines; for example the old Apple TVs and
  `arakkis`). Not managed in code.
- Turn on key expiry for servers you've disabled it for, or tag them so the expiry rules are
  explicit.
- Move DNS settings into this stack (`tailscale_dns_nameservers`, `tailscale_dns_preferences`).

## State

`terraform.tfstate` lives only in this folder on your laptop (git-ignored), and it holds the
operator's OAuth secret. Keep it out of git and backups you share. If it's lost, nothing on the
tailnet breaks: `./fetch-policy.sh`, `tofu import tailscale_acl.policy acl`, and import the
device tags and the Service the same way; the operator's OAuth client would be recreated and
the old one deleted in the admin console. (That client and the `botabot-lab` device's tags served
the retired Azure VM; anvil-lab's operator signs in keylessly: `main.tf`.)
