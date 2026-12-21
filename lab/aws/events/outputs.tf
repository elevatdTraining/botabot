output "receiver_url" {
  description = "Webhook URL for Linear and GitHub."
  value       = aws_lambda_function_url.receiver.function_url
}

output "queue_url" {
  value = aws_sqs_queue.events.url
}

output "queue_arn" {
  value = aws_sqs_queue.events.arn
}

output "secret_linear_arn" {
  value = aws_secretsmanager_secret.linear.arn
}

output "secret_github_arn" {
  value = aws_secretsmanager_secret.github.arn
}

output "broker_role_arn" {
  value = aws_iam_role.broker.arn
}
