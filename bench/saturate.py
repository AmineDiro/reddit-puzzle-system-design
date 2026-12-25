#!/usr/bin/env python3
"""Find the highest load one load generator revision sustains.

    python3 bench/saturate.py --client HEAD --mode tx       # paints per second
    python3 bench/saturate.py --client HEAD --mode clients  # connections

Raises the load step by step until a run is not sustained, and names what gave
out first. Fidelity, connections, delivery and lateness all have to hold. A step
fails only if it fails twice, since other work in the VM can stall one run.
"""

import argparse
import json
import time

import harness
from client_bench import add_run_options, config_from, fmt

STEPS = {
    "tx": [50_000, 75_000, 100_000, 130_000, 170_000, 220_000, 290_000, 380_000],
    "clients": [1_000, 5_000, 10_000, 20_000, 40_000, 80_000],
}


def step_config(config, mode, value):
    if mode == "clients":
        return {**config, "clients": value}
    wait_ms = config["clients"] * 1000 / value
    if wait_ms < 5:  # timers have a 1 ms resolution
        config = {**config, "clients": config["clients"] * 4}
        wait_ms *= 4
    wait = f"--min-pixel-wait {wait_ms:.0f} --max-pixel-wait {wait_ms:.0f}"
    extra = f"{config.get('extra_client_args') or ''} {wait}"
    # The scenario sets the same options: drop them, each may appear once.
    return {**config, "extra_client_args": extra, "client_args": "--pixels uniform --timing interval --reconnect"}


def limits(metrics, problems):
    """Reasons why this load does not count as sustained."""
    reasons = list(problems)
    # At a few paints per second, the edges of the window alone cost over 1%.
    if (metrics.get("tx_s") or 0) > 1000 and metrics["tx_delivery_ratio"] < 0.99:
        reasons.append(f"server received {metrics['tx_delivery_ratio']:.1%} of the paints")
    if (metrics.get("client_queue_ratio") or 1) < 0.99:
        reasons.append("QUIC receive queues overflow")
    if metrics.get("client_udp_rcvbuf_errors"):
        reasons.append("client UDP sockets drop packets")
    if (metrics.get("lateness_p99_us") or 0) > 100_000:
        reasons.append("P99 lateness above 100 ms")
    return reasons


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--client", default="HEAD")
    parser.add_argument("--mode", choices=STEPS, default="tx")
    parser.add_argument("--steps", type=int, nargs="*", help="override the load steps")
    add_run_options(parser)
    parser.set_defaults(scenario=None, warmup_secs=4, measure_secs=8, ramp_secs=4)
    args = parser.parse_args()
    args.scenario = args.scenario or {"tx": "tx", "clients": "realistic"}[args.mode]

    config = config_from(args)
    server, client = harness.resolve(args.server), harness.resolve(args.client)
    harness.build(server, "server")
    harness.build(client, "client")
    out = harness.RESULTS / "saturate" / f"{client[:7]}-{args.mode}-{time.strftime('%Y%m%d_%H%M%S')}"
    print(f"{'offered':>9} {'tx/s':>9} {'rx/s':>9} {'fidelity':>8} {'late p99':>9} {'cli cpu':>7} {'srv max':>7}")
    summary = []
    for value in args.steps or STEPS[args.mode]:
        for attempt in range(2):
            slot = out / f"{value}-{attempt}"
            record = harness.run_once(server, client, step_config(config, args.mode, value), slot, args.seed)
            m = record["metrics"]
            reasons = limits(m, record["problems"])
            if not reasons:
                break
        summary.append({"offered": value, "sustained": not reasons, "limits": reasons, "metrics": m})
        cells = [m.get(k) for k in ("tx_s", "rx_s", "fidelity", "lateness_p99_us", "client_cpu_cores")]
        cells.append(m.get("server_busiest_worker"))
        widths = (9, 9, 8, 9, 7, 7)
        print(f"{value:>9} " + " ".join(f"{fmt(c):>{w}}" for c, w in zip(cells, widths)), "; ".join(reasons))
        if reasons:
            break
    (out / "summary.json").write_text(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
