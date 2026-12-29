#!/bin/sh
# Go back to the normal settings, then switch on the named ones.
# usage: tune.sh <address> <CPUs for interrupts> [irq] [coalesce] [hugepages]
set -eu
address=$1 cpus=$2
shift 2
nics=$(sh "$(dirname "$0")/nics.sh" "$address")
all=$(seq -s, 0 $(($(nproc --all) - 1)))

interrupts_on() { # CPUs, separated by commas: each queue of the card gets the next one
    count=$(echo "$1" | tr , '\n' | wc -l)
    for nic in $nics; do
        i=0
        for irq in $(ls "/sys/class/net/$nic/device/msi_irqs" | sort -n); do
            # The kernel refuses to move some of them.
            echo "$1" | cut -d, -f$((i % count + 1)) > "/proc/irq/$irq/smp_affinity_list" || true
            i=$((i + 1))
        done
    done
}

wait_for_interrupts() { # microseconds; "normal" for what the card had at first
    for nic in $nics; do
        saved=/tmp/coalesce-$nic
        [ -f "$saved" ] || ethtool -c "$nic" | awk '/^rx-usecs:/ { print $2 }' > "$saved"
        usecs=$1
        [ "$usecs" != normal ] || usecs=$(cat "$saved")
        [ "$(ethtool -c "$nic" | awk '/^rx-usecs:/ { print $2 }')" = "$usecs" ] || ethtool -C "$nic" rx-usecs "$usecs"
    done
}

# This one also changes the CPU speed.
systemctl stop tuned 2> /dev/null || true
for governor in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
    [ ! -w "$governor" ] || echo performance > "$governor"
done

huge_pages=/sys/kernel/mm/transparent_hugepage/enabled
if [ -n "$nics" ]; then
    # irqbalance would move the interrupts again.
    systemctl stop irqbalance 2> /dev/null || true
    interrupts_on "$all"
    wait_for_interrupts normal
fi
[ ! -w "$huge_pages" ] || echo madvise > "$huge_pages"

for tuning in "$@"; do
    case $tuning in
        irq) interrupts_on "$cpus" ;;
        coalesce*) usecs=${tuning#coalesce}; wait_for_interrupts "${usecs:-100}" ;;
        hugepages) echo always > "$huge_pages" ;;
        *) echo "unknown tuning: $tuning" >&2; exit 1 ;;
    esac
done
sleep 2 # some network cards restart after a change
