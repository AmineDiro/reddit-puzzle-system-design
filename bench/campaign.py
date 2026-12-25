#!/usr/bin/env python3
"""Benchmark every server commit of a range and report what each one changed.

    python3 bench/campaign.py --baseline SHA --head HEAD --dry-run
    python3 bench/campaign.py --baseline SHA --head HEAD --scenario realistic --repetitions 3
    python3 bench/campaign.py --commit SHA
    python3 bench/campaign.py --inventory ansible/inventory.ini --baseline SHA --head HEAD

Runs locally in Docker, or on the machines of an Ansible inventory. Only the
server revision varies: client, scenario and settings are the same for all.
Rerunning the same command resumes; finished runs are not repeated.
"""

import argparse
import hashlib
import json
import random
import shutil
import statistics
import subprocess
import sys

import analyze
import harness
from client_bench import CONFIG_KEYS, fmt
from compare import verdict

# The frozen load generator of docs/client_benchmarks.md, plus wire format v2.
REFERENCE_CLIENT = "09832cc7a05730b884fa83fbeff59ae37893cc52"
SERVER_PATHS = ["server", "protocol"]
ATTEMPTS = 2

# (metric, title, whether higher is better)
METRICS = [
    ("server_cpu_us_per_update", "CPU us/delivered update", False),
    ("server_bytes_per_update", "Bytes/delivered update", False),
    ("server_worker_cpu_cores", "Worker CPU cores", False),
    ("server_busiest_worker", "Busiest worker", False),
    ("server_rss_mb", "RSS MB", False),
    ("active_mean", "Connections", True),
    ("updates_s", "Delivered updates/s", True),
    ("delivery_ratio", "Delivery ratio", True),
    ("latency_p50_ms", "P50 latency ms", False),
    ("latency_p99_ms", "P99 latency ms", False),
]  # fmt: skip


def git(*args):
    return harness.sh("git", "-C", str(harness.ROOT), *args)


def discover(baseline, head):
    """The baseline and every later commit that changes the server, in order."""
    changed = git("rev-list", "--reverse", f"{baseline}..{head}", "--", *SERVER_PATHS).split()
    return [baseline, *(c for c in changed if c != baseline)]


def wire_args(commit):
    """Servers that use the protocol crate speak wire format v2."""
    manifest = git("show", f"{commit}:server/Cargo.toml")
    return "--wire v2" if "protocol =" in manifest else "--wire v1"


def plan(commits, scenarios, repetitions, seed):
    """All runs. Commits are shuffled within a repetition, so that slow drift
    of the machine does not favour early or late commits."""
    rng = random.Random(seed)
    runs = []
    for scenario in scenarios:
        for repetition in range(repetitions):
            order = list(commits)
            rng.shuffle(order)
            runs += [(scenario, repetition, commit) for commit in order]
    return runs


class Local:
    """Docker on this machine."""

    profile = "local"

    def prepare(self, commits, client):
        for commit in commits:
            harness.build(commit, "server")
        harness.build(client, "client")

    def run(self, server, client, config, slot, seed):
        return harness.run_once(server, client, config, slot, seed)


class Remote:
    """The machines of an Ansible inventory, through ansible/campaign.yml.

    Everything lives in /opt/canvas-campaign on the hosts, and only processes
    recorded in its PID files are ever stopped.
    """

    profile = "remote"

    def __init__(self, inventory):
        self.inventory = inventory

    def play(self, tags, **variables):
        command = ["ansible-playbook", "-i", self.inventory, str(harness.ROOT / "ansible" / "campaign.yml")]
        subprocess.run([*command, "--tags", tags, "-e", json.dumps(variables)], check=True)

    def prepare(self, commits, client):
        archives = harness.RESULTS / "campaign" / "archives"
        archives.mkdir(parents=True, exist_ok=True)
        for commit, role in [*((c, "server") for c in commits), (client, "client")]:
            archive = archives / f"{commit}.tar.gz"
            git("archive", "--format=tar.gz", "-o", str(archive), commit)
            self.play("build", commit=commit, build_role=role, archive=str(archive))

    def run(self, server, client, config, slot, seed):
        if slot.exists():
            shutil.rmtree(slot)
        slot.mkdir(parents=True)
        self.play(
            "run",
            server_commit=server,
            client_commit=client,
            server_workers=config["server_workers"],
            server_args=harness.server_args(config),
            client_args=harness.client_args(config, seed),
            client_processes=config["processes"],
            run_secs=config["ramp_secs"] + config["warmup_secs"] + config["measure_secs"] + 5,
            out_dir=str(slot),
        )
        metrics, problems = analyze.analyze(slot, config)
        record = {
            "server": server,
            "client": client,
            "seed": seed,
            "config": config,
            "problems": problems,
            "metrics": metrics,
        }
        (slot / "run.json").write_text(json.dumps(record, indent=2))
        return record


