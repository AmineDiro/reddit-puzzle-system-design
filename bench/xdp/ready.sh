#!/bin/bash
# After the AF_XDP server has started on a real card: wait until the link is
# back, spread the players over all queues, and let each core handle the
# interrupts of its own worker's queue.
# usage: ready.sh <card> <address of the other machine>
set -eu
card=$1 other=$2
for _ in $(seq 40); do
    grep -q "Zero copy" server.log 2> /dev/null && ping -c 1 -W 1 "$other" > /dev/null && break
    sleep 0.5
done
grep -q "Zero copy: true" server.log || { echo "no zero copy:"; tail -5 server.log; exit 1; }

# By itself the card uses only 16 queues. Rules on the lowest 10 bits of the
# player's port reach all of them, evenly. In a mask, ones mean: ignore.
workers=$(cat /proc/"$(pgrep -x server)"/task/*/comm | grep -c '^worker-')
for port in $(seq 0 1023); do
    ethtool -N "$card" flow-type udp4 src-port "$port" m 0xfc00 dst-port 4433 \
        action $((port % workers)) loc "$port" > /dev/null
done

for task in /proc/"$(pgrep -x server)"/task/*; do
    name=$(cat "$task/comm")
    case $name in worker-*) ;; *) continue ;; esac
    irq=$(awk -v name="$card-TxRx-${name#worker-}" '$NF == name { sub(":", "", $1); print $1 }' /proc/interrupts)
    awk '/^Cpus_allowed_list/ { print $2 }' "$task/status" > "/proc/irq/$irq/smp_affinity_list"
done
echo "$(cat /proc/irq/*/smp_affinity_list | wc -l) interrupts, $card is ready"
