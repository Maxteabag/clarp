terraform {
  required_version = ">= 1.6, < 2.0"
  required_providers {
    docker = {
      source  = "kreuzwerker/docker"
      version = "~> 3.6.0"
    }
  }
}

provider "docker" {}

variable "instance" {
  description = "Unique lowercase name for this organization on the Docker host."
  type        = string
  default     = "pod-org"
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{0,48}$", var.instance))
    error_message = "Use a lowercase letter followed by up to 48 lowercase letters, digits or hyphens."
  }
}

variable "organization" {
  type    = string
  default = "My Organization"
  validation {
    condition     = length(trimspace(var.organization)) > 0
    error_message = "Provide a non-empty display name."
  }
}

variable "image_id" {
  type        = string
  description = "Immutable local image ID from docker image inspect."
  validation {
    condition     = can(regex("^sha256:[a-f0-9]{64}$", var.image_id))
    error_message = "Build the image on the target Docker host and use its full sha256 ID."
  }
}

variable "bootstrap_file" {
  type        = string
  description = "Absolute path on the Docker host. Only the path enters state."
  validation {
    condition     = startswith(var.bootstrap_file, "/") && !endswith(var.bootstrap_file, "/")
    error_message = "Use an absolute path to the bootstrap file."
  }
}

variable "port" {
  type    = number
  default = 8787
  validation {
    condition     = floor(var.port) == var.port && var.port >= 1024 && var.port <= 65535
    error_message = "Choose a non-privileged TCP port from 1024 through 65535."
  }
}

resource "docker_volume" "state" {
  name = "${var.instance}-data"
  lifecycle {
    prevent_destroy = true
  }
}

resource "docker_container" "control_plane" {
  name          = var.instance
  image         = var.image_id
  restart       = "unless-stopped"
  security_opts = ["no-new-privileges:true"]
  command = [
    "serve", "--data", "/var/lib/pod-org-host",
    "--listen", "0.0.0.0:8787", "--org-name", var.organization,
    "--bootstrap-token-file", "/run/secrets/org_bootstrap"
  ]

  ports {
    internal = 8787
    external = var.port
    ip       = "127.0.0.1"
  }
  mounts {
    type      = "bind"
    source    = var.bootstrap_file
    target    = "/run/secrets/org_bootstrap"
    read_only = true
  }
  volumes {
    volume_name    = docker_volume.state.name
    container_path = "/var/lib/pod-org-host"
  }
}

output "discovery_url" {
  value = "http://127.0.0.1:${var.port}/.well-known/pod-org.json"
}
