#!/bin/sh
# Profile the running server from the inside of its results folder.
# usage: profile.sh <seconds> [all]
#
# perf.txt         cycles, cache misses, wrong branch guesses of the workers
# machine.txt      the same for the whole machine, with all interrupts
# With "all", after that, 5 seconds each:
# memory.txt       how long the workers wait for RAM, and for whose
# perf.script.gz   where the time goes, for a flamegraph
# misses.txt       which functions wait for RAM
# addresses.txt.gz the same with the address of the data
# shared.txt       memory that several threads fight over
set -u
threads=$(ps -T -o tid=,comm= -p "$(pgrep -x server)" | awk '/worker/ { print $1 }' | paste -sd,)

perf stat -o machine.txt -a -e cycles,instructions sleep "$1" &
perf stat -o perf.txt -t "$threads" \
    -e cycles,instructions,cache-references,cache-misses,branches,branch-misses sleep "$1"
wait
[ "${2:-}" = all ] || exit 0

# Only the counters this CPU has.
events=cycles
for event in cycle_activity.stalls_l2_pending cycle_activity.stalls_ldm_pending \
    mem_load_uops_retired.l3_hit mem_load_uops_l3_miss_retired.local_dram mem_load_uops_l3_miss_retired.remote_dram \
    L1-dcache-load-misses dTLB-load-misses; do
    if perf stat -e "$event" true > /dev/null 2>&1; then events=$events,$event; fi
done
perf stat -o memory.txt -t "$threads" -e "$events" sleep 5
perf record -q -F 299 -g -a -o ../cpu.data sleep 5
perf record -q -e mem_load_uops_retired.l3_miss:pp -c 20011 -d -a -o ../misses.data sleep 5
perf c2c record -o ../shared.data -a sleep 5 > /dev/null

perf script -i ../cpu.data | gzip > perf.script.gz
perf script -i ../misses.data -F addr,ip,sym,symoff | gzip > addresses.txt.gz
perf script -i ../misses.data -F ip,sym | awk 'NF { $1 = ""; print }' | sort | uniq -c | sort -rn > misses.txt
timeout 60 perf c2c report -i ../shared.data --stdio > shared.txt
rm -f ../cpu.data ../misses.data ../shared.data
