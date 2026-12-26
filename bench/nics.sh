#!/bin/sh
# Print the network cards behind an address: looks through VLANs and bonds.
# usage: nics.sh <address>
cards() {
    if [ -e "/sys/class/net/$1/device" ]; then echo "$1"; fi
    for lower in /sys/class/net/"$1"/lower_*; do
        if [ -e "$lower" ]; then cards "${lower##*/lower_}"; fi
    done
}
cards "$(ip -o addr | awk -v a="$1" 'index($4, a "/") == 1 { sub("@.*", "", $2); print $2; exit }')"
