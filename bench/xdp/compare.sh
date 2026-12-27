#!/bin/sh
# Compare the CPU time of two versions of the server on this machine:
#   bench/xdp/compare.sh terraform af-xdp [players] [options of the load generator]
# Needs Docker and 6 CPUs. A run takes 30 seconds, each version runs twice.
set -e
cd "$(dirname "$0")/../.."
old=$1 new=$2 players=${3:-12000}
if [ $# -gt 3 ]; then shift 3; else set -- --delay-ms 2 100; fi
docker build -q -t canvas-xdp bench/xdp > /dev/null
box() { docker run --rm --privileged --ulimit memlock=-1 -v canvas-xdp-cache:/cache -v "$PWD/bench/xdp:/x:ro" "$@"; }

for version in "$old" "$new"; do
    git archive "$version" | box -i canvas-xdp sh /x/build.sh "$(git rev-parse "$version")"
done
for version in "$old" "$new" "$old" "$new"; do
    printf '%-12s ' "$version"
    box canvas-xdp sh /x/run.sh "$(git rev-parse "$version")" "$players" "$@"
done
