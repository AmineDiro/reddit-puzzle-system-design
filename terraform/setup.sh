#!/bin/bash
# Runs once, when a rented machine starts: installs the tools and tunes Linux.
# Then it restarts the machine. /root/ready appears when all is done.
# The log is in /var/log/canvas-setup.log.
set -euxo pipefail
[ ! -f /root/tune.sh ] || exit 0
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

# These settings are lost at a restart, so they run each time.
cat > /root/tune.sh <<'TUNE'
#!/bin/bash
set -x
for card in /sys/class/net/*/device; do
    card=$(basename "$(dirname "$card")")
    # Room for a whole round of packets: all workers send at the same moment.
    ethtool -G "$card" rx 8192 tx 4096 || ethtool -G "$card" rx 4096 tx 4096
    # Spread packets over all cores by port. Intel cards look only at the
    # address, so one core would get everything between two machines.
    ethtool -N "$card" rx-flow-hash udp4 sdfn
done
# Full CPU speed, where the machine lets us choose. The tuned service would
# change it back, to 1.2 GHz.
systemctl disable --now tuned || true
for governor in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
    if [ -w "$governor" ]; then echo performance > "$governor"; fi
done
touch /root/ready
TUNE
cat > /etc/systemd/system/canvas-tune.service <<'UNIT'
[Unit]
After=network-online.target
Wants=network-online.target
[Service]
Type=oneshot
ExecStart=/bin/bash /root/tune.sh
[Install]
WantedBy=multi-user.target
UNIT
systemctl enable canvas-tune.service

# The card may use all memory directly. Otherwise Linux must allow and forbid
# each packet's memory, which costs CPU time.
echo 'GRUB_CMDLINE_LINUX_DEFAULT="console=tty1 console=ttyS0 iommu=pt"' \
    > /etc/default/grub.d/zz-canvas.cfg
update-grub
systemd-run --on-active=5 systemctl reboot
