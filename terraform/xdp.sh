#!/bin/bash
# Prepare an Intel ixgbe card (82599, X540, X550) for the AF_XDP server:
#   xdp.sh eno1 46      card, workers. Run it before the server, as root.
# The why is in docs/AF_XDP.md. Tested on an X540.
set -euo pipefail
card=$1 workers=$2

# XDP refuses to load while the card joins packets together.
ethtool -K "$card" lro off
# Leave the VLAN tag in the packet: the server sends it back with the answer.
ethtool -K "$card" rxvlan off txvlan off
ethtool -L "$card" combined "$workers"
# Fewer places than NIC_FRAMES, or the card always asks for more frames. And
# short lists stay in the cache.
ethtool -G "$card" rx 2048 tx 1024

# For the rules that bench/xdp/ready.sh adds when the server runs: the driver
# forgets them when the server starts.
ethtool -K "$card" ntuple on
