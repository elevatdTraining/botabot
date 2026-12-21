data "aws_caller_identity" "current" {}

locals {
  lambda_zip = coalesce(var.lambda_zip, "${path.module}/../../../target/lambda/event-receiver/bootstrap.zip")
}

# ---- Queue ------------------------------------------------------------------
# Access is granted only through the roles' identity policies (no queue policy).
# SSE uses SQS-managed keys (no KMS key).

resource "aws_sqs_queue" "dlq" {
  name                      = "botabot-events-dlq"
  message_retention_seconds = 1209600 # 14 days
  sqs_managed_sse_enabled   = true
}

resource "aws_sqs_queue" "events" {
  name                       = "botabot-events"
  message_retention_seconds  = 345600 # 4 days: covers the lab being off for a long weekend
  visibility_timeout_seconds = 60
  sqs_managed_sse_enabled    = true

  redrive_policy = jsonencode({
    deadLetterTargetArn = aws_sqs_queue.dlq.arn
    maxReceiveCount     = 5
  })
}

resource "aws_sqs_queue_redrive_allow_policy" "dlq" {
  queue_url = aws_sqs_queue.dlq.id

  redrive_allow_policy = jsonencode({
    redrivePermission = "byQueue"
    sourceQueueArns   = [aws_sqs_queue.events.arn]
  })
}

# ---- Secrets ----------------------------------------------------------------
# Containers only. Values are set by hand (see README), never in tofu or its state.

resource "aws_secretsmanager_secret" "linear" {
  name                    = "botabot-events/linear"
  description             = "Linear webhook signing secret"
  recovery_window_in_days = 7
}

resource "aws_secretsmanager_secret" "github" {
  name                    = "botabot-events/github"
  description             = "GitHub webhook signing secret"
  recovery_window_in_days = 7
}

# ---- Receiver Lambda --------------------------------------------------------

resource "aws_cloudwatch_log_group" "receiver" {
  name              = "/aws/lambda/botabot-event-receiver"
  retention_in_days = 14
}

resource "aws_lambda_function" "receiver" {
  function_name = "botabot-event-receiver"
  role          = aws_iam_role.receiver.arn

  runtime       = "provided.al2023"
  architectures = ["arm64"]
  handler       = "bootstrap"
  memory_size   = 128
  timeout       = 10

  # Wanted: reserved_concurrent_executions = 10, to cap cost under a flood. The anvil account's
  # Lambda quota is only 10 in total and AWS keeps 10 unreserved, so any reservation fails.
  # Until the quota is raised, the account-wide limit of 10 caps the receiver anyway.
  reserved_concurrent_executions = -1

  filename         = local.lambda_zip
  source_code_hash = filebase64sha256(local.lambda_zip)

  environment {
    variables = {
      RUST_LOG          = "info"
      QUEUE_URL         = aws_sqs_queue.events.url
      SECRET_LINEAR_ARN = aws_secretsmanager_secret.linear.arn
      SECRET_GITHUB_ARN = aws_secretsmanager_secret.github.arn
    }
  }

  depends_on = [aws_cloudwatch_log_group.receiver]

  lifecycle {
    precondition {
      condition     = fileexists(local.lambda_zip)
      error_message = "Receiver zip not found at ${local.lambda_zip}. Build it first: nix develop -c cargo lambda build --release --arm64 -p event-receiver --output-format zip"
    }
  }
}

# Public by design: the receiver verifies each webhook's signature itself.
resource "aws_lambda_function_url" "receiver" {
  function_name      = aws_lambda_function.receiver.function_name
  authorization_type = "NONE"
}

resource "aws_lambda_permission" "url_public" {
  statement_id           = "FunctionURLAllowPublicAccess"
  action                 = "lambda:InvokeFunctionUrl"
  function_name          = aws_lambda_function.receiver.function_name
  principal              = "*"
  function_url_auth_type = "NONE"
}

# Since late 2025 a public function URL also needs lambda:InvokeFunction, limited to calls made via the URL.
resource "aws_lambda_permission" "url_invoke" {
  statement_id             = "FunctionURLAllowInvokeAction"
  action                   = "lambda:InvokeFunction"
  function_name            = aws_lambda_function.receiver.function_name
  principal                = "*"
  invoked_via_function_url = true
}

# ---- Broker Pod Identity ----------------------------------------------------

resource "aws_eks_pod_identity_association" "broker" {
  count = var.eks_cluster_name == "" ? 0 : 1

  cluster_name    = var.eks_cluster_name
  namespace       = var.broker_namespace
  service_account = var.broker_service_account
  role_arn        = aws_iam_role.broker.arn
}
