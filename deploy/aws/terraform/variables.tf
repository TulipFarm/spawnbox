variable "region" {
  description = "AWS region of the primary and its workers"
  type        = string
}

variable "fleet" {
  description = "Name of this fleet. Workers get the tag spawnbox-fleet with this value, and the primary can stop only those."
  type        = string
  default     = "spawnbox"
}

variable "subnet_ids" {
  description = "Private subnets for workers, in the VPC of the primary"
  type        = list(string)
}

variable "primary_security_group_id" {
  description = "Security group of the primary"
  type        = string
}

variable "primary_url" {
  description = "The --fleet-listen URL of the primary, for example https://10.0.0.1:7443. With standby primaries, give every primary's URL, separated by commas"
  type        = string
}

variable "preview_url" {
  description = "The --preview-url of the primary"
  type        = string
  default     = "http://{label}.localhost:8081"
}

variable "instance_type" {
  description = "Worker type. It must support nested virtualization: C8i, M8i or R8i, not metal."
  type        = string
  default     = "c8i.2xlarge"
}

variable "worker_args" {
  description = "More flags for each worker, for example \"--self-fence --fence-after-s 60 --max-sandboxes 64\""
  type        = string
  default     = "--self-fence --fence-after-s 60"
}

variable "disk_gib" {
  description = "Worker disk size"
  type        = number
  default     = 100
}

variable "ami_id" {
  description = "Worker image. Empty for the latest Ubuntu 24.04. An image with Spawnbox already installed makes workers join faster."
  type        = string
  default     = ""
}

variable "bootstrap_mode" {
  description = "How new workers start Spawnbox: \"install\" runs install.sh on boot; \"preinstalled\" starts the service already baked into ami_id."
  type        = string
  default     = "install"
}

variable "spawnbox_version" {
  description = "Optional Spawnbox release version to pass to install.sh when bootstrap_mode is \"install\"."
  type        = string
  default     = ""
}
