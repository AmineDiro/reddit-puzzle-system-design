# Load generator campaign

Local, relative measurements of the QUIC load generator. Server and load
generator run in one OrbStack Linux VM on disjoint virtual CPUs. The numbers
compare commits with each other; they do not predict bare-metal throughput.

## Reproduce

```bash
python3 bench/client_bench.py --preflight               # Docker, kernel, io_uring
python3 bench/client_bench.py --scenario realistic      # one run
python3 bench/compare.py --before HEAD~1 --after HEAD   # interleaved A/B
```

`bench/scenarios.json` holds the scenarios and the machine profile. Raw files go
to `bench_results/`, which is not committed.
