#!/bin/bash
# Prepare an Intel ixgbe card (82599, X540, X550) for the AF_XDP server:
#   xdp.sh eno1 46      card, workers. Run it before the server, as root.
# The why is in docs/AF_XDP.md. NOT tested on a real card yet.
set -euo pipefail
card=$1 workers=$2

# XDP refuses to load while the card joins packets together.
ethtool -K "$card" lro off
# Leave the VLAN tag in the packet: the server sends it back with the answer.
ethtool -K "$card" rxvlan off txvlan off

# Rules of an earlier call may point to queues that will be gone.
for rule in $(ethtool -n "$card" | awk '/^Filter:/ { print $2 }'); do
    ethtool -N "$card" delete "$rule"
done
ethtool -L "$card" combined "$workers"
# Fewer places than NIC_FRAMES, or the card always asks for more frames. And
# short lists stay in the cache.
ethtool -G "$card" rx 2048 tx 1024

# By itself the card uses only 16 queues. Rules on the lowest 10 bits of the
# player's port reach all of them, evenly. In a mask, ones mean: ignore.
ethtool -K "$card" ntuple on
for port in $(seq 0 1023); do
    ethtool -N "$card" flow-type udp4 src-port "$port" m 0xfc00 dst-port 4433 \
        action $((port % workers)) loc "$port" > /dev/null
done
echo "$card: $workers queues, $(ethtool -n "$card" | grep -c '^Filter:') rules"
