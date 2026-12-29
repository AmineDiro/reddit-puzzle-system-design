#!/usr/bin/env python3
"""Steps 2 to 6 of terraform/PLAN.md: check, limits, tunings, profile, final.

    python3 bench/plan.py --server root@1.2.3.4 --client root@1.2.3.5 --address 10.0.0.1

Name one or more steps to run only those. The limits are kept in limits.json, so
later steps can start on their own.
"""

import json
import sys

import harness
from remote import HEADER, machine_arguments, measure, prepare, ssh

HEAVY, CALM = 20, 300  # seconds between two paints of a player


def passes(metrics, problems):
    """PLAN.md, "When does a limit count?". A busy worker alone is fine."""
    problems = [p for p in problems if p != "a server worker is saturated"]
    return not problems and metrics["latency_p99_ms"] <= 200 and metrics["up_to_date"] >= 0.99


class Plan:
    def __init__(self, args):
        self.args = args
        self.commit = prepare(args)
        self.folder = harness.RESULTS / args.name
        self.folder.mkdir(parents=True, exist_ok=True)
        self.limits_file = self.folder / "limits.json"
        self.limits = json.loads(self.limits_file.read_text()) if self.limits_file.exists() else {}

    def measure(self, name, workers, clients, *rest, **options):
        number = len(list(self.folder.glob("*/")))
        return measure(self.args, self.commit, self.folder / f"{number:02}-{name}", workers, clients, *rest, **options)

    def limit(self, workers, cooldown):
        return self.limits[f"{workers} workers, {cooldown} s"]

    def check(self):
        a = self.args
        about = "uname -r; cat /proc/cmdline; lscpu; ip -br addr; "
        about += f"for n in $(sh canvas/src/bench/nics.sh {a.address}); do ethtool -i $n; ethtool $n; ethtool -l $n; done"
        for name, host in (("server", a.server), ("client", a.client)):
            (self.folder / f"{name}.txt").write_bytes(ssh(host, about, check=False))
        ssh(a.server, f"iperf3 -s -1 -D -B {a.address}")
        speed = json.loads(ssh(a.client, f"iperf3 -c {a.address} -P 4 -t 5 -J -R"))
        print(f"network, server to players: {speed['end']['sum_received']['bits_per_second'] / 1e9:.1f} Gbit/s")
        self.measure("check", 1, a.start, HEAVY)

    def find_limits(self):
        per_worker = {HEAVY: self.args.start, CALM: self.args.start}
        for workers in self.args.workers:
            for cooldown in (HEAVY, CALM):
                if cooldown == CALM and workers not in (self.args.workers[0], self.args.workers[-1]):
                    continue
                limit = self.find_limit(workers, cooldown, int(per_worker[cooldown] * workers * 0.9))
                if limit:
                    per_worker[cooldown] = limit // workers
                    self.limits[f"{workers} workers, {cooldown} s"] = limit
                    self.limits_file.write_text(json.dumps(self.limits, indent=1))
                print(f"--> limit of {workers} workers, one paint every {cooldown} s: {limit}\n", flush=True)

    def find_limit(self, workers, cooldown, clients):
        """Go up by 15% until it fails. If the first one fails, go down until it passes."""
        best = worst = None
        for _ in range(8):
            clients -= clients % self.args.processes
            if passes(*self.measure(f"w{workers}-{cooldown}s-{clients}", workers, clients, cooldown, tune=self.args.tune)):
                best, step = clients, 1.15
            else:
                worst, step = clients, 1 / 1.15
            if best and worst:
                break
            clients = int(clients * step)
        return best

    def tunings(self):
        workers = self.args.workers[-2] if len(self.args.workers) > 1 else self.args.workers[0]
        clients = int(self.limit(workers, HEAVY) * 0.9)
        for repeat in (1, 2):
            for tune in ("", "irq", "coalesce", "hugepages"):
                print(f"{tune or 'normal'}:")
                self.measure(f"tune-{tune or 'normal'}-{repeat}", workers, clients, HEAVY, tune=tune)

    def profile(self):
        for workers in (self.args.workers[0], self.args.workers[-1]):
            clients = int(self.limit(workers, HEAVY) * 0.9)
            self.measure(f"profile-w{workers}", workers, clients, HEAVY, tune=self.args.tune, profile=True)

    def final(self):
        workers = self.args.workers[-1]
        limit = self.limit(workers, HEAVY)
        for repeat in (1, 2, 3):
            self.measure(f"final-{repeat}", workers, limit, HEAVY, tune=self.args.tune)
        print(f"twice as many players, room for {limit // workers * workers}:")
        self.measure("refuse", workers, limit * 2, HEAVY, tune=self.args.tune,
                     server_args=f"--max-clients {limit // workers}")  # fmt: skip


def main():
    parser = machine_arguments(__doc__)
    parser.add_argument("steps", nargs="*", metavar="step")
    parser.add_argument("--name", default="real-machines", help="folder in bench_results/")
    parser.add_argument("--workers", type=int, nargs="+", default=[1, 2, 4, 11])
    parser.add_argument("--start", type=int, default=4000, help="players per worker to begin with")
    parser.add_argument("--tune", default="", help="the tunings that helped, for profile and final")
    args = parser.parse_args()

    names = ["check", "limits", "tunings", "profile", "final"]
    if set(args.steps) - set(names):
        sys.exit(f"steps are: {', '.join(names)}")
    plan = Plan(args)
    for name in args.steps or names:
        print(f"\n== {name}\n{HEADER}", flush=True)
        (plan.find_limits if name == "limits" else getattr(plan, name))()


if __name__ == "__main__":
    main()
