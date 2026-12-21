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

## Connect the senders

The receiver's URL is `tofu output -raw receiver_url`. Both webhooks use a signing secret that
only Secrets Manager and the sender know (set it as under "Secret values").

Linear (Settings -> API -> Webhooks, a workspace webhook; the team **Events test** is where to try it):

- URL: `<receiver_url>/linear` (no trailing slash after `linear`)
- Resource types: Issue and Comment
- Signing secret: copy it from the webhook page into `botabot-events/linear`

GitHub (the elevatdTraining GitHub App's settings, Webhook section):

- Webhook URL: `<receiver_url>/github`, Active
- Secret: make a new random one, put it in the App and in `botabot-events/github`
- Permissions and events: subscribe to Issues, Pull requests and Push
- "Redeliver" on a ping under Advanced -> Recent Deliveries gives an immediate test (200)

The receiver refuses Linear deliveries whose `webhookTimestamp` is more than 60 s from now, so a replay fails.

## Check it

`lab/isolation.sh` has an "event broker's AWS side" section: forged signatures (401, queue depth
unchanged), a validly signed but 5-minute-old Linear body (401, the receiver's log says "stale"),
an unknown path (404), and that the receiver role can't receive and the broker role can't send
or read the dead-letter queue. It reads `tofu output` here and uses `AWS_PROFILE` (default `lyzrd`).
It never sends a fresh valid event; for that, create an issue in Events test and look at the queue:

    aws sqs receive-message --profile lyzrd --region us-east-2 --visibility-timeout 0 \
      --queue-url "$(tofu output -raw queue_url)"

The body should be a `dev.botabot.linear.issue.created` event.

Every `receive-message` counts as a receive of that message, and the queue's `maxReceiveCount` is 5: a
sixth look before the broker exists moves the event to the dead-letter queue. To see whether
something arrived without spending a receive, check the depth instead:

    aws sqs get-queue-attributes --profile lyzrd --region us-east-2 --attribute-names ApproximateNumberOfMessages \
      --queue-url "$(tofu output -raw queue_url)"

## EKS

`eks_cluster_name` is empty until the EKS lab exists. Once it does, set it (and
`broker_namespace`, `broker_service_account` if they differ) to create the Pod Identity
association for `botabot-event-broker`.
