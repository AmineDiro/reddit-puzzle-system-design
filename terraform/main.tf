# Rents three real machines at Cherry Servers by the hour.
#
#   terraform apply     rents them, this starts the billing
#   terraform destroy   deletes them, this stops the billing

terraform {
  required_providers {
    cherryservers = { source = "cherryservers/cherryservers" }
  }
}

# Reads the API key from CHERRY_API_KEY.
provider "cherryservers" {}

variable "project_id" {
  description = "Number of your project in the Cherry Servers portal"
  type        = number
}

variable "ssh_public_key" {
  description = "File with your public SSH key"
  default     = "~/.ssh/id_ed25519.pub"
}

resource "cherryservers_ssh_key" "me" {
  name       = "canvas-bench"
  public_key = trimspace(file(pathexpand(var.ssh_public_key)))
}

resource "cherryservers_server" "machine" {
  for_each    = toset(["server", "client-1", "client-2"])
  hostname    = "canvas-${each.key}"
  project_id  = var.project_id
  region      = "LT-Siauliai"
  plan        = "2x-e5-2670v3" # 24 cores, 10 Gbit/s
  image       = "ubuntu_24_04_64bit"
  cycle       = "hourly"
  ssh_key_ids = [cherryservers_ssh_key.me.id]
  user_data   = base64encode(file("setup.sh"))
}

output "machines" {
  value = {
    for name, m in cherryservers_server.machine : name => {
      for ip in m.ip_addresses : ip.type => ip.address...
    }
  }
}
