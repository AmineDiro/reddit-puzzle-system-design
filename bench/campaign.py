#!/usr/bin/env python3
"""Benchmark one or more commits and report what each one changed.

    python3 bench/campaign.py --preflight                   check Docker and io_uring
    python3 bench/campaign.py HEAD                          one commit
    python3 bench/campaign.py HEAD~1 HEAD                   compare two commits
    python3 bench/campaign.py A..HEAD                       every server commit of a range
    python3 bench/campaign.py --vary client HEAD~1 HEAD     compare load generators

Runs locally in Docker, or with --inventory on the machines of an Ansible
inventory. Run the same command again to resume: finished runs are kept.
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

SERVER_PATHS = ["server", "protocol"]
ATTEMPTS = 2
# Identical builds differ by up to this much.
MIN_CHANGE = 0.02

# (metric, title, whether higher is better)
METRICS = {
    "server": [
        ("server_cpu_us_per_update", "CPU us per delivered update", False),
        ("server_bytes_per_update", "Bytes per delivered update", False),
        ("server_worker_cpu_cores", "Worker CPU cores", False),
        ("server_rss_mb", "Memory MB", False),
        ("updates_s", "Delivered updates/s", True),
        ("latency_p50_ms", "P50 latency ms", False),
        ("latency_p99_ms", "P99 latency ms", False),
    ],
    "client": [
        ("client_cpu_us_per_datagram", "CPU us per datagram", False),
        ("client_kb_per_conn", "Memory KB per client", False),
        ("tx_s", "Paints/s", True),
        ("rx_s", "Received datagrams/s", True),
        ("lateness_p99_us", "P99 paint delay us", False),
    ],
}

OPTIONS = {
    "clients": int, "processes": int, "endpoints": int, "server_workers": int, "server_cpus": str,
    "client_cpus": str, "cooldown_secs": int, "ramp_secs": int, "warmup_secs": int, "measure_secs": int,
    "extra_client_args": str, "extra_server_args": str,
}  # fmt: skip


def fmt(value):
    return f"{value:,.0f}" if abs(value) >= 1000 else f"{value:.3g}"


def expand(revisions):
    """Commits in the given order. A range means the commit it starts from and
    every later one that changes the server."""
    commits = []
    for revision in revisions:
        if ".." in revision:
            start, end = revision.split("..")
            commits.append(harness.resolve(start))
            log = harness.git("rev-list", "--reverse", f"{start}..{end or 'HEAD'}", "--", *SERVER_PATHS)
            commits += log.split()
        else:
            commits.append(harness.resolve(revision))
    return list(dict.fromkeys(commits))


def verdict(before, after, higher_is_better):
    """better or worse if the medians differ enough and no two runs overlap."""
    change = statistics.median(after) - statistics.median(before)
    if abs(change) < MIN_CHANGE * abs(statistics.median(before)):
        return ""
    if min(after) <= max(before) and min(before) <= max(after):
        return ""
    return "better" if (change > 0) == higher_is_better else "worse"


def remote(inventory, tags, **variables):
    """Run ansible/campaign.yml. Files live in /opt/canvas-campaign on the
    hosts, and only processes the playbook started are ever stopped."""
    playbook = str(harness.ROOT / "ansible" / "campaign.yml")
    command = ["ansible-playbook", "-i", inventory, playbook, "--tags", tags, "-e", json.dumps(variables)]
    subprocess.run(command, check=True)


def build(commit, role, inventory):
    if not inventory:
        return harness.build(commit, role)
    archive = harness.RESULTS / f"{commit}.tar.gz"
    harness.RESULTS.mkdir(exist_ok=True)
    harness.git("archive", "--format=tar.gz", "-o", str(archive), commit)
    remote(inventory, "build", commit=commit, build_role=role, archive=str(archive))


def run(server, client, config, slot, seed, inventory):
    """One measurement. Returns its record, also written to run.json."""
    if slot.exists():
        shutil.rmtree(slot)  # an interrupted run
    slot.mkdir(parents=True)
    problems = []
    if inventory:
        remote(
            inventory,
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
    else:
        problems = harness.run(server, client, config, slot, seed)
    metrics, invalid = analyze.analyze(slot, config)
    record = {
        "server": server,
        "client": client,
        "config": config,
        "problems": problems + invalid,
        "metrics": metrics,
    }
    # Written last: its presence marks the run as complete.
    (slot / "run.json").write_text(json.dumps(record, indent=2))
    return record


def measure(server, client, config, slot, seed, inventory):
    """A finished record from disk, or a new run. Invalid runs are repeated."""
    saved = slot / "run.json"
    if saved.exists():
        record = json.loads(saved.read_text())
        if not record["problems"]:
            return record
    for _ in range(ATTEMPTS):
        record = run(server, client, config, slot, seed, inventory)
        if not record["problems"]:
            break
        print(f"  invalid run: {'; '.join(record['problems'])}", flush=True)
    return record


def valid_values(records, metric):
    values = [r["metrics"].get(metric) for r in records if not r["problems"]]
    return [v for v in values if v is not None]


def report(commits, records, metrics):
    """One table per metric; each commit is compared with the one above it."""
    if len(commits) == 1:
        lines = ["| Metric | Median | Range |", "|---|---:|---:|"]
        for metric, title, _ in metrics:
            values = valid_values(records[commits[0]], metric)
            if values:
                lines.append(f"| {title} | {fmt(statistics.median(values))} | {fmt(min(values))} to {fmt(max(values))} |")
        return "\n".join(lines)
    lines = []
    for metric, title, higher_is_better in metrics:
        lines += [f"### {title}", "", "| Commit | Median | Range | Change | Verdict |", "|---|---:|---:|---:|---|"]
        before = []
        for commit in commits:
            values = valid_values(records[commit], metric)
            name = f"`{commit[:7]}` {harness.describe(commit)}"
            if not values:
                lines.append(f"| {name} | n/a | | | |")
                continue
            change, note = "", ""
            if before and statistics.median(before):
                change = f"{statistics.median(values) / statistics.median(before) - 1:+.1%}"
                note = verdict(before, values, higher_is_better)
            spread = f"{fmt(min(values))} to {fmt(max(values))}"
            lines.append(f"| {name} | {fmt(statistics.median(values))} | {spread} | {change} | {note} |")
            before = values
        lines.append("")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    parser.add_argument("commits", nargs="*", help="revisions, ranges A..B, or WORKTREE")
    parser.add_argument("--preflight", action="store_true", help="check the environment and stop")
    parser.add_argument("--dry-run", action="store_true", help="show the plan and stop")
    parser.add_argument("--vary", choices=["server", "client"], default="server", help="what the commits are")
    parser.add_argument("--server", default="HEAD", help="fixed server for --vary client")
    parser.add_argument("--client", default="HEAD", help="fixed load generator for --vary server")
    parser.add_argument("--scenario", default="realistic", help="a workload from bench/scenarios.json")
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument("--inventory", help="Ansible inventory; without it, runs are local")
    for name, kind in OPTIONS.items():
        parser.add_argument("--" + name.replace("_", "-"), type=kind)
    args = parser.parse_args()
    if args.preflight:
        sys.exit(0 if harness.preflight() else 1)
    if not args.commits:
        parser.error("which commits? For example: HEAD~1 HEAD")

    commits = expand(args.commits)
    fixed_role = "client" if args.vary == "server" else "server"
    fixed = harness.resolve(getattr(args, fixed_role))
    config = harness.load_config(
        args.scenario, "remote" if args.inventory else "local", {k: getattr(args, k) for k in OPTIONS}
    )

    # Results are shared by all commands with the same fixed side and settings.
    key = json.dumps([args.vary, fixed, config, args.inventory], sort_keys=True)
    out = harness.RESULTS / f"{args.vary}-{args.scenario}-{hashlib.sha1(key.encode()).hexdigest()[:8]}"
    # Shuffled within a repetition: slow drift must not favour some commits.
    plan = []
    for repetition in range(args.repetitions):
        order = random.Random(repetition).sample(commits, len(commits))
        plan += [(repetition, commit, out / commit[:12] / str(repetition)) for commit in order]
    todo = [slot for *_, slot in plan if not (slot / "run.json").exists()]
    seconds = config["ramp_secs"] + config["warmup_secs"] + config["measure_secs"] + 12
    print(f"{len(commits)} commits, {len(plan)} runs, {len(todo)} left: about {len(todo) * seconds / 60:.0f} min")
    if args.dry_run:
        for commit in commits:
            print(f"  {commit[:7]} {harness.describe(commit)}")
        return

    if todo:
        build(fixed, fixed_role, args.inventory)
        for commit in commits:
            build(commit, args.vary, args.inventory)
    records = {commit: [] for commit in commits}
    for number, (repetition, commit, slot) in enumerate(plan, 1):
        print(f"[{number}/{len(plan)}] {commit[:7]}", flush=True)
        server, client = (commit, fixed) if args.vary == "server" else (fixed, commit)
        records[commit].append(measure(server, client, config, slot, repetition, args.inventory))

    text = f"# {args.scenario}, {args.repetitions} runs per commit, {fixed_role} `{fixed[:7]}`\n\n"
    text += report(commits, records, METRICS[args.vary])
    path = out / f"report-{commits[0][:7]}-{commits[-1][:7]}.md"
    path.write_text(text)
    print("\n" + text)
    print("report:", path.relative_to(harness.ROOT))
    if any(r["problems"] for runs in records.values() for r in runs):
        sys.exit("some runs were invalid and are not in the report")


if __name__ == "__main__":
    main()
