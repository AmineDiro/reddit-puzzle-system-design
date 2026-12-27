#!/bin/sh
# Inside the container: 2 workers on one end of a virtual cable, 3 load
# generators on the other end. The cable has one queue per worker.
set -e
bin=/cache/$1 players=$2
shift 2
mkdir -p /tmp/run/stats && cd /tmp/run
ip netns add s
ip netns add c
ip link add eth0 netns s numtxqueues 2 numrxqueues 2 type veth peer name eth0 netns c numtxqueues 2 numrxqueues 2
for n in s c; do
    ip -n $n link set lo up
    ip -n $n link set eth0 up txqueuelen 10000
    ip netns exec $n ethtool -L eth0 rx 2 tx 2 2> /dev/null || true # it may have them
done
ip -n s addr add 10.9.0.1/24 dev eth0
ip -n c addr add 10.9.0.2/24 dev eth0
sysctl -qw net.core.rmem_max=134217728 net.core.wmem_max=134217728

export GLIBC_TUNABLES=glibc.malloc.hugetlb=1:glibc.malloc.top_pad=67108864
ip netns exec s "$bin/server" --workers 2 --stats-dir stats > server.log 2>&1 &
sleep 1
for i in 1 2 3; do
    ip netns exec c taskset -c $((i + 2)) "$bin/client" --target 10.9.0.1:4433 --id "g$i" --metrics-dir . \
        --clients $((players / 3)) --max-conn-jitter 9000 --pixels uniform \
        --min-pixel-wait 100000 --max-pixel-wait 300000 "$@" > "client$i.log" 2>&1 &
done
sleep 12
ip netns exec s python3 /x/measure.py || { cat server.log; exit 1; }
