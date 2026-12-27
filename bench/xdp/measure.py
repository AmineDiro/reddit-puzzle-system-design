"""Watch the workers of the server for 15 seconds and print one line."""

import csv
import glob
import os
import statistics
import subprocess
import time

PID = subprocess.check_output(["pidof", "server"], text=True).split()[0]


def cpu_seconds():
    """Of all workers. The scheduler counts in nanoseconds, /proc/PID/stat only in ticks."""
    total = 0
    for task in glob.glob(f"/proc/{PID}/task/*"):
        if open(f"{task}/comm").read().startswith("worker"):
            total += int(open(f"{task}/schedstat").read().split()[0]) / 1e9
    return total


def newest(path, key):
    """The last complete row for each value of `key`."""
    rows = {}
    for row in csv.DictReader(open(path)):
        if None not in row.values():
            rows[row.get(key)] = row
    return rows.values()


def server(name):
    return sum(int(row[name]) for row in newest(glob.glob("stats/*.csv")[0], "worker"))


def players(name):
    return sum(int(row[name]) for path in glob.glob("g*_data.csv") for row in newest(path, "none"))


def sent():
    """Packets the server has sent through the cable."""
    line = next(l for l in open("/proc/net/dev") if "eth0:" in l)
    return int(line.split(":")[1].split()[9])


def busiest(seconds, window=0.005):
    """The highest speed within 5 ms, in packets/s. The median of all 100 ms."""
    samples, end = [(time.time(), sent())], time.time() + seconds
    while time.time() < end:
        time.sleep(window)
        samples.append((time.time(), sent()))
    speeds = [((t1 - samples[0][0]) // 0.1, (b - a) / (t1 - t0)) for (t0, a), (t1, b) in zip(samples, samples[1:])]
    best = {}
    for tenth, speed in speeds:
        best[tenth] = max(speed, best.get(tenth, 0))
    return statistics.median(best.values())


def visible(share):
    """Within how many milliseconds this share of the paints was visible. An upper bound."""
    names = [n for n in csv.DictReader(open("g1_data.csv")).fieldnames if n.startswith("latency_")]
    counts = [players(n) for n in names]
    seen = 0
    for name, count in zip(names, counts):
        seen += count
        if seen >= share * sum(counts):
            return name.split("_")[-1]


before = time.time(), cpu_seconds(), server("udp_tx_packets")
peak = busiest(15)
seconds, cpu, packets = (b - a for a, b in zip(before, (time.time(), cpu_seconds(), server("udp_tx_packets"))))
print(
    f"{cpu / seconds:.3f} cores  {packets / seconds:,.0f} packets/s  {cpu / packets * 1e6:.2f} us per packet  "
    f"{peak:,.0f} packets/s at the busiest  "
    f"{server('connections')} players, {players('synced')} up to date  {server('rx_buffers_exhausted')} lost  "
    f"paints visible: 50% {visible(0.5)}, 99% {visible(0.99)}",
    flush=True,
)
