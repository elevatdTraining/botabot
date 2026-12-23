# Lab images in CI (GitHub Actions → ECR)

Directions for building Botabot's lab images in GitHub Actions and pushing them to ECR for the
EKS lab (`anvil-lab`, anvil account 676607241783, us-east-2). **The AWS side is already in
place.** What's left is the workflows in this repo, a Dockerfile for `whoami-mcp`, and one fix to
the forge harness's Dockerfile.

No credentials are stored anywhere: no AWS keys, no GitHub secrets. Each job proves who it is
with GitHub's OIDC token, and AWS checks the repo and branch before it hands out a one-hour
session.

## What exists in AWS

Defined in `~/anvil/infra/eks/github.tf`, and applied:

| Piece | Value |
| --- | --- |
| OIDC provider | `https://token.actions.githubusercontent.com`, audience `sts.amazonaws.com` |
| Role | `arn:aws:iam::676607241783:role/anvil-lab-github-ecr-push` |
| Who may assume it | a token with `sub` exactly `repo:elevatdTraining@91861408/botabot@1480056201:ref:refs/heads/main` (the repo uses GitHub's immutable subject: owner and repo with their numeric IDs): pushes to main only, never other branches, tags or pull requests (forks included) |
| What it may do | `ecr:GetAuthorizationToken`, plus push and read on the 14 `botabot/*` repositories below. No deletes, nothing else |
| Registry | `676607241783.dkr.ecr.us-east-2.amazonaws.com` |

ECR tags are **immutable**: once a tag has been pushed, it can't be pushed again. Tag every
image with the commit SHA, and deploy by digest.

To change the repo or branch, use the `github_repository` and `github_ref` variables in
`~/anvil/infra/eks`, not this repo.

## The images

All build for `linux/amd64` (the lab node is an `m7a.2xlarge`).

| ECR repository | Dockerfile | Context | Notes |
| --- | --- | --- | --- |
| `botabot/charts-mcp` | `connectors/charts/Dockerfile` | `.` | |
| `botabot/delegate-mcp` | `connectors/delegate/Dockerfile` | `.` | |
| `botabot/mail-mcp` | `connectors/mail/Dockerfile` | `.` | |
| `botabot/meter` | `connectors/meter/Dockerfile` | `.` | default target |
| `botabot/namer` | `connectors/meter/Dockerfile` | `.` | `--target namer` (same build as meter) |
| `botabot/ms-broker` | `connectors/ms-broker/Dockerfile` | `.` | |
| `botabot/polygon-mcp` | `connectors/polygon/Dockerfile` | `.` | |
| `botabot/event-broker` | `connectors/event-broker/Dockerfile` | `.` | **not yet an ECR repository**: add it to `botabot_images` in `~/anvil/infra/eks/main.tf` |
| `botabot/git-broker` | `lab/git-broker/Dockerfile` | `lab/git-broker` | |
| `botabot/llm-guard` | `lab/llm-guard/Dockerfile` | `lab/llm-guard` | |
| `botabot/claude-locked` | `lab/harness/Dockerfile` | `lab/harness` | harness |
| `botabot/claude-noshell` | `lab/harness-noshell/Dockerfile` | `lab/harness-noshell` | harness |
| `botabot/claude-ember` | `lab/harness-ember/Dockerfile` | `lab/harness-ember` | harness (embers: Navi); **not yet an ECR repository**: add it to `botabot_images` in `~/anvil/infra/eks/main.tf` |
| `botabot/claude-assistant` | `lab/harness-assistant/Dockerfile` | `lab/harness-assistant` | harness |
| `botabot/claude-forge` | `lab/harness-forge/Dockerfile` | `.` | **built on claude-locked** (below) |
| `botabot/whoami-mcp` | `lab/whoami-mcp/Dockerfile` | `lab/whoami-mcp` | |

Check each Dockerfile's head comment for its context before relying on this table. The
contexts above come from the build commands in `lab/cluster/*.yaml`.

### Two fixes before CI can build everything (done)

1. **`whoami-mcp` has no Dockerfile.** `lab/cluster/whoami-mcp.yaml` describes the image as
   "python:3.13-alpine + grpcurl, loaded into kind". Write that down as a Dockerfile, with its
   base image pinned by digest, as the other Dockerfiles do.
2. **`claude-forge` starts `FROM localhost:5001/botabot/claude-locked@sha256:…`**, the VM's
   registry. Make the base an argument, so CI can pass the `claude-locked` digest it has just
   pushed:
   ```dockerfile
   ARG CLAUDE_LOCKED=676607241783.dkr.ecr.us-east-2.amazonaws.com/botabot/claude-locked@sha256:<digest>
   FROM ${CLAUDE_LOCKED}
   ```
   In CI, build `claude-locked` first and pass `--build-arg CLAUDE_LOCKED=<repo>@<digest>`.

## Workflow layout

The AWS part is written **once**, in a reusable workflow. Other workflows call it and never
mention AWS.

```
.github/workflows/
  push-image.yml   reusable (on: workflow_call): AWS sign-in, ECR login, build, push, digest out
  lab-images.yml   on push to main (paths below) and manual: decides what to build, calls push-image
```

`ci.yml` and `release.yml` stay as they are. They don't need AWS and shouldn't get it.

Keep the role ARN in a repository **variable** (not a secret; it's harmless on its own):
Settings → Secrets and variables → Actions → Variables → `AWS_ECR_PUSH_ROLE` =
`arn:aws:iam::676607241783:role/anvil-lab-github-ecr-push`.

Pin every third-party action to a full commit SHA, with the version in a comment, as
`release.yml` does.

### push-image.yml (reusable)

```yaml
name: Push image
on:
  workflow_call:
    inputs:
      repository: { type: string, required: true }   # e.g. botabot/ms-broker
      dockerfile: { type: string, required: true }
      context:    { type: string, default: "." }
      target:     { type: string, default: "" }
      build-args: { type: string, default: "" }       # newline-separated KEY=VALUE
    outputs:
      image:
        description: repository@digest
        value: ${{ jobs.push.outputs.image }}

permissions:
  id-token: write   # GitHub's OIDC token, for AWS
  contents: read

jobs:
  push:
    runs-on: ubuntu-latest
    outputs:
      image: ${{ steps.out.outputs.image }}
    steps:
      - uses: actions/checkout@<sha> # vX
      - uses: aws-actions/configure-aws-credentials@<sha> # vX
        with:
          role-to-assume: ${{ vars.AWS_ECR_PUSH_ROLE }}
          aws-region: us-east-2
      - id: ecr
        uses: aws-actions/amazon-ecr-login@<sha> # vX
      - uses: docker/setup-buildx-action@<sha> # vX
      - id: build
        uses: docker/build-push-action@<sha> # vX
        with:
          context: ${{ inputs.context }}
          file: ${{ inputs.dockerfile }}
          target: ${{ inputs.target }}
          build-args: ${{ inputs.build-args }}
          platforms: linux/amd64
          push: true
          provenance: false
          tags: ${{ steps.ecr.outputs.registry }}/${{ inputs.repository }}:${{ github.sha }}
      - id: out
        run: echo "image=${{ steps.ecr.outputs.registry }}/${{ inputs.repository }}@${{ steps.build.outputs.digest }}" >> "$GITHUB_OUTPUT"
      - run: echo "- \`${{ steps.out.outputs.image }}\`" >> "$GITHUB_STEP_SUMMARY"
```

A rerun of the same commit fails at push, because the SHA tag already exists. That's expected
with immutable tags: the image from the first run is already there.

### lab-images.yml (caller)

```yaml
name: Lab images
on:
  push:
    branches: [main]
    paths: ["connectors/**", "lab/harness*/**", "lab/git-broker/**", "lab/llm-guard/**", "lab/whoami-mcp/**"]
  workflow_dispatch:

permissions:
  id-token: write
  contents: read

jobs:
  services:
    strategy:
      fail-fast: false
      matrix:
        include:
          - { repository: botabot/charts-mcp,   dockerfile: connectors/charts/Dockerfile }
          - { repository: botabot/delegate-mcp, dockerfile: connectors/delegate/Dockerfile }
          - { repository: botabot/mail-mcp,     dockerfile: connectors/mail/Dockerfile }
          - { repository: botabot/meter,        dockerfile: connectors/meter/Dockerfile }
          - { repository: botabot/namer,        dockerfile: connectors/meter/Dockerfile, target: namer }
          - { repository: botabot/ms-broker,    dockerfile: connectors/ms-broker/Dockerfile }
          - { repository: botabot/polygon-mcp,  dockerfile: connectors/polygon/Dockerfile }
          - { repository: botabot/git-broker,   dockerfile: lab/git-broker/Dockerfile, context: lab/git-broker }
          - { repository: botabot/llm-guard,    dockerfile: lab/llm-guard/Dockerfile,  context: lab/llm-guard }
          - { repository: botabot/claude-noshell,   dockerfile: lab/harness-noshell/Dockerfile,   context: lab/harness-noshell }
          - { repository: botabot/claude-ember,     dockerfile: lab/harness-ember/Dockerfile,     context: lab/harness-ember }
          - { repository: botabot/claude-assistant, dockerfile: lab/harness-assistant/Dockerfile, context: lab/harness-assistant }
    uses: ./.github/workflows/push-image.yml
    with:
      repository: ${{ matrix.repository }}
      dockerfile: ${{ matrix.dockerfile }}
      context: ${{ matrix.context || '.' }}
      target: ${{ matrix.target || '' }}

  claude-locked:
    uses: ./.github/workflows/push-image.yml
    with: { repository: botabot/claude-locked, dockerfile: lab/harness/Dockerfile, context: lab/harness }

  claude-forge:
    needs: claude-locked
    uses: ./.github/workflows/push-image.yml
    with:
      repository: botabot/claude-forge
      dockerfile: lab/harness-forge/Dockerfile
      build-args: CLAUDE_LOCKED=${{ needs.claude-locked.outputs.image }}
```

Start by building everything on each run: it's simple, and the builds run in parallel. If it
gets slow, add a path-filter step (e.g. `dorny/paths-filter`, pinned) that skips images whose
directories didn't change. A matrix job's outputs can't be collected per entry, so read the
digests from the run summary, or switch to the pin-update step below.

## Deploying: pin by digest

The manifests in `lab/cluster/*.yaml` should name images as `<registry>/<repository>@sha256:…`,
never by tag. After a run:

1. Copy each `repository@digest` from the run summary.
2. Replace the image lines in `lab/cluster/*.yaml` (the harness YAMLs, and each service's
   Deployment), commit, and apply.

**Later:** a final job that collects the digests and opens a pull request bumping the pins. It
needs `contents: write` and `pull-requests: write`, and its job doesn't need AWS. Merging that
PR is then the deploy decision.

## Tightening: only push-image.yml may push

Today any workflow on main can assume the role. To allow only the reusable workflow:

1. Make GitHub put the workflow file in the token's subject:
   ```sh
   gh api -X PUT repos/elevatdTraining/botabot/actions/oidc/customization/sub \
     -f 'include_claim_keys[]=repo' -f 'include_claim_keys[]=context' -f 'include_claim_keys[]=job_workflow_ref'
   ```
2. Run the workflow once and read the `sub` it gets (for example, from a temporary step that
   decodes `$ACTIONS_ID_TOKEN_REQUEST_URL`'s token, or from the AWS CloudTrail
   `AssumeRoleWithWebIdentity` event). It will look like
   `repo:elevatdTraining@91861408/botabot@1480056201:ref:refs/heads/main:job_workflow_ref:elevatdTraining/botabot/.github/workflows/push-image.yml@refs/heads/main`.
3. Set that exact string in the trust policy (`~/anvil/infra/eks/github.tf`), then plan and apply.

Step 1 changes the subject for **every** workflow in the repo, so do steps 1 to 3 together. Until
the trust policy matches, pushes fail.

Optional: also put `repository_id` in the subject, so a deleted-and-recreated `elevatdTraining/botabot`
couldn't inherit the trust.

## First run checklist

- [ ] `AWS_ECR_PUSH_ROLE` repository variable set
- [x] `whoami-mcp` Dockerfile added, `claude-forge` takes `CLAUDE_LOCKED`
- [ ] `botabot/event-broker` added to `botabot_images` in `~/anvil/infra/eks/main.tf` and applied
- [ ] Workflows merged to **main**: the role refuses runs from any other branch, so a PR can't test it
- [ ] Run **Lab images** from the Actions tab (workflow_dispatch on main)
- [ ] Each image's digest appears in the run summary; `aws ecr describe-images --repository-name botabot/ms-broker --region us-east-2` lists it

## Troubleshooting

| Symptom | Cause |
| --- | --- |
| `Not authorized to perform sts:AssumeRoleWithWebIdentity` | The run isn't from `elevatdTraining/botabot` on `refs/heads/main` (a PR, a branch or a tag), or the subject was customized and the trust policy wasn't updated |
| `Credentials could not be loaded` / no token | The job is missing `permissions: id-token: write` |
| `tag invalid: The image tag '…' already exists` | ECR tags are immutable: this commit's image was pushed already. Use its digest |
| `denied: User … is not authorized to perform: ecr:…` on a repository | The repository isn't one of the 14. Add it to `botabot_images` in `~/anvil/infra/eks/main.tf`, which creates the repository and extends the role |
| atelet can't pull a harness image | Pull is the cluster's side (atelet's Pod Identity role and the node's ECR helper), not this workflow's |
