variable "aws_region" {
  description = "The org's guardrails open us-east-2 only."
  type        = string
  default     = "us-east-2"
}

variable "aws_profile" {
  description = "AWS CLI profile for the anvil account."
  type        = string
  default     = "lyzrd"
}

variable "eks_cluster_name" {
  description = "EKS cluster the event broker runs on. Leave empty until the EKS lab exists: no Pod Identity association is made."
  type        = string
  default     = ""
}

variable "broker_namespace" {
  description = "Kubernetes namespace of the event broker."
  type        = string
  default     = "events"
}

variable "broker_service_account" {
  description = "Kubernetes service account of the event broker."
  type        = string
  default     = "event-broker"
}

variable "lambda_zip" {
  description = "Built receiver zip. null uses target/lambda/event-receiver/bootstrap.zip in the repo (path.module can't appear in a variable default)."
  type        = string
  default     = null
}
