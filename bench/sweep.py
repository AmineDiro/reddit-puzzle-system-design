#!/usr/bin/env python3
"""Measure one load generator revision over the values of one option.

    python3 bench/sweep.py --flag=--endpoints --values 8 64 256
    python3 bench/sweep.py --flag=--udp-rcvbuf-kb --values 0 1024 4096 --scenario ramp

Values are visited in alternating order on every repetition.
"""

import argparse
import json
import re
import statistics
import time

import harness
from client_bench import add_run_options, config_from, fmt

COLUMNS = [
    "client_cpu_us_per_datagram", "client_kb_per_conn", "active_mean", "rx_s", "tx_s", "fidelity",
    "lateness_p99_us", "client_udp_rcvbuf_errors", "server_busiest_worker", "server_worker_cpu_cores",
]  # fmt: skip


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--client", default="HEAD")
    parser.add_argument("--flag", required=True, help="load generator option, e.g. --flag=--endpoints")
    parser.add_argument("--values", nargs="+", required=True)
    parser.add_argument("--repetitions", type=int, default=2)
    add_run_options(parser)
    args = parser.parse_args()

    config = config_from(args)
    server, client = harness.resolve(args.server), harness.resolve(args.client)
    harness.build(server, "server")
    harness.build(client, "client")
    name = f"{client[:7]}{args.flag}-{config['scenario']}-{time.strftime('%Y%m%d_%H%M%S')}"
    out = harness.RESULTS / "sweep" / name
    runs = {value: [] for value in args.values}
    for repetition in range(args.repetitions):
        for value in args.values if repetition % 2 == 0 else reversed(args.values):
            extra = f"{config.get('extra_client_args') or ''} {args.flag} {value}".strip()
            side = {**config, "extra_client_args": extra}
            if args.flag == "--endpoints":  # already set by the profile
                side = {**config, "endpoints": int(value)}
            slot = out / f"{re.sub('[^0-9A-Za-z]', '_', value)}-{repetition}"
            runs[value].append(harness.run_once(server, client, side, slot, args.seed + repetition))

    lines = [f"| {args.flag} | " + " | ".join(COLUMNS) + " |", "|" + "---:|" * (len(COLUMNS) + 1)]
    for value, records in runs.items():
        cells = []
        for column in COLUMNS:
            samples = [r["metrics"][column] for r in records if r["metrics"].get(column) is not None]
            cells.append(fmt(statistics.median(samples)) if samples else "n/a")
        lines.append(f"| {value} | " + " | ".join(cells) + " |")
    print("\n".join(lines))
    (out / "summary.json").write_text(json.dumps(runs, indent=2))


if __name__ == "__main__":
    main()