def measure(backend, server, client, config, slot, seed):
    """A finished record from disk, or a new run. Invalid runs are repeated."""
    saved = slot / "run.json"
    if saved.exists():
        record = json.loads(saved.read_text())
        if not record["problems"]:
            return record
    config = {**config, "extra_client_args": f"{config['extra_client_args']} {wire_args(server)}"}
    for attempt in range(ATTEMPTS):
        record = backend.run(server, client, config, slot, seed)
        if not record["problems"]:
            break
        print(f"  invalid run {attempt + 1}/{ATTEMPTS}: {'; '.join(record['problems'])}", flush=True)
    return record


def values(records, metric):
    return [r["metrics"][metric] for r in records if r["metrics"].get(metric) is not None]


def change(before, after, higher_is_better):
    """Relative change of the medians, in bold if it is more than noise."""
    if not before or not after or not statistics.median(before):
        return "n/a"
    text = f"{statistics.median(after) / statistics.median(before) - 1:+.1%}"
    # The word matters: a table must not rely on formatting alone.
    note = verdict(before, after, higher_is_better)
    return f"**{text}** {note}" if note in ("better", "worse") else text


def report(commits, scenario, valid, invalid, repetitions):
    lines = [f"## {scenario}", ""]
    lines += ["| Commit | Change | Valid runs |", "|---|---|---:|"]
    for commit in commits:
        lines.append(f"| `{commit[:7]}` | {harness.describe(commit)} | {len(valid[commit])}/{repetitions} |")
    for commit, problems in invalid:
        lines.append(f"\nInvalid run of `{commit[:7]}`, not used: {'; '.join(problems)}")
    for metric, title, better in METRICS:
        if not any(values(valid[c], metric) for c in commits):
            continue
        lines += ["", f"### {title}", ""]
        lines += ["| Commit | Median | Range | vs parent | vs baseline |", "|---|---:|---:|---:|---:|"]
        for index, commit in enumerate(commits):
            mine = values(valid[commit], metric)
            if not mine:
                lines.append(f"| `{commit[:7]}` | n/a | | | |")
                continue
            parent = values(valid[commits[index - 1]], metric) if index else []
            baseline = values(valid[commits[0]], metric) if index else []
            cells = [
                fmt(statistics.median(mine)),
                f"{fmt(min(mine))} to {fmt(max(mine))}",
                change(parent, mine, better) if index else "",
                change(baseline, mine, better) if index else "",
            ]
            lines.append(f"| `{commit[:7]}` | " + " | ".join(cells) + " |")
    return "\n".join(lines) + "\n"


