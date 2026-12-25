#!/usr/bin/env python3
"""Run one load generator benchmark locally and print its metrics.

    python3 bench/client_bench.py --preflight
    python3 bench/client_bench.py --scenario realistic --clients 10000
    python3 bench/client_bench.py --client WORKTREE --scenario tx --measure 15
"""

import argparse
import sys
import time

import harness

# Pinned so that client results stay comparable: do not move during a campaign.
REFERENCE_SERVER = "c68c4e9ac33e68a53a118795f16e625a364e20c2"

SHOWN = [
    "active_mean", "connect_failures", "connections_dropped", "scheduled_s", "tx_s", "fidelity", "missed_s",
    "lateness_p50_us", "lateness_p99_us", "rx_s", "rx_mbytes_s", "updates_s", "delivery_ratio",
    "tx_delivery_ratio", "client_queue_ratio", "enqueue_errors",
    "latency_p50_ms", "latency_p99_ms", "client_cpu_cores", "client_busiest_thread",
    "client_cpu_us_per_datagram", "client_rss_mb", "client_kb_per_conn", "client_udp_rcvbuf_errors",
    "client_ctx_switches_s", "server_worker_cpu_cores", "server_busiest_worker",
    "server_udp_rcvbuf_errors", "other_cpu_cores",
]  # fmt: skip


def add_run_options(parser):
    parser.add_argument("--scenario", default="realistic")
    parser.add_argument("--server", default=REFERENCE_SERVER, help="server revision")
    parser.add_argument("--clients", type=int)
    parser.add_argument("--processes", type=int, help="load generator processes")
    parser.add_argument("--endpoints", type=int, help="UDP endpoints per process")
    parser.add_argument("--server-workers", type=int)
    parser.add_argument("--server-cpus")
    parser.add_argument("--client-cpus")
    parser.add_argument("--cooldown-secs", type=int)
    parser.add_argument("--ramp", type=int, dest="ramp_secs")
    parser.add_argument("--warmup", type=int, dest="warmup_secs")
    parser.add_argument("--measure", type=int, dest="measure_secs")
    parser.add_argument("--extra-client-args")
    parser.add_argument("--extra-server-args")
    parser.add_argument("--seed", type=int, default=1)


CONFIG_KEYS = [
    "clients", "processes", "endpoints", "server_workers", "server_cpus", "client_cpus", "cooldown_secs",
    "ramp_secs", "warmup_secs", "measure_secs", "extra_client_args", "extra_server_args",
]  # fmt: skip


def config_from(args):
    return harness.load_config(args.scenario, overrides={k: getattr(args, k) for k in CONFIG_KEYS})


def fmt(value):
    if value is None:
        return "n/a"
    return f"{value:,.0f}" if abs(value) >= 1000 else f"{value:.3g}"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--preflight", action="store_true", help="check Docker, kernel and io_uring")
    parser.add_argument("--client", default="HEAD", help="client revision, or WORKTREE")
    add_run_options(parser)
    args = parser.parse_args()
    if args.preflight:
        sys.exit(0 if harness.preflight() else 1)

    config = config_from(args)
    server, client = harness.resolve(args.server), harness.resolve(args.client)
    harness.build(server, "server")
    harness.build(client, "client")
    out = harness.RESULTS / "single" / time.strftime("%Y%m%d_%H%M%S")
    record = harness.run_once(server, client, config, out, args.seed)
    for name in SHOWN:
        print(f"{name:28} {fmt(record['metrics'].get(name))}")
    print("problems:", "; ".join(record["problems"]) or "none")
    print("raw results:", out.relative_to(harness.ROOT))


if __name__ == "__main__":
    main()
