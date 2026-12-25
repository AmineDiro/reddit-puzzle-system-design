#!/usr/bin/env python3
"""Summarize the load generator campaign from the raw comparison runs.

    uv run --with matplotlib python3 bench/client_report.py

Reads bench/client_campaign.json and the matching bench_results/compare/ runs.
Prints the Markdown tables and writes results.csv and plots to docs/client_campaign/.
"""

import csv
import json
import statistics

import harness
from client_bench import fmt

OUT = harness.ROOT / "docs" / "client_campaign"
CPU = "client_cpu_us_per_datagram"
MEMORY = "client_kb_per_conn"
COLUMNS = {
    "CPU cores": "client_cpu_cores", "CPU us/datagram": CPU, "RSS MB": "client_rss_mb",
    "TX/s": "tx_s", "RX/s": "rx_s", "Fidelity": "fidelity", "P99 lateness us": "lateness_p99_us",
}  # fmt: skip
SCENARIOS = {"realistic": "Realistic, 10,000 clients", "tx": "TX-heavy, 1,000 clients at 25,000 paints/s"}
BLUE, INK, MUTED, GRID = "#257de0", "#191919", "#666666", "#e7e7e7"


def load(step, scenario):
    """Runs of both sides of a comparison, or None if it was not measured."""
    pattern = f"{step['before']}-{step['after']}-{scenario}-*"
    found = [d for d in (harness.RESULTS / "compare").glob(pattern) if (d / "report.md").exists()]
    if not found:
        return None
    if len(found) > 1:
        raise SystemExit(f"ambiguous: {', '.join(d.name for d in found)}")
    sides = {}
    for side in ("before", "after"):
        records = [json.loads(p.read_text()) for p in sorted(found[0].glob(f"{side}-*/run.json"))]
        sides[side] = [r["metrics"] for r in records if r["metrics"]]
    return sides


def median(runs, metric):
    values = [r[metric] for r in runs if r.get(metric) is not None]
    return statistics.median(values) if values else None


def ratio_range(runs, metric):
    """Before/after ratio: median, and the extremes over all pairs of runs."""
    before, after = ([r[metric] for r in runs[side]] for side in ("before", "after"))
    return (
        statistics.median(before) / statistics.median(after),
        min(before) / max(after),
        max(before) / min(after),
    )


def table(steps, scenario, rows):
    header = ["Commit", "Change", *COLUMNS, "Speedup vs parent (range)", "Chained speedup"]
    lines = ["| " + " | ".join(header) + " |", "|---|---|" + "---:|" * (len(header) - 2)]
    chained = 1.0
    for step in steps:
        runs = load(step, scenario)
        if runs is None:
            continue
        gain, low, high = ratio_range(runs, CPU)
        if not step.get("reverted"):
            chained *= gain
        cells = [fmt(median(runs["after"], m)) for m in COLUMNS.values()]
        speed = f"{gain:.2f}x ({low:.2f}-{high:.2f})"
        kept = "not kept" if step.get("reverted") else f"{chained:.2f}x"
        lines.append(f"| `{step['after']}` | {step['name']} | " + " | ".join([*cells, speed, kept]) + " |")
        for side in ("before", "after"):
            for metric in (*COLUMNS.values(), MEMORY, "client_ctx_switches_s"):
                values = [r[metric] for r in runs[side] if r.get(metric) is not None]
                if values:
                    spread = [statistics.median(values), min(values), max(values), len(values)]
                    rows.append([step["name"], scenario, step[side], side, metric, *spread])
    return "\n".join(lines)


def style(ax, title):
    ax.set_title(title, loc="left", fontsize=11, color=INK)
    ax.spines[["top", "right", "left"]].set_visible(False)
    ax.spines["bottom"].set_color("#c2c2c2")
    ax.tick_params(length=0, colors=MUTED)
    ax.set_axisbelow(True)
    ax.xaxis.grid(True, color=GRID, linewidth=0.8)


def plot_steps(plt, steps):
    measured = {s: [(st, load(st, s)) for st in steps] for s in SCENARIOS}
    figure, axes = plt.subplots(1, 2, figsize=(11, 4.6), sharey=True)
    for ax, (scenario, title) in zip(axes, SCENARIOS.items()):
        for y, (_, runs) in enumerate(measured[scenario]):
            if runs is None:
                ax.text(0, y, "not measured", va="center", ha="center", fontsize=8, color=MUTED)
                continue
            gain, low, high = ratio_range(runs, CPU)
            change, worst, best = ((1 / g - 1) * 100 for g in (gain, low, high))
            ax.plot([best, worst], [y, y], color=BLUE, linewidth=2, alpha=0.45)
            ax.plot([change], [y], "o", color=BLUE, markersize=8)
            ax.annotate(f"{change:+.0f}%", (change, y), (0, 7), textcoords="offset points",
                        ha="center", fontsize=8, color=INK)  # fmt: skip
        ax.axvline(0, color="#c2c2c2", linewidth=1)
        ax.set_xlabel("change in CPU per datagram vs parent, %", color=MUTED)
        style(ax, title)
    axes[0].set_yticks(range(len(steps)), [s["name"] for s in steps], color=INK)
    axes[0].set_ylim(len(steps) - 0.5, -0.7)
    figure.tight_layout()
    figure.savefig(OUT / "steps.svg")


def plot_total(plt, total):
    panels = [("realistic", CPU, "CPU per datagram, us (realistic)"),
              ("tx", CPU, "CPU per datagram, us (TX-heavy)"),
              ("realistic", MEMORY, "Memory per client, KB (realistic)")]  # fmt: skip
    figure, axes = plt.subplots(1, 3, figsize=(11, 1.9), sharey=True)
    for ax, (scenario, metric, title) in zip(axes, panels):
        runs = load(total, scenario)
        values = [median(runs[side], metric) for side in ("before", "after")]
        ax.barh([0, 1], values, color=BLUE, height=0.5)
        for y, value in enumerate(values):
            ax.annotate(fmt(value), (value, y), (4, 0), textcoords="offset points",
                        va="center", fontsize=9, color=INK)  # fmt: skip
        ax.set_xlim(0, max(values) * 1.18)
        style(ax, title)
    axes[0].set_yticks([0, 1], ["Baseline (Quinn)", "io_uring backend"], color=INK)
    axes[0].invert_yaxis()
    figure.tight_layout()
    figure.savefig(OUT / "total.svg")


def main():
    import matplotlib

    matplotlib.use("svg")
    import matplotlib.pyplot as plt

    plt.rcParams.update({"font.family": "sans-serif", "svg.hashsalt": "client", "font.size": 9})
    OUT.mkdir(parents=True, exist_ok=True)
    campaign = json.loads((harness.ROOT / "bench" / "client_campaign.json").read_text())
    rows = []
    for scenario, title in SCENARIOS.items():
        print(f"### {title}\n")
        print(table([*campaign["steps"]], scenario, rows), "\n")
        print("Measured directly:\n")
        print(table([campaign["total"]], scenario, rows), "\n")
    with open(OUT / "results.csv", "w", newline="") as file:
        writer = csv.writer(file)
        writer.writerow(["change", "scenario", "commit", "side", "metric", "median", "min", "max", "runs"])
        writer.writerows(rows)
    plot_steps(plt, campaign["steps"])
    plot_total(plt, campaign["total"])


if __name__ == "__main__":
    main()