def plot(commits, scenario, valid, out):
    """One panel per cost metric: median and range of every commit."""
    try:
        import matplotlib
    except ImportError:
        print("no plots: run with `uv run --with matplotlib python3 bench/campaign.py ...`")
        return
    matplotlib.use("svg")
    import matplotlib.pyplot as plt

    shown = METRICS[:3]
    figure, axes = plt.subplots(1, len(shown), figsize=(4 * len(shown), 1.4 + 0.32 * len(commits)), sharey=True)
    for ax, (metric, title, _) in zip(axes, shown):
        for y, commit in enumerate(commits):
            mine = values(valid[commit], metric)
            if mine:
                ax.plot([min(mine), max(mine)], [y, y], color="#257de0", linewidth=2, alpha=0.45)
                ax.plot([statistics.median(mine)], [y], "o", color="#257de0", markersize=8)
        ax.set_title(title, loc="left", fontsize=10, color="#191919")
        ax.set_xlim(left=0)
        ax.spines[["top", "right", "left"]].set_visible(False)
        ax.tick_params(length=0, colors="#666666")
        ax.xaxis.grid(True, color="#e7e7e7")
        ax.set_axisbelow(True)
    axes[0].set_yticks(range(len(commits)), [f"{harness.describe(c)[:48]}  {c[:7]}" for c in commits], fontsize=8)
    axes[0].invert_yaxis()
    figure.tight_layout()
    figure.savefig(out / f"{scenario}.svg")
    plt.close(figure)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("--inventory", help="Ansible inventory; without it, runs are local in Docker")
    parser.add_argument("--baseline", help="first commit; all others are also compared to it")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--commit", help="measure only this commit")
    parser.add_argument("--client", default=REFERENCE_CLIENT, help="load generator revision")
    parser.add_argument("--backend", default="uring", choices=["uring", "quinn"], help="load generator backend")
    parser.add_argument("--scenario", nargs="+", default=["realistic"])
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--dry-run", action="store_true", help="show the plan and stop")
    for key in CONFIG_KEYS:
        kind = str if key.endswith(("cpus", "args")) else int
        parser.add_argument("--" + key.replace("_", "-"), type=kind)
    args = parser.parse_args()
    if bool(args.commit) == bool(args.baseline):
        parser.error("give either --baseline (with --head) or --commit")

    if args.commit:
        commits = [harness.resolve(args.commit)]
    else:
        commits = discover(harness.resolve(args.baseline), harness.resolve(args.head))
    client = harness.resolve(args.client)
    backend = Remote(args.inventory) if args.inventory else Local()
    overrides = {k: getattr(args, k) for k in CONFIG_KEYS}
    overrides["extra_client_args"] = f"--backend {args.backend} {args.extra_client_args or ''}".strip()
    configs = {s: harness.load_config(s, backend.profile, overrides) for s in args.scenario}
    runs = plan(commits, args.scenario, args.repetitions, args.seed)

    # Results are shared by all campaigns with the same client and settings.
    def folder(scenario):
        key = json.dumps([client, configs[scenario], args.inventory], sort_keys=True)
        digest = hashlib.sha1(key.encode()).hexdigest()[:8]
        return harness.RESULTS / "campaign" / f"{scenario}-{backend.profile}-{digest}"

    def slot(scenario, repetition, commit):
        return folder(scenario) / commit[:12] / str(repetition)

    todo = [r for r in runs if not (slot(*r) / "run.json").exists()]
    seconds = sum(sum(configs[s][k] for k in ("ramp_secs", "warmup_secs", "measure_secs")) + 12 for s, _, _ in todo)
    print(f"{len(commits)} commits, {len(runs)} runs, {len(todo)} left, about {seconds / 60:.0f} min")
    for commit in commits:
        print(f"  {commit[:7]} {harness.describe(commit)}")
    if args.dry_run:
        for scenario, config in configs.items():
            print(f"{scenario}: server {harness.server_args(config)} | client {harness.client_args(config, args.seed)}")
        for scenario, repetition, commit in todo:
            print(f"  run {scenario} #{repetition} {commit[:7]}")
        return

    if todo:
        backend.prepare(commits, client)
    valid = {s: {c: [] for c in commits} for s in args.scenario}
    invalid = {s: [] for s in args.scenario}
    for number, (scenario, repetition, commit) in enumerate(runs, 1):
        print(f"[{number}/{len(runs)}] {scenario} #{repetition} {commit[:7]}", flush=True)
        record = measure(
            backend, commit, client, configs[scenario], slot(scenario, repetition, commit), args.seed + repetition
        )
        if record["problems"]:
            invalid[scenario].append((commit, record["problems"]))
        else:
            valid[scenario][commit].append(record)

    name = f"{commits[0][:7]}-{commits[-1][:7]}"
    out = harness.RESULTS / "campaign" / f"report-{name}-{'-'.join(args.scenario)}"
    out.mkdir(parents=True, exist_ok=True)
    header = [
        f"# Server campaign {name}",
        "",
        f"Client `{client[:7]}` ({args.backend}), {backend.profile} profile, {args.repetitions} repetitions in",
        "random order. Bold marks a change above the noise floor with no overlap between runs.",
        "",
    ]
    text = "\n".join(header)
    for scenario in args.scenario:
        text += "\n" + report(commits, scenario, valid[scenario], invalid[scenario], args.repetitions)
        plot(commits, scenario, valid[scenario], out)
        text += f"\n![Cost per commit]({scenario}.svg)\n"
    text += f"\nSettings:\n\n```json\n{json.dumps(configs, indent=2)}\n```\n"
    (out / "report.md").write_text(text)
    print(text)
    print("report:", (out / "report.md").relative_to(harness.ROOT))
    if any(invalid.values()):
        sys.exit(1)


if __name__ == "__main__":
    main()
