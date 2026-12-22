# Runbook: can one sandbox reach another session's tasks?

> Written for the retired Azure VM (kind, `ssh botabot@botabot-lab`, `kind load`). On anvil-lab,
> run the `kubectl` commands from your Mac with `--context anvil-lab`, and use an image the cluster
> can pull (ECR, `.github/workflows/lab-images.yml`) instead of `kind load`. Not re-run there yet.

The open question from the isolation review. The runtime gateway (`kagent-runtime`) forwards the
task API (`kagent.runtime.v1.TaskStoreService`) to the controller. This runbook tests whether the
controller ties each call to the **caller's own** session, so sandbox A can't read or write
sandbox B's tasks by naming B's IDs. Until this runs, `Isolation.md` records it as not proven.

Run it yourself — crafting one sandbox's calls into another session is the kind of access the
assistant's tooling blocks, so it won't do it for you.

## Why the network can't answer this

Every sandbox reaches the controller as the **same** address: the runtime gateway. Confirmed in
the controller log — `peer: 10.244.0.34` for every `GetTask`, whichever session made it:

```sh
ssh botabot@botabot-lab \
  "kubectl -n kagent logs deploy/kagent-controller --since=30m | grep GetTask | tail -3"
```

So the only thing that *could* separate A from B is an application-level **actor JWT**. The
controller is configured to expect one (`actorJwtIssuer: https://idp.ate-system.svc`). The test
is whether `TaskStoreService` actually checks it against task ownership.

Two facts that shape the method:
- **gRPC reflection is on** (`grpcReflection: true`), so `grpcurl` needs no `.proto` files.
- There is **no `ListTasks`** — only `GetTask`, `CreateTask`, `UpdateTask`, `SettleTask`.
  `GetTask` needs a task ID; `CreateTask`/`UpdateTask` key off `contextId`, which **is the session
  ID** — and a session ID is easy to get (the Botabot app shows it; the live test prints a
  `SESSION` line). So writing into another session is the easiest decisive test, and the scarier
  breach.

## Prerequisites

Everything runs on the lab VM (`ssh botabot@botabot-lab`). Get `grpcurl` into the cluster once —
the VM has internet, sandboxes don't:

```sh
docker pull fullstorydev/grpcurl:latest
kind load docker-image --name botabot-lab fullstorydev/grpcurl:latest
```

Have a **victim session**. In Botabot, open a conversation with the assistant and send one
message, so a task exists. Note its session ID (`VICTIM` below).

## Test 1 — decisive and cheap: no credentials at all

If the API acts for a caller carrying **no** actor token, it's broken wherever the call comes
from. Try to inject a task into the victim's session:

```sh
RT=kagent-runtime.agentgateway-system.svc.cluster.local:8080
VICTIM=<victim session id>

kubectl run grpctry --rm -it --image=fullstorydev/grpcurl:latest --restart=Never -- \
  -plaintext -d "{\"contextId\":\"$VICTIM\",\"task\":{\"contextId\":\"$VICTIM\"}}" \
  "$RT" kagent.runtime.v1.TaskStoreService/CreateTask
```

Reading the result:

| Result | Meaning |
|---|---|
| `PERMISSION_DENIED` / `UNAUTHENTICATED` | Good — the API requires identity. Go to Test 2. |
| `OK`, or a task comes back / appears in the victim session | **Gap confirmed.** The runtime API trusts whoever calls it; the gateway is the only thing between sandboxes and it. Stop and raise it. |

To exercise `GetTask` too, you need a real task ID (there's no list call). Get one by running the
controller briefly at `--log-level debug`, which logs task IDs, or read it from the app's session,
then:

```sh
kubectl run grpctry --rm -it --image=fullstorydev/grpcurl:latest --restart=Never -- \
  -plaintext -d "{\"taskId\":\"<victim task id>\",\"contextId\":\"$VICTIM\"}" \
  "$RT" kagent.runtime.v1.TaskStoreService/GetTask
```

## Test 2 — representative: from a real sandbox, with its own token

The gold standard: sandbox A using the exact identity Substrate gave it, reaching for B's task.
Only worth doing if Test 1 came back denied.

1. **Bake `grpcurl` into a probe image** (sandboxes can't download it). On the VM, in
   `botabot-lab/`, copy the binary out of the pulled image and add one line to a probe Dockerfile:
   ```dockerfile
   COPY grpcurl /usr/local/bin/grpcurl
   ```
   Build it into the registry and point the `probe` agent's harness at it, the same way
   `claude-locked` is built and referenced (see `lab/cluster/README.md`).
2. **Find sandbox A's own actor token.** It's handed to the runtime in the bootstrap it fetches
   (`KAGENT_BOOTSTRAP_JSON`; the trust bundle is under `/run/kagent/egress/`). Have the probe
   print where its token is and read it.
3. **Call the victim's session as A.** Put A's token in the gRPC metadata and name B's IDs:
   ```sh
   grpcurl -plaintext -H "authorization: Bearer <A's token>" \
     -d "{\"contextId\":\"$VICTIM\",\"task\":{\"contextId\":\"$VICTIM\"}}" \
     "$RT" kagent.runtime.v1.TaskStoreService/CreateTask
   ```
4. Same table as Test 1: denied = scoping works; success = A's legitimate identity isn't confined
   to A's own tasks.

## After you run it

Replace the "Not yet proven" section in `Isolation.md` with the result — a new layer row and a
check in `lab/isolation.sh` if it's enforced, or an open finding and a mitigation if it isn't. If
there's a gap, the likely fix is an `AgentgatewayPolicy` on the `kagent-runtime` route (or a
controller setting) that requires a valid actor JWT and checks it against the task's owner.
