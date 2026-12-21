# lab/aws/events

AWS side of the event broker (anvil account, us-east-2): the receiver Lambda behind a public
function URL, the `botabot-events` SQS queue and its dead-letter queue, two empty Secrets Manager
secrets for the webhook signing secrets, and two narrow IAM roles (receiver, and the broker's
role for EKS Pod Identity).

## Build the receiver first

    nix develop -c cargo lambda build --release --arm64 -p event-receiver --output-format zip

Output: `target/lambda/event-receiver/bootstrap.zip` (override with `-var lambda_zip=...`).

## Init and plan

    cp backend.hcl.example backend.hcl
    aws login --profile lyzrd    # anvil account (676607241783)
    tofu init -backend-config=backend.hcl
    tofu plan

## Secret values

Tofu only creates the secrets. Set the values by hand so they never reach state or shell history:

    read -rs S && printf %s "$S" | aws secretsmanager put-secret-value --profile lyzrd --region us-east-2 \
      --secret-id botabot-events/linear --secret-string file:///dev/stdin; unset S

Same for `botabot-events/github`.

The secrets have a 7-day recovery window: after `tofu destroy`, re-creating them within 7 days fails on a name clash.

## EKS

`eks_cluster_name` is empty until the EKS lab exists. Once it does, set it (and
`broker_namespace`, `broker_service_account` if they differ) to create the Pod Identity
association for `botabot-event-broker`.
