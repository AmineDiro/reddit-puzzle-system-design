#!/bin/bash
# Runs once, when a rented machine starts: installs the tools and tunes Linux.
# The log is in /var/log/canvas-setup.log. /root/ready appears when it is done.
set -euxo pipefail
exec > /var/log/canvas-setup.log 2>&1

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y build-essential cmake clang pkg-config git curl rsync \
    iptables iperf3 numactl linux-tools-generic "linux-tools-$(uname -r)"

export HOME=/root
curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal

cat > /etc/sysctl.d/99-canvas.conf <<'CONF'
# Big socket buffers: all updates of a round leave at once.
net.core.rmem_max = 134217728
net.core.wmem_max = 134217728
net.core.rmem_default = 67108864
net.core.wmem_default = 67108864
net.core.netdev_max_backlog = 300000
# Let perf read the CPU counters, for example cache misses.
kernel.perf_event_paranoid = -1
kernel.kptr_restrict = 0
CONF
sysctl -p /etc/sysctl.d/99-canvas.conf

for card in /sys/class/net/*/device; do
    card=$(basename "$(dirname "$card")")
    # Room for a whole round of packets: all workers send at the same moment.
    ethtool -G "$card" rx 8192 tx 4096 || ethtool -G "$card" rx 4096 tx 4096 || true
    # Spread packets over all cores by port. Intel cards look only at the
    # address, so one core would get everything between two machines.
    ethtool -N "$card" rx-flow-hash udp4 sdfn || true
done

# Do not track game packets in the firewall.
iptables -t raw -A PREROUTING -p udp --dport 4433 -j NOTRACK
iptables -t raw -A PREROUTING -p udp --sport 4433 -j NOTRACK
iptables -t raw -A OUTPUT -p udp --dport 4433 -j NOTRACK
iptables -t raw -A OUTPUT -p udp --sport 4433 -j NOTRACK

# Full CPU speed, where the machine lets us choose.
for governor in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
    if [ -w "$governor" ]; then echo performance > "$governor"; fi
done

touch /root/ready
