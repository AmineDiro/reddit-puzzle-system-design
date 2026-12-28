#!/usr/bin/env python3
"""Run the benchmark on real machines over SSH: one server, the others for the players.

    python3 bench/remote.py --server root@1.2.3.4 --client root@1.2.3.5 \\
        --address 10.0.0.1 --workers 1 --clients 4000 6000 8000

--client takes several machines, each plays the same number of players.
--address is the private address of the server. The first run copies the code of
HEAD and compiles it, which takes a few minutes. Results are in bench_results/.
"""

import argparse
import json
import subprocess
import sys
import time

import analyze
import harness

HOME = "canvas"  # folder on both machines
HUGE_PAGES = "GLIBC_TUNABLES=glibc.malloc.hugetlb=1:glibc.malloc.top_pad=67108864"  # see docker/Dockerfile
SSH = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10"]

# One CPU per core, those next to the network card first. Then their second threads,
# the one that shares a core with the master last.
PICK_CPUS = """
import os, subprocess, sys
nic = subprocess.run(["sh", "canvas/src/bench/nics.sh", sys.argv[1]], capture_output=True, text=True).stdout.split()
try: node = int(open(f"/sys/class/net/{nic[0]}/device/numa_node").read())
except (OSError, IndexError): node = 0
seen, cores, seconds = set(), [], []
for line in subprocess.run(["lscpu", "-p=CPU,CORE,SOCKET,NODE"], capture_output=True, text=True).stdout.splitlines():
    if line.startswith("#"): continue
    cpu, core, socket, home = (int(x or 0) for x in line.split(","))
    if cpu in os.sched_getaffinity(0) and (core, socket) not in seen:
        seen.add((core, socket)); cores.append((home != max(node, 0), cpu))
    elif cpu in os.sched_getaffinity(0):
        seconds.append(cpu)
print(",".join(str(cpu) for cpu in [cpu for _, cpu in sorted(cores)] + sorted(seconds)[1:] + sorted(seconds)[:1]))
"""


def ssh(host, command, stdin=None, check=True):
    result = subprocess.run([*SSH, host, command], input=stdin, capture_output=True)
    if check and result.returncode:
        sys.exit(f"{host}: {command[:80]} failed\n{result.stderr.decode()[-3000:]}")
    return result.stdout


def start(host, command):
    return subprocess.Popen([*SSH, host, command], stdin=subprocess.DEVNULL)


def build(host, package, commit):
    """Copy the sources of a commit and compile one program, if its code changed."""
    archive = subprocess.run(
        ["git", "-C", str(harness.ROOT), "archive", commit], check=True, capture_output=True
    ).stdout
    code = harness.git("log", "-1", "--format=%H", commit, "--", *harness.SOURCE_DIRS, "Cargo.toml", "Cargo.lock")
    # Frame pointers let perf show who called whom.
    flags = f"{harness.RUSTFLAGS} -C force-frame-pointers=yes"
    profile = " ".join(f"'{a}'" for a in harness.SERVER_PROFILE) if package == "server" else ""
    ssh(host, f"rm -rf {HOME}/src && mkdir -p {HOME}/src && tar -xm -C {HOME}/src", archive)
    print(f"{host}: compiling the {package}, if it is not there yet", flush=True)
    return start(host, f"""
        cd {HOME} && [ "$(cat {package}.commit 2>/dev/null)" = {code} ] && exit
        [ -f ~/.cargo/env ] && . ~/.cargo/env
        cd src && RUSTFLAGS='{flags}' CARGO_TARGET_DIR=../target \\
            cargo build --release --locked --quiet -p {package} {profile} &&
        cp ../target/release/{package} ../{package} && echo {code} > ../{package}.commit""")


def prepare(args):
    """Compile on all machines and compare their clocks. Returns the commit."""
    commit = harness.resolve(args.revision)
    builds = [build(args.server, "server", commit), *(build(c, "client", commit) for c in args.client)]
    if any([b.wait() for b in builds]):
        sys.exit("compiling failed")
    # The server's samples are matched with the time of the load generator.
    clocks = [float(ssh(h, "date +%s.%N")) - time.time() for h in (args.server, *args.client)]
    if max(clocks) - min(clocks) > 0.5:
        sys.exit(f"the clocks of the machines differ by {max(clocks) - min(clocks):.1f} s")
    return commit


