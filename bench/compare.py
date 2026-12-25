#!/usr/bin/env python3
"""Compare two load generator revisions (or option sets) with interleaved runs.

    python3 bench/compare.py --before HEAD~1 --after HEAD --repetitions 3
    python3 bench/compare.py --before HEAD --after HEAD --after-args "--endpoints 128"

Runs alternate A B B A A B ... so that slow drift of the machine hits both sides
equally. Finished runs are kept: rerunning the same command resumes. A
difference is only called better or worse if it exceeds the noise floor and the
two ranges do not overlap.
"""

import argparse
import hashlib
import json
import statistics

import harness
from client_bench import add_run_options, config_from, fmt

# (metric, True if higher is better, None if neither)
METRICS = [
    ("client_cpu_us_per_datagram", False),
    ("client_cpu_cores", False),
    ("client_rss_mb", False),
    ("client_kb_per_conn", False),
    ("client_ctx_switches_s", None),
    ("active_mean", True),
    ("connects_s", None),
    ("fidelity", True),
    ("tx_s", None),
    ("lateness_p99_us", False),
    ("rx_s", None),
    ("delivery_ratio", True),
    ("tx_delivery_ratio", True),
    ("client_queue_ratio", True),
    ("latency_p50_ms", False),
    ("latency_p99_ms", False),
    ("client_udp_rcvbuf_errors", False),
    ("server_worker_cpu_cores", None),
    ("server_busiest_worker", None),
    ("other_cpu_cores", None),
]

# Identical builds differ by up to this much (see docs/client_benchmarks.md).
MIN_CHANGE = 0.02


def verdict(before, after, higher_is_better):
    if higher_is_better is None or max(before) == min(before) == max(after) == min(after):
        return ""
    change = abs(statistics.median(after) - statistics.median(before))
    if change < MIN_CHANGE * abs(statistics.median(before)):
        return "within noise"
    if max(before) < min(after):
        return "better" if higher_is_better else "worse"
    if max(after) < min(before):
        return "worse" if higher_is_better else "better"
    return "within noise"


def table(before_runs, after_runs):
    lines = ["| Metric | Before | After | Change | Verdict |", "|---|---:|---:|---:|---|"]
    for name, better in METRICS:
        columns = []
        for runs in (before_runs, after_runs):
            columns.append([r["metrics"][name] for r in runs if r["metrics"].get(name) is not None])
        before, after = columns
        if not before and not after:
            continue
        cells = [
            f"{fmt(statistics.median(c))} ({fmt(min(c))}-{fmt(max(c))})" if c else "n/a" for c in columns
        ]
        change, note = "", ""
        if before and after:
            base = statistics.median(before)
            change = f"{statistics.median(after) / base - 1:+.1%}" if base else ""
            note = verdict(before, after, better)
        lines.append(f"| {name} | {cells[0]} | {cells[1]} | {change} | {note} |")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--before", required=True)
    parser.add_argument("--after", required=True)
    parser.add_argument("--before-args", default="", help="extra client options for the before side")
    parser.add_argument("--after-args", default="", help="extra client options for the after side")
    parser.add_argument("--before-processes", type=int)
    parser.add_argument("--after-processes", type=int)
    parser.add_argument("--repetitions", type=int, default=3)
    add_run_options(parser)
    args = parser.parse_args()

    config = config_from(args)
    server = harness.resolve(args.server)
    harness.build(server, "server")
    sides = {}
    for name in ("before", "after"):
        commit = harness.resolve(getattr(args, name))
        harness.build(commit, "client")
        extra = f"{config.get('extra_client_args') or ''} {getattr(args, name + '_args')}".strip()
        processes = getattr(args, name + "_processes") or config["processes"]
        sides[name] = (commit, {**config, "extra_client_args": extra, "processes": processes})

    # The directory name identifies the exact comparison, which makes it resumable.
    key = json.dumps([server, sides], sort_keys=True)
    label = f"{sides['before'][0][:7]}-{sides['after'][0][:7]}-{config['scenario']}"
    out = harness.RESULTS / "compare" / f"{label}-{hashlib.sha1(key.encode()).hexdigest()[:6]}"

    runs = {"before": [], "after": []}
    for repetition in range(args.repetitions):
        order = ("before", "after") if repetition % 2 == 0 else ("after", "before")
        for side in order:
            slot = out / f"{side}-{repetition}"
            if (slot / "run.json").exists():
                record = json.loads((slot / "run.json").read_text())
            else:
                commit, side_config = sides[side]
                record = harness.run_once(server, commit, side_config, slot, args.seed + repetition)
            if record["problems"]:
                print(f"{slot.name}: {'; '.join(record['problems'])}", flush=True)
            if record["metrics"]:
                runs[side].append(record)

    if not runs["before"] or not runs["after"]:
        raise SystemExit("no usable runs")
    report = "\n".join(
        [
            f"### {config['scenario']}, {config['clients']} clients, {args.repetitions} repetitions",
            "",
            *(
                f"- {side}: `{commit[:7]}` {harness.describe(commit)} `{cfg['extra_client_args']}`"
                for side, (commit, cfg) in sides.items()
            ),
            f"- server: `{server[:7]}`; median (min-max)",
            "",
            table(runs["before"], runs["after"]),
            "",
        ]
    )
    (out / "report.md").write_text(report)
    print(report)
    print("raw results:", out.relative_to(harness.ROOT))


if __name__ == "__main__":
    main()
