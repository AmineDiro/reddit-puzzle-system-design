# Rents two real machines by the hour, joined by a 25 Gbit/s private network.
#
#   terraform apply     rents them, this starts the billing
#   terraform destroy   deletes them, this stops the billing

terraform {
  required_providers {
    scaleway = { source = "scaleway/scaleway" }
  }
}

variable "ssh_key_name" {
  description = "Name of your SSH key in the Scaleway console"
}

locals {
  zone = "fr-par-2"

  machines = {
    server = { offer = "EM-I120E-NVMe", ip = "10.0.1.10" }
    client = { offer = "EM-I120E-NVMe", ip = "10.0.1.21" }
  }
}

provider "scaleway" {
  zone   = local.zone
  region = "fr-par"
}

data "scaleway_iam_ssh_key" "me" {
  name = var.ssh_key_name
}

data "scaleway_baremetal_os" "ubuntu" {
  name    = "Ubuntu"
  version = "24.04 LTS (Noble Numbat)"
}

data "scaleway_baremetal_offer" "machine" {
  for_each            = local.machines
  name                = each.value.offer
  subscription_period = "hourly" # monthly has a setup fee
}

data "scaleway_baremetal_option" "private_network" {
  name = "Private Network"
}

resource "scaleway_vpc_private_network" "bench" {
  name = "canvas-bench"
  ipv4_subnet {
    subnet = "10.0.1.0/24"
  }
}

resource "scaleway_ipam_ip" "machine" {
  for_each = local.machines
  address  = each.value.ip
  source {
    private_network_id = scaleway_vpc_private_network.bench.id
  }
}

resource "scaleway_baremetal_server" "machine" {
  for_each    = local.machines
  name        = "canvas-${each.key}"
  hostname    = "canvas-${each.key}"
  offer       = data.scaleway_baremetal_offer.machine[each.key].offer_id
  os          = data.scaleway_baremetal_os.ubuntu.os_id
  ssh_key_ids = [data.scaleway_iam_ssh_key.me.id]

  options {
    id = data.scaleway_baremetal_option.private_network.option_id
  }
  private_network {
    id          = scaleway_vpc_private_network.bench.id
    ipam_ip_ids = [scaleway_ipam_ip.machine[each.key].id]
  }

  lifecycle {
    precondition {
      condition     = data.scaleway_baremetal_offer.machine[each.key].stock != "empty"
      error_message = "${each.value.offer} is sold out in ${local.zone}. Try another zone."
    }
  }
}

output "machines" {
  value = {
    for name, m in scaleway_baremetal_server.machine : name => {
      public_ip  = m.ipv4[0].address
      private_ip = local.machines[name].ip
      vlan       = one(m.private_network).vlan
    }
  }
}
