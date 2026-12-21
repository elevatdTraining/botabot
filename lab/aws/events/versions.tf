terraform {
  required_version = ">= 1.10"

  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }

  # State lives in S3 with native locking. Settings come from backend.hcl:
  #   tofu init -backend-config=backend.hcl
  backend "s3" {}
}

provider "aws" {
  region  = var.aws_region
  profile = var.aws_profile

  allowed_account_ids = ["676607241783"]

  default_tags {
    tags = {
      project    = "botabot"
      component  = "events"
      managed-by = "opentofu"
    }
  }
}