def run(args, config, out, tune="", profile=False):
    """One measurement. Every program stops by itself, even if we lose the connection."""
    before = config["ramp_secs"] + config["warmup_secs"]
    seconds = before + config["measure_secs"] + (25 if profile else 3)
    for host in (args.server, *args.client):  # left over from a run that was interrupted
        ssh(host, "pkill -x server; pkill -x client; pkill -f sampler.py", check=False)
    results = f"rm -rf ~/{HOME}/results && mkdir -p ~/{HOME}/results && cd ~/{HOME}/results"
    cpus = ssh(args.server, f"python3 - {args.address}", PICK_CPUS.encode()).decode().strip().split(",")
    count = config["server_workers"] + 1
    if len(cpus) < count:
        sys.exit(f"the server has too few cores for {config['server_workers']} workers and the master")
    config["server_cpus"], config["tune"] = ",".join(cpus[:count]), tune
    # Interrupts may use every CPU without a worker, also the second threads of busy cores.
    total = int(ssh(args.server, "nproc --all"))
    free = [str(cpu) for cpu in range(total) if str(cpu) not in cpus[:count]]
    ssh(args.server, f"sh {HOME}/src/bench/tune.sh {args.address} {','.join(free)} {tune}")

    # With AF_XDP the card restarts first.
    extra = 25 if args.interface else 3
    interface = f"--interface {args.interface}" if args.interface else ""
    server = start(args.server, f"""{results}
        timeout {seconds + extra} python3 ../src/bench/sampler.py --process server --out server_system.jsonl &
        {HUGE_PAGES} timeout {seconds + extra} taskset -c {config['server_cpus']} ../server --workers {config['server_workers']} \\
            --stats-dir . {interface} {harness.server_args(config)} > server.log 2>&1""")
    time.sleep(3)
    if args.interface:
        other = ssh(args.client[0], f"ip -o route get {args.address}").decode().split(" src ")[1].split()[0]
        ssh(args.server, f"cd {HOME}/results && bash ../src/bench/xdp/ready.sh {args.interface} {other}")
    clients = [
        start(host, f"""{results}
        timeout {seconds} sh ../src/bench/loadgen.sh ../client {args.address}:4433 . {args.processes} \\
            loadgen{number} "{harness.client_args(config, 1)}" """)
        for number, host in enumerate(args.client, 1)
    ]
    perf = start(args.server, f"""sleep {before}; cd ~/{HOME}/results
        sh ../src/bench/profile.sh {config['measure_secs'] - 2} {'all' if profile else ''} 2> perf.err""")
    problems = []
    if any([c.wait() != 124 for c in clients]):  # 124: it ran until its time was over
        problems.append("a load generator exited early")
    if server.wait() != 124:
        problems.append("the server exited early")
    perf.wait()
    for host in (args.server, *args.client):
        files = ssh(host, f"tar -c -C {HOME}/results --exclude=*.key --exclude=*.crt .")
        subprocess.run(["tar", "-x", "-C", str(out)], input=files, check=True)
    metrics, found = analyze.analyze(out, config)
    metrics.pop("other_cpu_cores", None)  # assumes that both run on one machine
    return metrics, problems + found


HEADER = "workers  players  connected  p50 ms  p99 ms  busiest worker  machine cpu  busiest generator  lost  problems"


def measure(args, commit, out, workers, clients, cooldown=20, tune="", profile=False, server_args=""):
    """Run once, save run.json and print one line. Returns the metrics and the problems."""
    processes = args.processes * len(args.client)
    clients -= clients % processes
    config = harness.load_config("realistic", "local", {
        "clients": clients, "processes": processes, "endpoints": 256,
        "server_workers": workers, "cooldown_secs": cooldown,
        "ramp_secs": max(5, clients // (2500 * len(args.client))), "warmup_secs": 10, "measure_secs": args.measure_secs,
        "extra_server_args": server_args, "extra_client_args": args.client_args,
    })  # fmt: skip
    out.mkdir(parents=True)
    metrics, problems = run(args, config, out, tune, profile)
    (out / "run.json").write_text(
        json.dumps({"commit": commit, "config": config, "problems": problems, "metrics": metrics}, indent=1)
    )
    m = lambda name, digits=0: f"{metrics[name]:.{digits}f}" if metrics.get(name) is not None else "-"
    lost = sum(metrics.get(f"{side}_{name}") or 0 for side in ("server", "client") for name in ("udp_rcvbuf_errors", "nic_drops"))
    print(f"{workers:7}  {clients:7}  {m('active_mean'):>9}  {m('latency_p50_ms'):>6}  {m('latency_p99_ms'):>6}"
          f"  {m('server_busiest_worker', 2):>14}  {m('server_machine_cpu_cores', 2):>11}"
          f"  {m('client_busiest_thread', 2):>17}  {lost:4.0f}  {'; '.join(problems)}", flush=True)  # fmt: skip
    return metrics, problems


def machine_arguments(description):
    parser = argparse.ArgumentParser(description=description, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server", required=True, help="for example root@1.2.3.4")
    parser.add_argument("--client", nargs="+", required=True, help="one or more machines")
    parser.add_argument("--address", required=True, help="private address of the server")
    parser.add_argument("--processes", type=int, default=8, help="load generators on each client machine, one core each")
    parser.add_argument("--measure-secs", type=int, default=15)
    parser.add_argument("--client-args", default="", help='for example "--delay-ms 20 50" for distant players')
    parser.add_argument("--interface", default="", help="network card of an AF_XDP server, for example eno1")
    parser.add_argument("--revision", default="HEAD")
    return parser


def main():
    parser = machine_arguments(__doc__)
    parser.add_argument("--clients", type=int, nargs="+", required=True, help="one run for each number")
    parser.add_argument("--workers", type=int, nargs="+", default=[2], help="one series for each number")
    parser.add_argument("--cooldown-secs", type=int, default=20, help="time between two paints of a player")
    parser.add_argument("--server-args", default="", help='for example "--max-clients 5000"')
    parser.add_argument("--tune", default="", help='"irq", "coalesce", "hugepages" or several, see tune.sh')
    parser.add_argument("--profile", action="store_true", help="also record what profile.sh lists")
    args = parser.parse_args()

    commit = prepare(args)
    folder = harness.RESULTS / time.strftime("remote-%Y%m%d-%H%M%S")
    print(f"\n{folder}\n\n{HEADER}")
    for workers in args.workers:
        for clients in args.clients:
            measure(args, commit, folder / f"w{workers}-c{clients}", workers, clients,
                    args.cooldown_secs, args.tune, args.profile, args.server_args)  # fmt: skip


if __name__ == "__main__":
    main()
