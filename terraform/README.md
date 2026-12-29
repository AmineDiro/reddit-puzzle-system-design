# Rent machines for the benchmark

Terraform rents three real machines at [Cherry Servers](https://www.cherryservers.com)
(Lithuania) by the hour. One runs the server, two simulate the players.

| | Each machine |
|---|---|
| CPU | 2 x Intel E5-2670v3, 24 cores / 48 threads |
| RAM | 128 GB |
| Network | 10 Gbit/s, private network included |
| Price | We paid EUR 0.59 per hour plus VAT in December 2026 |

**You pay from `terraform apply` until `terraform destroy`.** The price and the stock
change: on 29 December 2026 this type cost EUR 1.09 per hour with VAT and was sold out.

Smaller and cheaper, for a first test: two machines with 4 cores, EUR 0.24 per hour
each with VAT. They have two 10 Gbit/s ports joined together, and their older 82599
card needs 4 KB frames (see [AF_XDP.md](../docs/AF_XDP.md), step 12):

```bash
terraform apply -var plan=e5-1620v4 -var clients=1
```

With EUR 4.32 of credit, Cherry accepted these two, but refused three big ones
("Insufficient balance").

## 1. Prepare once

1. Ask the [live chat](https://www.cherryservers.com) first: *"Can I top up about
   10 EUR by PayPal and order three hourly servers without ID verification?"*
2. Create an account on [portal.cherryservers.com](https://portal.cherryservers.com).
3. Top up the team balance by PayPal, about EUR 10. Don't add a card: that needs
   an ID check, and could charge you automatically.
4. Create an API key at **Settings > API keys**.
5. Find the number of your project: open it in the portal and look at the
   address of the page.
6. No file `~/.ssh/id_ed25519.pub`? Create it with `ssh-keygen -t ed25519`.
7. Save this as `~/.cherry-canvas`, outside the repo, and never commit it:

   ```bash
   export CHERRY_API_KEY="..."
   export TF_VAR_project_id="..."
   ```

   Then run `chmod 600 ~/.cherry-canvas`.

## 2. Check (free)

```bash
source ~/.cherry-canvas
cd terraform
terraform init
terraform plan        # must end with: Plan: 3 to add, 0 to change, 0 to destroy
```

`plan` rents nothing. It doesn't check the stock or your balance.
[This list](https://api.cherryservers.com/v1/plans) shows the stock: search for
`2x-e5-2670v3`.

## 3. Rent (the billing starts)

```bash
terraform apply       # type "yes"
terraform output      # public and private addresses
```

Set an alarm now, so you don't forget step 5.

When a machine starts, `setup.sh` installs the tools, tunes Linux and restarts the
machine once. Wait until it is done, on both machines:

```bash
ssh root@PUBLIC_IP 'ls /root/ready || tail -3 /var/log/canvas-setup.log'
```

## 4. Test

Check the private network and the CPU counters first:

```bash
# on the server
iperf3 -s
# on the client: we got only 3.9 Gbit/s, although the cards can do 10
iperf3 -c SERVER_PRIVATE_IP -P 8
# on both: must show numbers, not "not supported"
perf stat -e cycles,cache-misses,branch-misses sleep 1
```

**Always use the private addresses.** The test looks like an attack, and the
provider could block a machine that does this on its public address.

Then run the benchmark from the top folder of the repository, on your laptop:

```bash
python3 bench/remote.py --server root@SERVER_PUBLIC_IP --client root@CLIENT_1_PUBLIC_IP root@CLIENT_2_PUBLIC_IP \
    --address SERVER_PRIVATE_IP --workers 1 --clients 4000 6000 8000 10000
```

The first time it compiles everything, which takes a few minutes. The results are
in `bench_results/` on your laptop, so there is nothing to copy by hand.
`--profile` also records where the CPU time goes. `--help` lists all options.

## 5. Delete (the billing stops)

This deletes everything on the machines. The results are already on your laptop.

```bash
terraform destroy     # type "yes"
terraform state list  # must print nothing
```

Then check in the portal that no server is left. Switching a machine off is not
enough, delete it.

## If something goes wrong

- **`apply` stops halfway:** run `terraform destroy`. One machine may already
  cost money.
- **Out of stock:** choose another `plan` with 10 Gbit/s from the list above.
- **`/root/ready` never appears:** read `/var/log/canvas-setup.log` on the machine.
- **Keep `terraform.tfstate`** until everything is deleted. Without it, Terraform
  doesn't know what it rented, and you have to delete it in the portal.
