#!/usr/bin/env python3
"""Run the benchmark on two real machines over SSH: one server, one for the players.

    python3 bench/remote.py --server root@1.2.3.4 --client root@1.2.3.5 \\
        --address 10.0.0.1 --workers 1 --clients 4000 6000 8000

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
SSH = ["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10"]

# One CPU per core, those next to the network card first: `count` for the server.
PICK_CPUS = """
import os, subprocess, sys
nic = subprocess.run(["ip", "-o", "addr"], capture_output=True, text=True).stdout
nic = next((l.split()[1].split("@")[0].split(".")[0] for l in nic.splitlines() if f" {sys.argv[1]}/" in l), "")
try: node = int(open(f"/sys/class/net/{nic}/device/numa_node").read())
except OSError: node = 0
seen, cores = set(), []
for line in subprocess.run(["lscpu", "-p=CPU,CORE,SOCKET,NODE"], capture_output=True, text=True).stdout.splitlines():
    if line.startswith("#"): continue
    cpu, core, socket, home = (int(x or 0) for x in line.split(","))
    if cpu in os.sched_getaffinity(0) and (core, socket) not in seen:
        seen.add((core, socket)); cores.append((home != max(node, 0), cpu))
print(",".join(str(cpu) for _, cpu in sorted(cores)[:int(sys.argv[2])]))
"""


def ssh(host, command, stdin=None, check=True):
    result = subprocess.run([*SSH, host, command], input=stdin, capture_output=True)
    if check and result.returncode:
        sys.exit(f"{host}: {command[:80]} failed\n{result.stderr.decode()[-3000:]}")
    return result.stdout


def start(host, command):
    return subprocess.Popen([*SSH, host, command], stdin=subprocess.DEVNULL)


def build(host, package, commit):
    """Copy the sources of a commit and compile one program, unless it is there."""
    archive = subprocess.run(
        ["git", "-C", str(harness.ROOT), "archive", commit], check=True, capture_output=True
    ).stdout
    # Frame pointers let perf show who called whom.
    flags = f"{harness.RUSTFLAGS} -C force-frame-pointers=yes"
    profile = " ".join(f"'{a}'" for a in harness.SERVER_PROFILE) if package == "server" else ""
    ssh(host, f"rm -rf {HOME}/src && mkdir -p {HOME}/src && tar -xm -C {HOME}/src", archive)
    print(f"{host}: compiling the {package}, if it is not there yet", flush=True)
    return start(host, f"""
        cd {HOME} && [ "$(cat {package}.commit 2>/dev/null)" = {commit} ] && exit
        [ -f ~/.cargo/env ] && . ~/.cargo/env
        cd src && RUSTFLAGS='{flags}' CARGO_TARGET_DIR=../target \\
            cargo build --release --locked --quiet -p {package} {profile} &&
        cp ../target/release/{package} ../{package} && echo {commit} > ../{package}.commit""")


def run(args, config, out):
    """One measurement. Every program stops by itself, even if we lose the connection."""
    before = config["ramp_secs"] + config["warmup_secs"]
    seconds = before + config["measure_secs"] + (9 if args.profile else 3)
    for host in (args.server, args.client):  # left over from a run that was interrupted
        ssh(host, "pkill -x server; pkill -x client; pkill -f sampler.py", check=False)
    results = f"rm -rf ~/{HOME}/results && mkdir -p ~/{HOME}/results && cd ~/{HOME}/results"
    cpus = ssh(args.server, f"python3 - {args.address} {config['server_workers'] + 1}", PICK_CPUS.encode())
    config["server_cpus"] = cpus.decode().strip()
    if len(config["server_cpus"].split(",")) <= config["server_workers"]:
        sys.exit(f"the server has too few cores for {config['server_workers']} workers and the master")

    server = start(args.server, f"""{results}
        timeout {seconds + 3} python3 ../src/bench/sampler.py --process server --out server_system.jsonl &
        timeout {seconds + 3} taskset -c {config['server_cpus']} ../server --workers {config['server_workers']} \\
            --stats-dir . {harness.server_args(config)} > server.log 2>&1""")
    time.sleep(3)
    client = start(args.client, f"""{results}
        timeout {seconds} sh ../src/bench/loadgen.sh ../client {args.address}:4433 . {config['processes']} \\
            loadgen "{harness.client_args(config, 1)}" """)
    # Count cache misses and wrong branch guesses of the workers only.
    perf = start(args.server, f"""sleep {before}; cd ~/{HOME}/results
        threads=$(ps -T -o tid=,comm= -p $(pgrep -x server) | awk '/worker/ {{print $1}}' | paste -sd,)
        perf stat -o perf.txt -t $threads -e cycles,instructions,cache-references,cache-misses,branches,branch-misses \\
            sleep {config['measure_secs'] - 2} 2> perf.err
        {f'''perf record -q -F 997 -g -t $threads -o ../perf.data sleep 5 2>> perf.err
        perf script -i ../perf.data 2>> perf.err | gzip > perf.script.gz''' if args.profile else ''}""")
    problems = []
    if client.wait() != 124:  # 124: it ran until its time was over
        problems.append("the load generator exited early")
    if server.wait() != 124:
        problems.append("the server exited early")
    perf.wait()
    for host in (args.server, args.client):
        files = ssh(host, f"tar -c -C {HOME}/results --exclude=*.key --exclude=*.crt .")
        subprocess.run(["tar", "-x", "-C", str(out)], input=files, check=True)
    metrics, found = analyze.analyze(out, config)
    metrics.pop("other_cpu_cores", None)  # assumes that both run on one machine
    return metrics, problems + found


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server", required=True, help="for example root@1.2.3.4")
    parser.add_argument("--client", required=True)
    parser.add_argument("--address", required=True, help="private address of the server")
    parser.add_argument("--clients", type=int, nargs="+", required=True, help="one run for each number")
    parser.add_argument("--workers", type=int, nargs="+", default=[2], help="one series for each number")
    parser.add_argument("--processes", type=int, default=8, help="load generators, one core each")
    parser.add_argument("--cooldown-secs", type=int, default=20, help="time between two paints of a player")
    parser.add_argument("--measure-secs", type=int, default=15)
    parser.add_argument("--server-args", default="", help='for example "--max-clients 5000"')
    parser.add_argument("--profile", action="store_true", help="also record a flamegraph, after the counters")
    parser.add_argument("--revision", default="HEAD")
    args = parser.parse_args()

    commit = harness.resolve(args.revision)
    builds = [build(args.server, "server", commit), build(args.client, "client", commit)]
    if any([b.wait() for b in builds]):
        sys.exit("compiling failed")
    # The server's samples are matched with the time of the load generator.
    clocks = [float(ssh(h, "date +%s.%N")) - time.time() for h in (args.server, args.client)]
    if abs(clocks[0] - clocks[1]) > 0.5:
        sys.exit(f"the clocks of the machines differ by {abs(clocks[0] - clocks[1]):.1f} s")

    folder = harness.RESULTS / time.strftime("remote-%Y%m%d-%H%M%S")
    print(f"\n{folder}\n\nworkers  players  connected  p50 ms  p99 ms  busiest worker  busiest generator  lost  problems")
    for workers in args.workers:
        for clients in args.clients:
            clients -= clients % args.processes
            config = harness.load_config("realistic", "local", {
                "clients": clients, "processes": args.processes, "endpoints": 256,
                "server_workers": workers, "cooldown_secs": args.cooldown_secs,
                "ramp_secs": max(5, clients // 2500), "warmup_secs": 10, "measure_secs": args.measure_secs,
                "extra_server_args": args.server_args,
            })  # fmt: skip
            out = folder / f"w{workers}-c{clients}"
            out.mkdir(parents=True)
            metrics, problems = run(args, config, out)
            (out / "run.json").write_text(
                json.dumps({"commit": commit, "config": config, "problems": problems, "metrics": metrics}, indent=1)
            )
            m = lambda name, digits=0: f"{metrics[name]:.{digits}f}" if metrics.get(name) is not None else "-"
            lost = (metrics.get("client_udp_rcvbuf_errors") or 0) + (metrics.get("server_udp_rcvbuf_errors") or 0)
            print(f"{workers:7}  {clients:7}  {m('active_mean'):>9}  {m('latency_p50_ms'):>6}  {m('latency_p99_ms'):>6}"
                  f"  {m('server_busiest_worker', 2):>14}  {m('client_busiest_thread', 2):>17}  {lost:4}"
                  f"  {'; '.join(problems)}", flush=True)  # fmt: skip


if __name__ == "__main__":
    main()
