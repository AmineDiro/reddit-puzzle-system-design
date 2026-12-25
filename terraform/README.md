# Rent two machines for the benchmark

Terraform rents two Scaleway machines by the hour and joins them with a
25 Gbit/s private network. One runs the server, one simulates the players.

**Price:** about €0.92 per hour for both, checked in December 2026.
**You pay from `terraform apply` until `terraform destroy`.**

## 1. Prepare once (free)

1. Create an account on [console.scaleway.com](https://console.scaleway.com)
   and add a payment method.
2. Install Terraform: `brew install hashicorp/tap/terraform`
3. Show your public SSH key: `cat ~/.ssh/id_ed25519.pub`.
   No such file? Create one with `ssh-keygen -t ed25519`.
4. In the console, open the project dashboard, click **Add SSH key**, paste the
   key and name it `canvas`.
5. Open **IAM > API keys > Generate API key**. The secret key is shown only once.
6. Save this as `~/.scaleway-canvas`, outside the repo:

   ```bash
   export SCW_ACCESS_KEY="..."
   export SCW_SECRET_KEY="..."
   export SCW_DEFAULT_PROJECT_ID="..."        # console: project settings
   export SCW_DEFAULT_ORGANIZATION_ID="..."   # console: organization settings
   export TF_VAR_ssh_key_name="canvas"
   ```

   Then run `chmod 600 ~/.scaleway-canvas`. Never commit these keys.

## 2. Check (free)

```bash
source ~/.scaleway-canvas
cd terraform
terraform init
terraform plan
```

`plan` rents nothing. It checks your keys, the names of the machines and
whether they are in stock. It should end with
`Plan: 5 to add, 0 to change, 0 to destroy`.

## 3. Rent (the billing starts)

```bash
terraform apply       # shows the plan again, type "yes"
terraform output      # addresses of both machines
```

Set an alarm now, so you don't forget step 5.

Log in with the `public_ip` from the output:

```bash
ssh root@PUBLIC_IP    # if root is refused, try ubuntu@PUBLIC_IP
```

## 4. Run the benchmark

Terraform only rents the machines. Ansible sets them up, see
[ansible/README.md](../ansible/README.md).

**Not ready for these machines yet.** The Ansible files are still made for the
old Hetzner machines, and could cut off your access. Don't rent before this is
fixed.

## 5. Delete (the billing stops)

Copy your results first: this deletes everything on the machines.

```bash
terraform destroy     # type "yes"
terraform state list  # must print nothing
```

Then open **Elastic Metal** in the console and check that the list is empty.
Don't just shut the machines down, delete them.

## If something goes wrong

| Problem | What to do |
|---|---|
| `sold out` | Change `zone` in `main.tf`, for example to `fr-par-1` |
| SSH key not found | The name in the console must be the same as `TF_VAR_ssh_key_name` |
| Quota or permission error | Verify your account in the console, or ask support for more |
| `apply` stops halfway | Run `terraform destroy`: one machine may already cost money |
| The players' machine is too slow | Use `EM-I220E-NVMe` for `client` in `main.tf` (16 cores, €0.63/h instead of €0.37/h) |

Keep the `terraform.tfstate` file until everything is deleted. Without it,
Terraform doesn't know what it rented, and you have to delete it in the console.
