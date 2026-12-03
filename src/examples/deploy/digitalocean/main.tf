# A minimal host for `openswarm-host`: one DigitalOcean droplet, an SSH-only firewall and an
# uploaded SSH key. Copy this directory, adapt it, and keep the state next to it. Nothing here is
# part of OpenSwarm; any provider works if it yields an x86_64 Linux host with /dev/kvm, root SSH
# and a host key you know before the first connection.

terraform {
  required_version = ">= 1.6.0"
  required_providers {
    digitalocean = { source = "digitalocean/digitalocean", version = "~> 2.43" }
  }
}

provider "digitalocean" {}

variable "name" {
  type    = string
  default = "openswarm-host"
}

variable "region" {
  type    = string
  default = "sfo2"
}

# Dedicated-CPU sizes exposed /dev/kvm in earlier OpenSwarm runs; check before relying on another.
variable "size" {
  type    = string
  default = "g-16vcpu-64gb"
}

variable "root_public_key" {
  type        = string
  description = "OpenSSH public key for root (the --identity you pass to openswarm-host)."
}

variable "host_key_private" {
  type        = string
  sensitive   = true
  description = "A freshly generated ed25519 host private key; it becomes the host's only SSH host key."
}

variable "host_key_public" {
  type = string
}

variable "ssh_cidr" {
  type = string
  validation {
    condition     = can(cidrnetmask(var.ssh_cidr)) && endswith(var.ssh_cidr, "/32")
    error_message = "Allow SSH from your own IPv4 /32 only."
  }
}

resource "digitalocean_ssh_key" "root" {
  name       = var.name
  public_key = var.root_public_key
}

resource "digitalocean_droplet" "host" {
  name     = var.name
  image    = "ubuntu-24-04-x64"
  region   = var.region
  size     = var.size
  ssh_keys = [digitalocean_ssh_key.root.id]
  # The pre-generated host key lets the first SSH connection be strictly checked.
  user_data = <<-EOT
    #cloud-config
    ssh_deletekeys: true
    ssh_genkeytypes: []
    ssh_keys:
      ed25519_private: |
        ${indent(4, trimspace(var.host_key_private))}
      ed25519_public: ${trimspace(var.host_key_public)}
  EOT
}

resource "digitalocean_firewall" "host" {
  name        = "${var.name}-fw"
  droplet_ids = [digitalocean_droplet.host.id]

  inbound_rule {
    protocol         = "tcp"
    port_range       = "22"
    source_addresses = [var.ssh_cidr]
  }
  outbound_rule {
    protocol              = "tcp"
    port_range            = "1-65535"
    destination_addresses = ["0.0.0.0/0", "::/0"]
  }
  outbound_rule {
    protocol              = "udp"
    port_range            = "53"
    destination_addresses = ["0.0.0.0/0", "::/0"]
  }
  outbound_rule {
    protocol              = "udp"
    port_range            = "123"
    destination_addresses = ["0.0.0.0/0", "::/0"]
  }
}

output "host" { value = "root@${digitalocean_droplet.host.ipv4_address}" }
output "known_hosts" { value = "${digitalocean_droplet.host.ipv4_address} ${trimspace(var.host_key_public)}" }
