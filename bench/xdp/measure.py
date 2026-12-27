"""Watch the workers of the server for 15 seconds and print one line."""

import csv
import glob
import os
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


before = time.time(), cpu_seconds(), server("udp_tx_packets")
time.sleep(15)
seconds, cpu, packets = (b - a for a, b in zip(before, (time.time(), cpu_seconds(), server("udp_tx_packets"))))
print(
    f"{cpu / seconds:.3f} cores  {packets / seconds:,.0f} packets/s  {cpu / packets * 1e6:.2f} us per packet  "
    f"{server('connections')} players, {players('synced')} up to date  {server('rx_buffers_exhausted')} lost",
    flush=True,
)
