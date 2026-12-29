#!/usr/bin/env python3
"""Sample Linux system metrics for one process tree, once per second.

Writes one JSON object per line with cumulative kernel counters; rates are
computed offline. Standard library only, so it runs in any container or host.

    python3 sampler.py --process server --out system.jsonl
"""

import argparse
import json
import os
import time

TICKS = os.sysconf("SC_CLK_TCK")


def read(path):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return ""


def pids_named(name):
    pids = [p for p in os.listdir("/proc") if p.isdigit()]
    return [p for p in pids if read(f"/proc/{p}/comm").strip() == name]


def thread_stats(pid):
    """CPU seconds and context switches per thread."""
    threads = []
    try:
        tids = os.listdir(f"/proc/{pid}/task")
    except OSError:
        return threads
    for tid in tids:
        base = f"/proc/{pid}/task/{tid}"
        stat = read(f"{base}/stat")
        if not stat:
            continue
        # The command name is in parentheses and may contain spaces.
        name = stat[stat.index("(") + 1 : stat.rindex(")")]
        fields = stat[stat.rindex(")") + 2 :].split()
        switches = [
            int(line.split()[1])
            for line in read(f"{base}/status").splitlines()
            if "ctxt_switches" in line
        ]
        threads.append(
            {
                "tid": int(tid),
                "main": tid == pid,
                "name": name,
                "user_s": int(fields[11]) / TICKS,
                "system_s": int(fields[12]) / TICKS,
                "ctx_switches": sum(switches),
            }
        )
    return threads


def rss_kb(pid):
    for line in read(f"/proc/{pid}/status").splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1])
    return 0


def cpu_times():
    """Per-CPU busy and total seconds for the whole machine, steal included."""
    cpus = {}
    for line in read("/proc/stat").splitlines():
        if line.startswith("cpu") and line[3].isdigit():
            name, *values = line.split()
            values = [int(v) / TICKS for v in values[:8]]
            idle = values[3] + values[4]
            cpus[name[3:]] = {
                "busy_s": sum(values) - idle,
                "total_s": sum(values),
                "kernel_s": values[2],
                "interrupts_s": values[5] + values[6],  # mostly network packets
            }
    return cpus


def udp_counters():
    rows = [r.split() for r in read("/proc/net/snmp").splitlines() if r.startswith("Udp:")]
    return dict(zip(rows[0][1:], map(int, rows[1][1:]))) if len(rows) == 2 else {}


def nic_counters():
    nics = {}
    for nic in sorted(os.listdir("/sys/class/net")):
        if nic == "lo" or not os.path.isdir(f"/sys/class/net/{nic}/statistics"):
            continue
        names = ["rx_bytes", "tx_bytes", "rx_packets", "tx_packets", "rx_dropped", "tx_dropped", "rx_missed_errors"]
        base = f"/sys/class/net/{nic}/statistics"
        nics[nic] = {n: int(read(f"{base}/{n}") or 0) for n in names}
    return nics


def memory():
    rows = (line.split() for line in read("/proc/meminfo").splitlines())
    return {r[0][:-1]: int(r[1]) for r in rows if r[0] in ("MemTotal:", "MemAvailable:", "AnonHugePages:")}


def softnet():
    rows = [r.split() for r in read("/proc/net/softnet_stat").splitlines()]
    return {
        "dropped": sum(int(r[1], 16) for r in rows),
        "time_squeeze": sum(int(r[2], 16) for r in rows),
    }


def sample(process):
    pids = pids_named(process)
    return {
        "timestamp_ms": int(time.time() * 1000),
        "processes": len(pids),
        "rss_kb": sum(rss_kb(p) for p in pids),
        "threads": [t for p in pids for t in thread_stats(p)],
        "cpus": cpu_times(),
        "udp": udp_counters(),
        "nics": nic_counters(),
        "softnet": softnet(),
        "memory_kb": memory(),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--process", required=True, help="exact process name")
    parser.add_argument("--out", required=True)
    parser.add_argument("--interval", type=float, default=1.0)
    args = parser.parse_args()
    with open(args.out, "w", buffering=1) as out:
        while True:
            out.write(json.dumps(sample(args.process), separators=(",", ":")) + "\n")
            time.sleep(args.interval)


if __name__ == "__main__":
    main()
