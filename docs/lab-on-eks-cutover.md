# Cutover runbook: Botabot's lab moves from the Azure VM to anvil-lab (Tasks 5 and 6)

Exact commands, in order. Everything Kubernetes is `--context anvil-lab`. No secret value is ever
echoed, typed, or passed as an argument: Secrets come from files (`--from-env-file`,
`--from-file`) or private temp files. Every file is applied through `step` or `stepf`
(`lab/cluster/cutover-helpers.sh`): it is refused if empty, diffed with the exit code shown, and
applied only after a "y".

No command line in this runbook carries a trailing `#` comment, so any single line can be pasted
on its own, whatever the shell's comment setting.

**Not migrated: kagent's own database.** Conversations, sessions and schedules live in the VM's
Postgres and stay there; on anvil-lab they start empty (the VM's disk keeps them for a rollback).
meter's PVC (conversation names, stars, usage) is not copied either. What is copied (step a.3):
the GitHub App's client secret and people's GitHub and Microsoft 365 links.

**Where to run:** the main checkout, `/Users/sam/botabot`, with branch `lab-on-eks-2` merged to
main and pulled (that is where `lab/out/` and `lab/tofu`'s state are). zsh or bash; no Python
packages beyond the standard library. In every shell you use, paste this first (the first line
lets zsh accept comments when typed interactively; it does nothing in bash):

```sh
[ -n "$ZSH_VERSION" ] && setopt interactivecomments
cd /Users/sam/botabot
. lab/cluster/cutover-helpers.sh
type step stepf kagent_upgrade
```

That defines `k` (kubectl on anvil-lab), `h` (helm on anvil-lab), `TS_HOST`
(botabot.snowy-geological.ts.net), `render`, `step FILE`, `stepf FILE`, `namespaces_file`,
`egress_part`, `copy_secret`, `copied_check`, `kagent_upgrade` and `JWT_OK`, and a private scratch
directory `$CUTOVER_TMP` (mode 700). `type` must list the three functions.

## 0. Before the sitting (can be days before)

1. **Entra redirect URI (lab/tofu).** The link app's redirect URI moves to
   `https://botabot.snowy-geological.ts.net/link/m365/callback` (variable `tailnet_host`, was
   `vm_tailnet_host`).
   ```sh
   cd /Users/sam/botabot/lab/tofu && tofu plan
   ```
   The plan must show exactly: `azuread_application.link` updated in place (`web.redirect_uris`
   only), `local_sensitive_file.agents_env` replaced (its `CALLBACK_URL=` line; the file is
   `lab/out/agents.env`), and the output `callback_url` changed. Nothing else uses the old host
   (checked: `link_callback_url` is used only by `link.tf`'s redirect URI, `agents.tf`'s
   agents.env and that output). Anything more in the plan is drift: stop and look. Then
   `tofu apply` and `cd /Users/sam/botabot`.
   From then on, Connect Microsoft 365 through the VM stops working (its redirect URI is gone).
2. **GitHub App.** `botabot-app` (elevatdTraining): Callback URL
   `https://botabot.snowy-geological.ts.net/github/callback` (done, Sam, 2026-12-22).
   BubbleTimeCapsule has no App yet: git-broker runs with elevatdTraining only (an organization
   without its `github-oauth-*` Secret is simply not offered).
3. **The cluster's values, in this checkout.** `lab/out/eks.json` exists only in the worktree so
   far; write it here (read-only against the cluster, the anvil repo's `tofu output` and EC2), then
   check:
   ```sh
   lab/cluster/eks-values.sh
   lab/cluster/eks-values.sh --check && python3 lab/cluster/egress.py --check
   ```
   `egress.py --check` must say `egress.yaml current`. If not, the cluster changed since the
   branch was written: rerun `python3 lab/cluster/egress.py`, read the diff, commit it.
4. **Break-glass kubectl.** Your context `anvil-lab` goes through anvil's Tailscale operator
   (`https://anvil-lab.snowy-geological.ts.net`, the API server proxy), and `egress.yaml` polices
   the `tailscale` namespace that operator runs in. If those rules are wrong you lose kubectl with
   them. Make sure you have another way in before step c.16 (the EKS public endpoint, if anvil's
   `public_access_cidrs` is set, via `aws eks update-kubeconfig --name anvil-lab --region us-east-2
   --alias anvil-lab-direct`; or anvil's own access). That is why step c applies the `tailscale`
   namespace's policies last and on their own.

## a. Namespaces, the state copy, then retire the VM

1. **Namespaces on anvil-lab**, with the pod-security labels their manifests give them
   (`restricted` for charts, delegate, git-broker, llm-guard, mail, meter, polygon; none for
   attic; `baseline` for attic-push). The copy below and `egress.yaml` need them all. The manifests
   re-apply the same Namespace documents later, with the same labels. `namespaces_file` prints the
   number of documents it wrote, 9:
   ```sh
   namespaces_file "$CUTOVER_TMP/namespaces.yaml"
   stepf "$CUTOVER_TMP/namespaces.yaml"
   k get ns attic attic-push charts delegate git-broker llm-guard mail meter polygon
   ```
   (`agentgateway-system`, `ate-system`, `default`, `kagent`, `podcertificate-controller-system`,
   `tailscale` exist already.)
2. **Start the VM** (it is deallocated) and wait for ssh over the tailnet (its `botabot-lab`
   device comes back online). **Keep this window short, and do a.3 and a.4 straight away:** a
   GitHub user token's refresh token is single-use, so if the VM's git-broker refreshes a link
   after it has been copied, the copy on anvil-lab holds a dead refresh token (that person then
   links GitHub again). Don't use Botabot against the VM meanwhile.
   ```sh
   az vm start -g BOTABOT-LAB-RG -n botabot-lab
   until ssh -o ConnectTimeout=5 botabot@botabot-lab true 2>/dev/null; do sleep 10; done; echo ssh up
   ssh botabot@botabot-lab kubectl get ns git-broker mail
   ```
3. **Copy the state (required).** The GitHub App's client id and secret, people's GitHub links and
   their Microsoft 365 links, from the VM's cluster to anvil-lab. Each Secret goes through a file in
   `$CUTOVER_TMP` (removed right after; only names are printed) and is created only if its export
   has data:
   ```sh
   copy_secret git-broker github-oauth-elevatd
   copy_secret git-broker $(ssh botabot@botabot-lab kubectl -n git-broker get secret -l app.kubernetes.io/managed-by=git-broker -o name | cut -d/ -f2)
   copy_secret mail $(ssh botabot@botabot-lab kubectl -n mail get secret -o name | cut -d/ -f2 | grep '^m365-link-')
   copied_check git-broker
   copied_check mail
   ```
   **Do not go on to a.4 unless both `copied_check` lines say `all copied`.** If one doesn't, the
   diff above it names what is missing: run `copy_secret` for those names and check again.
   A GitHub link holds the person's GitHub user token, which GitHub issued to the App, not to a
   host: it works from anvil-lab. A Microsoft 365 link holds a refresh token for the link app
   (same client id; the redirect URI is not part of it): it works too.
4. **Retire the VM**, only after both namespaces printed `all copied`. Its disk is kept: it is the
   rollback.
   ```sh
   az vm deallocate -g BOTABOT-LAB-RG -n botabot-lab
   ```
5. In the Tailscale admin console (Machines): remove `botabot-lab` (the VM). `botabot-lab-operator`
   (the kind cluster's operator, offline) can go too. No device named `botabot` may exist (none
   does today: checked with `tailscale status`).

## b. Secrets and ConfigMaps

The files below go in `$CUTOVER_TMP` (mode 700) and are removed right after use.

| # | File in lab/out | → Secret / ConfigMap | Namespace | Keys |
|---|---|---|---|---|
| 2 | `anthropic-wif.env` | ConfigMap `anthropic-wif` (exists already; not secret) | agentgateway-system | ANTHROPIC_ORGANIZATION_ID, ANTHROPIC_FEDERATION_RULE_ID, ANTHROPIC_SERVICE_ACCOUNT_ID, ANTHROPIC_WORKSPACE_ID |
| 3 | (cluster: Substrate's CA) | ConfigMap `ate-service-dns-ca` | agentgateway-system | ca.crt |
| 4 | `exa.env` (a bare value) | Secret `exa-api-key` | agentgateway-system | api-key |
| 5 | `linear.env` (a bare value) | Secret `linear-api-key` | agentgateway-system | api-key |
| 6 | `polygon.env` (a bare value) | Secret `polygon-api-key` | polygon | api-key |
| 7 | (random) | Secrets `meter-child-token` (meter and delegate), `meter-naming-token` (meter) | meter, delegate | token |
| 8 | `agents.env` + `lab.json` | Secret `ms-broker` | mail | BLUEPRINT_APP_ID, TENANT_ID, UAMI_CLIENT_ID, AGENT_IDS, SERVER_SCOPE, CALLBACK_URL, LINK_APP_ID, ENTRA_ISSUER, ENTRA_JWKS_URI, ENTRA_AUDIENCE, PERSON_CLIENTS, KAGENT_URL, STORE_NAMESPACE |
| 9 | (copied in a.3; by hand only if that failed) | Secret `github-oauth-elevatd` (elevatdTraining only: BubbleTimeCapsule has no App) | git-broker | client-id, client-secret |
| — | (copied in a.3) | Secrets `github-link-*` (git-broker), `m365-link-*` (mail) | git-broker, mail | the brokers' own keys |
| 10 | (random) | Secret `attic-token-key` | attic | rs256 |
| 11 | (Attic, after it runs: c.10) | Secret `attic-push-token` | attic-push | token |

Not used on anvil-lab: `agent-secrets.env`, `server.env` (the Botabot server's), `tailscale.env`
(the VM's operator; anvil's signs in keylessly), `botabot-auth.json`.

A Secret that already exists makes `create` fail: that is on purpose. To replace one, delete it
first (`k -n NAMESPACE delete secret NAME`).

2. `anthropic-wif` ConfigMap, re-applied from the file. Expect no diff, or only kubectl's
   last-applied annotation:
   ```sh
   k -n agentgateway-system create configmap anthropic-wif --from-env-file=lab/out/anthropic-wif.env --dry-run=client -o yaml > "$CUTOVER_TMP/anthropic-wif-cm.yaml"
   stepf "$CUTOVER_TMP/anthropic-wif-cm.yaml"
   ```
3. Substrate's CA for `llm-actors.yaml`. It is a public certificate; only `tls.crt` is read:
   ```sh
   k -n podcertificate-controller-system get secret service-dns-ca-pool -o jsonpath='{.data.tls\.crt}' | base64 -d > "$CUTOVER_TMP/ca.crt"
   k -n agentgateway-system create configmap ate-service-dns-ca --from-file=ca.crt="$CUTOVER_TMP/ca.crt" --dry-run=client -o yaml > "$CUTOVER_TMP/ca-cm.yaml"
   stepf "$CUTOVER_TMP/ca-cm.yaml"
   ```
4.–6. The three API keys. The files hold the bare key with a trailing newline; the newline is
   dropped so the Secret holds the key alone:
   ```sh
   for n in exa linear polygon; do tr -d '\r\n' < lab/out/$n.env > "$CUTOVER_TMP/$n"; done
   k -n agentgateway-system create secret generic exa-api-key --from-file=api-key="$CUTOVER_TMP/exa"; rm -f "$CUTOVER_TMP/exa"
   k -n agentgateway-system create secret generic linear-api-key --from-file=api-key="$CUTOVER_TMP/linear"; rm -f "$CUTOVER_TMP/linear"
   k -n polygon create secret generic polygon-api-key --from-file=api-key="$CUTOVER_TMP/polygon"; rm -f "$CUTOVER_TMP/polygon"
   ```
7. meter's two tokens (different, random), and the child token's copy for delegate-mcp:
   ```sh
   openssl rand -hex 32 | tr -d '\n' > "$CUTOVER_TMP/child"; openssl rand -hex 32 | tr -d '\n' > "$CUTOVER_TMP/naming"
   k -n meter create secret generic meter-child-token --from-file=token="$CUTOVER_TMP/child"
   k -n meter create secret generic meter-naming-token --from-file=token="$CUTOVER_TMP/naming"
   k -n delegate create secret generic meter-child-token --from-file=token="$CUTOVER_TMP/child"
   rm -f "$CUTOVER_TMP/child" "$CUTOVER_TMP/naming"
   ```
8. ms-broker. First check tofu has rewritten agents.env (step 0.1): the first line prints `ok`
   or nothing. The last line prints the key names only, the 13 above.
   ```sh
   grep -q "^CALLBACK_URL=https://$TS_HOST/link/m365/callback\$" lab/out/agents.env && echo ok
   cp lab/out/agents.env "$CUTOVER_TMP/ms-broker.env"
   jq -r '"ENTRA_ISSUER=\(.issuer)\nENTRA_JWKS_URI=\(.jwks_uri)\nENTRA_AUDIENCE=\(.server.client_id)"' lab/out/lab.json >> "$CUTOVER_TMP/ms-broker.env"
   jq -r '"PERSON_CLIENTS=\(.botabot_client_id),04b07795-8ddb-461a-bbee-02f9e1bf7b46"' lab/out/lab.json >> "$CUTOVER_TMP/ms-broker.env"
   printf '%s\n' KAGENT_URL=http://kagent-controller.kagent.svc.cluster.local:8083 STORE_NAMESPACE=mail >> "$CUTOVER_TMP/ms-broker.env"
   k -n mail create secret generic ms-broker --from-env-file="$CUTOVER_TMP/ms-broker.env"; rm -f "$CUTOVER_TMP/ms-broker.env"
   k -n mail get secret ms-broker -o json | jq -r '.data | keys[]'
   ```
9. GitHub OAuth, **only if a.3 did not copy `github-oauth-elevatd`**. Generate a new client secret
   for `botabot-app` on GitHub and copy it. Then the lines below write it to a file without
   echoing it, clear the clipboard, and remove the files right after the create:
   ```sh
   pbpaste > "$CUTOVER_TMP/client-secret"; pbcopy < /dev/null
   printf '%s' '<client id, Iv…>' > "$CUTOVER_TMP/client-id"
   k -n git-broker create secret generic github-oauth-elevatd --from-file=client-id="$CUTOVER_TMP/client-id" --from-file=client-secret="$CUTOVER_TMP/client-secret"
   rm -f "$CUTOVER_TMP/client-secret" "$CUTOVER_TMP/client-id"
   ```
   git-broker runs with elevatdTraining only: BubbleTimeCapsule has no App, so there is no
   `github-oauth-bubble`, and git-broker doesn't offer that organization.
10. Attic's signing key:
    ```sh
    openssl genrsa -traditional 4096 2>/dev/null | base64 | tr -d '\n' > "$CUTOVER_TMP/rs256"
    k -n attic create secret generic attic-token-key --from-file=rs256="$CUTOVER_TMP/rs256"; rm -f "$CUTOVER_TMP/rs256"
    ```

## c. Apply, in order

1. Check again (the control-plane ENIs rotate):
   ```sh
   lab/cluster/eks-values.sh --check && python3 lab/cluster/egress.py --check
   ```
2. **egress.yaml first**, without the `tailscale` namespace's three policies (Ruling 11: those go
   last, in step 16, with the break-glass ready). `egress_part` prints how many policies it wrote:
   33 here.
   ```sh
   egress_part out "$CUTOVER_TMP/egress-no-tailscale.yaml"
   stepf "$CUTOVER_TMP/egress-no-tailscale.yaml"
   ```
3. The model path:
   ```sh
   step lab/cluster/llm-guard.yaml
   step lab/cluster/anthropic-wif.yaml
   step lab/cluster/llm-gateway.yaml
   step lab/cluster/llm-actors.yaml
   ```
4. Git, with `git-not-botabot` before any Harness or Agent. The last line must find the policy
   before step 7:
   ```sh
   step lab/cluster/git-broker.yaml
   step lab/cluster/github-access.yaml
   k -n agentgateway-system get agentgatewaypolicy git-not-botabot
   ```
5. kagent's doors:
   ```sh
   step lab/cluster/kagent-gateway.yaml
   step lab/cluster/kagent-auth.yaml
   step lab/cluster/kagent-runtime.yaml
   ```
6. **kagent: trusted-proxy and the runtime gateway** (Ruling 12). The five keys live in
   `lab/cluster/install/values/kagent.yaml`, which anvil's `install.sh substrate` layers under its
   own values (`LAB_VALUES`, default `~/botabot/lab/cluster/install/values`, this main checkout:
   this branch must be merged and pulled first, or an anvil rerun installs the old file).
   `kagent_upgrade` shows, before anything changes:
   - the release history (note the current revision, 2 today, for the rollback);
   - the installed values, with `providers.anthropic.apiKey` left out;
   - the lab file's auth and runtime keys;
   - the controller settings from `helm upgrade --dry-run=server --hide-secret`. `--hide-secret`
     leaves out the rendered Secret `kagent-anthropic`, which holds the key (checked with helm
     4.3.2: a fake key appears in the plain dry-run and not with `--hide-secret`). The function also
     stops if the dry run still contains a Secret.

   Then it asks y/N, and only then upgrades (`--reuse-values -f lab/cluster/install/values/kagent.yaml
   --wait --wait-for-jobs --history-max 2 --timeout 5m`).
   ```sh
   kagent_upgrade
   k -n kagent get cm kagent-controller -o jsonpath='{.data.controller\.yaml}' | grep -E '^[[:space:]]*(mode|controlPlaneUrl|gatewayUrl):'
   ```
   Expect `mode: trusted-proxy` and both URLs on `kagent-runtime.agentgateway-system...:8080`.
   For kagent, this is equivalent to rerunning anvil's `install.sh substrate`. `--reuse-values`
   keeps anvil's two keys (snapshotLocation, guestImage) and the installed provider key. The lab
   file only adds the five keys, and anvil sets none of them; `helm template` of 1.0.1 with the
   lab file then anvil's gives trusted-proxy, oid, kubernetes and both runtime URLs.
   The upgrade is the safer of the two: it touches only the kagent release. `install.sh substrate`
   would also rerun its prerequisites (worker pools, Postgres) and every Substrate chart. From now
   on, an anvil rerun keeps these settings.
7. whoami and the harnesses:
   ```sh
   step lab/cluster/whoami-mcp.yaml
   step lab/cluster/claude-locked.yaml
   step lab/cluster/claude-noshell.yaml
   step lab/cluster/claude-assistant.yaml
   step lab/cluster/claude-forge.yaml
   ```
8. The tools. `exa.yaml` comes first: it makes the `tools` gateway the others hang off:
   ```sh
   step lab/cluster/exa.yaml
   step lab/cluster/polygon.yaml
   step lab/cluster/linear.yaml
   step lab/cluster/charts.yaml
   ```
9. Mail, meter, delegation, naming. meter comes before delegate, which takes its METER_* env from it:
   ```sh
   step lab/cluster/mail.yaml
   step lab/cluster/meter.yaml
   step lab/cluster/delegate.yaml
   step lab/cluster/namer.yaml
   ```
10. Attic, then the builder's token (Attic must be Ready). The token goes to a file first and the
    Secret is made only if that file is not empty, so a failed `make-token` makes no Secret
    (piping straight into `kubectl create` would make an empty one: a pipeline's status is its
    last command's unless pipefail is set, and it is off by default in both zsh and bash):
    ```sh
    step lab/attic/attic.yaml
    k -n attic rollout status deploy/attic --timeout=5m
    k -n attic exec deploy/attic -- atticadm -f /config/server.toml make-token --sub builder --validity 1y --pull forge --push forge --create-cache forge --configure-cache forge --configure-cache-retention forge > "$CUTOVER_TMP/attic-token"
    if [ -s "$CUTOVER_TMP/attic-token" ]; then k -n attic-push create secret generic attic-push-token --from-file=token="$CUTOVER_TMP/attic-token"; else echo "make-token gave nothing: no Secret made"; fi
    rm -f "$CUTOVER_TMP/attic-token"
    ```
    Unverified: that the image's admin binary is named `atticadm` on its PATH. If `exec` says not
    found, `k -n attic exec deploy/attic -- ls /bin` shows the name (nothing secret). If a Secret
    was made from a bad run, `k -n attic-push delete secret attic-push-token` before retrying.
    `push.sh` refuses a missing or empty token.
11. The agents:
    ```sh
    step lab/cluster/k8s-helper.yaml
    step lab/cluster/forge.yaml
    step lab/cluster/assistant.yaml
    step lab/cluster/probe.yaml
    ```
12. Fill Attic. It runs as a Job in attic-push and takes a while the first time:
    ```sh
    lab/attic/push.sh lab/forge/ts-starter
    ```
13. Checks d.1 to d.6 below, before the tailnet.
14. **The tailnet** (the VM is deallocated and `botabot-lab` removed, step a). Then watch the
    Ingress until its ADDRESS is botabot.snowy-geological.ts.net (Ctrl-C to stop), and look for a
    Running `ts-botabot-…` proxy pod in `tailscale`:
    ```sh
    step lab/cluster/tailnet.yaml
    k -n agentgateway-system get ingress botabot -w
    k -n tailscale get pods
    ```
    In the admin console, the new device `botabot` carries `tag:botabot-lab`.
15. In Botabot: the kagent URL becomes `https://botabot.snowy-geological.ts.net` (the form field;
    it is remembered).
16. **The `tailscale` namespace's egress** (break-glass ready, 0.4). Keep a second terminal on
    `k -n tailscale get pods -w`. `egress_part` prints 3:
    ```sh
    egress_part in "$CUTOVER_TMP/egress-tailscale.yaml"
    stepf "$CUTOVER_TMP/egress-tailscale.yaml"
    sleep 30; k get ns tailscale && curl -s -o /dev/null -w '%{http_code}\n' https://$TS_HOST/mcp
    ```
    Both answering means the operator (and so your kubectl) and the Ingress proxy still work. If
    kubectl stops answering, use the break-glass path to run
    `kubectl -n tailscale delete networkpolicy -l botabot.dev/policy=egress`.
    Finally `stepf lab/cluster/egress.yaml` must report `diff exit 0`; answer n.

## d. Post-apply checks

1. **Every Deployment Available.** Only `done` should print, plus "no matching resources" for
   `default` and `attic-push`:
   ```sh
   for ns in $(python3 lab/cluster/egress.py --list-namespaces); do k -n "$ns" wait --for=condition=Available deploy --all --timeout=5m 2>&1 | grep -v 'condition met'; done; echo done
   ```
2. **Harnesses accepted, Agents Ready.** The harnesses must include claude-locked, claude-noshell,
   claude-assistant and claude-forge (plus the three defaults), and every Botabot agent must show
   READY True:
   ```sh
   k -n kagent get harness
   k -n kagent get agents
   ```
   A Harness has no status of its own in 1.0.1: it is accepted when its apply succeeded and the
   Agents on it are Ready (`k -n kagent describe agent forge` shows the conditions if not).
3. **Service addresses in the network policy** (`egress.head`'s VERIFY): the kagent namespace's
   PolicyEndpoints must list Botabot ClusterIPs and CoreDNS's 172.20.0.10 on 53 (UDP and TCP).
   Each count must be at least 1; the last line shows the ports:
   ```sh
   k get policyendpoints -n kagent -o yaml > "$CUTOVER_TMP/pe.yaml"
   for ip in 172.20.0.10 $(k -n kagent get svc kagent-controller -o jsonpath='{.spec.clusterIP}') $(k -n agentgateway-system get svc kagent -o jsonpath='{.spec.clusterIP}'); do printf '%-16s %s\n' "$ip" "$(grep -c "$ip" "$CUTOVER_TMP/pe.yaml")"; done
   grep -n -B2 -A6 '172.20.0.10' "$CUTOVER_TMP/pe.yaml" | grep -E 'port|protocol' | sort -u
   ```
   If a count is 0, pods can't call Services at all: stop (egress.head).
4. **SPIRE JWT-SVID files**, length and prefix only, never the token (`$JWT_OK` from the helpers):
   ```sh
   k -n agentgateway-system exec deploy/anthropic-wif -c refresher -- sh -c "$JWT_OK" /run/spire/jwt/token
   ```
   ms-broker's image is distroless (no shell), so its file is checked from an ephemeral container
   with the broker's uid, through the shared process namespace. This is untested; the indirect
   proof is a successful Connect Microsoft 365 and no assertion-file error in
   `k -n mail logs deploy/ms-broker -c broker`. An ephemeral container stays in the pod's spec
   (stopped) until the pod is replaced, so the last line replaces it:
   ```sh
   pod=$(k -n mail get pod -l app=ms-broker -o name | head -1)
   printf '{"securityContext":{"runAsUser":65532,"runAsGroup":65532,"runAsNonRoot":true}}' > "$CUTOVER_TMP/dbg.json"
   k -n mail debug "$pod" -q -i --profile=restricted --custom="$CUTOVER_TMP/dbg.json" --target=broker --image=alpine/k8s:1.37.3@sha256:13dc944ef9f90986517337e9145e0f25457a825ff2b5c285e06252542326e5aa -- sh -c "$JWT_OK" /proc/1/root/run/spire/jwt/token
   k -n mail rollout restart deploy/ms-broker
   ```
5. **Anthropic exchange:** the refresher's first exchange must be `refreshed Anthropic token,
   valid …s`. A 401 means the Console side (README "Model access"): open the Console's Workload
   identity → Authentication history.
   ```sh
   k -n agentgateway-system logs deploy/anthropic-wif -c refresher | grep -m1 -E 'refreshed Anthropic token|exchange failed'
   ```
6. **ms-broker /healthz**, through a port-forward (which no NetworkPolicy sees); expect 204:
   ```sh
   k -n mail port-forward svc/ms-broker 18080:8080 >/dev/null & pf=$!; sleep 3
   curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:18080/healthz; kill $pf
   ```
7. **From the tailnet, no token:** `/mcp` and `/agents/` must answer 401 (the Entra policy); `/`
   most likely answers 404:
   ```sh
   curl -s -o /dev/null -w '%{http_code}\n' https://$TS_HOST/mcp
   curl -s -o /dev/null -w '%{http_code}\n' https://$TS_HOST/agents/
   curl -s -o /dev/null -w '%{http_code}\n' https://$TS_HOST/
   ```
   Why `/` is not the check: the Entra policy is attached to the `kagent` HTTPRoute, whose rules
   match `/agents/`, `/mcp`, `/api/kagent…`, `/github/`, `/link/`, `/usage/`, … but not `/`, so
   the gateway answers `/` with no route (404) before any JWT check. 401 on `/` would mean a
   catch-all route exists. Then sign in with Botabot at `https://botabot.snowy-geological.ts.net`,
   pick `kagent/assistant` and run a turn. Then check the copied links: Settings must show
   GitHub and Microsoft 365 connected.
8. `lab/isolation.sh` and `lab/egress-check.sh` still ssh to the VM: they move to anvil-lab in Task 7.

When done: `rm -rf "$CUTOVER_TMP"`.

## e. Rollback

**Retired (Task 9, 2026-12-22).** Steps 4 to 6 no longer work: `lab/vm.sh`, `lab/kind.yaml` and
`lab/tailscale-operator.sh` are deleted, and once `lab/tofu`'s Task 9 plan is applied the VM's
managed identity `botabot-lab-broker` and its federated credentials are gone, so ms-broker on the
VM could not sign in to Entra. The scripts are in git history (before the Task 9 commits) if ever
needed. Steps 1 to 3 still undo Botabot's objects on anvil-lab.

1. Off the tailnet (the operator removes device `botabot`):
   ```sh
   k delete -f lab/cluster/tailnet.yaml
   ```
2. kagent back to anvil's values, using the revision noted in c.6. Botabot's other objects can
   stay: without the Ingress nobody reaches them.
   ```sh
   h rollback kagent 2 -n kagent
   ```
3. If anvil's shared namespaces broke (the `tailscale` operator, `kagent`, `ate-system` and
   `agentgateway-system` are policed too), remove every Botabot egress policy. They all carry the
   label `botabot.dev/policy=egress` (egress.py's `np()`), and no other policy does. The first line
   lists them (36), the second deletes them; use the break-glass path if kubectl over the tailnet
   is what broke:
   ```sh
   k get netpol -A -l botabot.dev/policy=egress
   k delete netpol -A -l botabot.dev/policy=egress
   ```
4. The VM. Its `botabot-lab` device was removed, so tailscaled on it is logged out. Get in over
   its public IP (`lab/vm.sh allow-ip` first if your IP changed), join without tags (only
   `tag:k8s-operator` and `tag:tofu` own `tag:botabot-lab`, infra/tailnet/policy.hujson:142, so
   the VM can't claim it), open the login URL it prints, then re-tag it from tofu (its
   `data.tailscale_device.botabot_lab` finds the VM again and `tailscale_device_tags` sets
   `tag:botabot-lab`). Hosting `svc:agentgateway` needs that tag, so `lab/vm.sh tailnet` comes
   last (kagent on `http://botabot-lab:8083`, svc:agentgateway):
   ```sh
   az vm start -g BOTABOT-LAB-RG -n botabot-lab
   lab/vm.sh ssh sudo tailscale up --hostname=botabot-lab
   (cd infra/tailnet && tofu apply)
   lab/vm.sh tailnet
   ```
   The VM's own cluster still has its Secrets and its Postgres: nothing was moved off it.
5. Callbacks back to the VM's name, or linking stays broken on the VM (kagent itself works):
   `cd lab/tofu && tofu apply -var tailnet_host=botabot-lab.snowy-geological.ts.net`, the ms-broker
   Secret on the VM from the new `lab/out/agents.env` (the `ssh botabot@botabot-lab` form in git
   history of `mail.yaml`), and botabot-app's Callback URL back to
   `https://botabot-lab.snowy-geological.ts.net/github/callback`.
6. In Botabot, the kagent URL back to `http://botabot-lab:8083`.

## kagent helm values vs anvil's install (Ruling 12: resolved)

- Botabot's five keys (`config.server.auth.mode` trusted-proxy, `.userIdClaim` oid,
  `.serviceAccount.authority` kubernetes, `config.runtimeDefaults.controlPlaneUrl` and `.gatewayUrl`
  on kagent-runtime) are in `lab/cluster/install/values/kagent.yaml`, which anvil's install reads
  (`install.sh` lines 19, 24, 57: `-f "$LAB_VALUES/kagent.yaml"` then its own `values/kagent.yaml`).
- No key overlap with anvil's values (`harnesses.snapshotLocation`, `config.sandboxes.guestImage`).
- Keep it that way: an anvil rerun takes the main checkout's file. Merge before anyone reruns it.

## Other things to know

- **infra/tailnet after the device removal:** `main.tf`'s `data "tailscale_device" "botabot_lab"`
  (hostname `botabot-lab`) and `tailscale_device_tags.botabot_lab` describe the VM. Once its
  device is gone, `tofu plan` there fails on the data source (or, after a rollback, finds the VM
  again). The new `botabot` device is tagged by the operator, not by tofu. `svc:agentgateway`
  (`tailscale_service.agentgateway`) and its autoApprover stay but have no host. The OAuth client
  "botabot-lab k8s operator" (`tailscale_oauth_client`, writes `lab/out/tailscale.env`) belongs to
  the VM's operator. Not changed in this task.
- **agentgateway's admin UI** is not on the tailnet any more: it listens on 127.0.0.1 inside the
  `llm` pod. Run `k -n agentgateway-system port-forward deploy/llm 15000`, then open
  http://localhost:15000/ui.
