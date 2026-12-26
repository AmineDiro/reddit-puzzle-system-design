#!/bin/sh
# Start several load generator processes plus a resource sampler, then wait.
# usage: loadgen.sh <client-binary> <target> <results-dir> <processes> <name> "<client args>"
set -eu
binary=$1 target=$2 results=$3 processes=$4 name=$5 client_args=$6
here=$(dirname "$0")

python3 "$here/sampler.py" --process client --out "$results/${name}_system.jsonl" &
i=1
while [ "$i" -le "$processes" ]; do
    # client_args is a list of options: word splitting is intended.
    # shellcheck disable=SC2086
    "$binary" --target "$target" --id "$name-$i" --metrics-dir "$results" $client_args \
        > "$results/$name-$i.log" 2>&1 &
    i=$((i + 1))
done
wait
