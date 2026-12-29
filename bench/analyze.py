"""Turn the raw files of one run into a flat dict of metrics.

All raw values are cumulative counters, so every rate is the difference between
the two samples closest to the measurement window. A metric that a revision
does not export is reported as None, never as zero.
"""

import csv
import json
from pathlib import Path


def read_csv(path):
    """Rows as dicts of floats. A torn last line (killed process) is dropped."""
    rows = []
    with open(path) as f:
        reader = csv.reader(f)
        header = next(reader, None)
        for row in reader:
            if header and len(row) == len(header):
                values = dict(zip(header, map(float, row)))
                # Load generators before the millisecond column only have seconds.
                values.setdefault("timestamp_ms", values.get("timestamp", 0) * 1000)
                rows.append(values)
    return rows


def read_jsonl(path):
    rows = []
    if path.exists():
        for line in path.read_text().splitlines():
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                pass
    return rows


def clip(rows, key, start, end):
    """First and last sample inside [start, end], plus everything between."""
    inside = [r for r in rows if start <= r[key] <= end]
    return inside if len(inside) >= 2 else None


def ratio(a, b):
    return a / b if a is not None and b else None


def histogram_quantile(counts, bounds, q):
    """Upper bound of the bucket holding quantile q; inf for the overflow."""
    total = sum(counts)
    if not total:
        return None
    seen = 0
    for count, bound in zip(counts, bounds):
        seen += count
        if seen >= q * total:
            return bound
    return float("inf")


def histogram(deltas, prefix, unit):
    """Collect '<prefix>_le_<bound><unit>' and '<prefix>_gt' columns."""
    start = f"{prefix}_le_"
    names = [n for n in deltas if n.startswith(start)]
    bounds = [float(n[len(start) :].removesuffix(unit)) for n in names]
    counts = [deltas[n] for n in names]
    if names:
        bounds.append(float("inf"))
        counts.append(deltas.get(f"{prefix}_gt", 0))
    return counts, bounds


def system_metrics(rows, start, end):
    """CPU, memory and kernel drops for one sampled process group."""
    window = clip(rows, "timestamp_ms", start, end)
    if not window:
        return {}
    first, last = window[0], window[-1]
    seconds = (last["timestamp_ms"] - first["timestamp_ms"]) / 1000

    before = {t["tid"]: t for t in first["threads"]}
    cpu_by_thread = {}
    busiest = 0
    switches = 0
    for t in last["threads"]:
        b = before.get(t["tid"], {"user_s": 0, "system_s": 0, "ctx_switches": 0})
        used = t["user_s"] + t["system_s"] - b["user_s"] - b["system_s"]
        busiest = max(busiest, used / seconds)
        name = "main" if t["main"] else t["name"]
        cpu_by_thread[name] = cpu_by_thread.get(name, 0) + used / seconds
        switches += t["ctx_switches"] - b["ctx_switches"]
    busy = {
        cpu: ratio(
            last["cpus"][cpu]["busy_s"] - first["cpus"][cpu]["busy_s"],
            last["cpus"][cpu]["total_s"] - first["cpus"][cpu]["total_s"],
        )
        for cpu in last["cpus"]
    }
    udp = {k: last["udp"][k] - first["udp"].get(k, 0) for k in last["udp"]}
    nic = {"rx_dropped": 0, "tx_dropped": 0, "rx_missed_errors": 0}
    for name, counters in last["nics"].items():
        for key in nic:
            nic[key] += counters.get(key, 0) - first["nics"].get(name, counters).get(key, 0)
    return {
        "cpu_cores": sum(cpu_by_thread.values()),
        "cpu_by_thread": cpu_by_thread,
        "busiest_thread": busiest,
        "cpu_busy": busy,
        "rss_mb": max(r["rss_kb"] for r in window) / 1024,
        "ctx_switches_s": switches / seconds,
        "udp_rcvbuf_errors": udp.get("RcvbufErrors"),
        "udp_sndbuf_errors": udp.get("SndbufErrors"),
        "nic_drops": sum(nic.values()),
    }


def sum_deltas(files, key, start, end, group=None):
    """Sum of per-series counter increases, and the averages of gauges."""
    totals, means, minimums, seconds = {}, {}, {}, 0
    for path in files:
        rows = read_csv(path)
        series = {}
        for row in rows:
            series.setdefault(row.get(group) if group else 0, []).append(row)
        for samples in series.values():
            window = clip(samples, key, start, end)
            if not window:
                return None
            seconds = max(seconds, window[-1][key] - window[0][key])
            for name in window[0]:
                values = [r[name] for r in window]
                totals[name] = totals.get(name, 0) + values[-1] - values[0]
                means[name] = means.get(name, 0) + sum(values) / len(values)
                minimums[name] = minimums.get(name, 0) + min(values)
    return totals, means, minimums, seconds


def analyze(run_dir, config):
    run_dir = Path(run_dir)
    client_files = sorted(run_dir.glob("loadgen*-*_data.csv"))
    metrics, problems = {}, []

    starts = [rows[0]["timestamp_ms"] for f in client_files if (rows := read_csv(f))]
    if len(starts) < config["processes"]:
        return metrics, ["load generator produced no data"]
    start = max(starts) + (config["ramp_secs"] + config["warmup_secs"]) * 1000
    end = start + config["measure_secs"] * 1000

    client = sum_deltas(client_files, "timestamp_ms", start, end)
    server = sum_deltas([run_dir / "workers.csv"], "timestamp_ms", start, end, "worker")
    if not client or not server:
        return metrics, ["run ended before the measurement window"]

    c, c_mean, c_min, client_ms = client
    secs = client_ms / 1000
    s, _, _, server_ms = server
    server_secs = server_ms / 1000

    per_sec = lambda name: c[name] / secs if name in c else None
    metrics.update(
        {
            "window_secs": secs,
            "active_mean": c_mean["active"],
            "active_min": c_min["active"],
            "up_to_date": ratio(c_mean.get("synced"), c_mean["active"]),
            "connect_failures": c["failed"],
            "connections_dropped": c.get("dropped_total"),
            "connects_s": per_sec("connected_total"),
            "scheduled_s": per_sec("scheduled"),
            "tx_s": per_sec("tx_pixels"),
            "missed_s": per_sec("missed"),
            "enqueue_errors": c.get("enqueue_errors"),
            "fidelity": ratio(c.get("tx_pixels"), c.get("scheduled")),
            "rx_s": per_sec("rx_datagrams"),
            "rx_mbytes_s": ratio(per_sec("rx_bytes"), 1e6),
            # Only validating clients decode updates: scale to all of them.
            "updates_s": ratio(
                (per_sec("rx_updates") or 0) * c_mean["active"],
                c_mean.get("validated_active", c_mean["active"]),
            ),
        }
    )
    for q in (50, 90, 95, 99):
        for prefix, unit in (("latency", "ms"), ("lateness", "us")):
            counts, bounds = histogram(c, prefix, unit)
            metrics[f"{prefix}_p{q}_{unit}"] = histogram_quantile(counts, bounds, q / 100)

    client_system = [
        system_metrics(read_jsonl(f), start, end)
        for f in sorted(run_dir.glob("loadgen*_system.jsonl"))
    ]
    client_system = [m for m in client_system if m]
    server_system = system_metrics(read_jsonl(run_dir / "server_system.jsonl"), start, end)
    if client_system:
        for key in ("cpu_cores", "rss_mb", "ctx_switches_s", "udp_rcvbuf_errors", "nic_drops"):
            metrics[f"client_{key}"] = sum(m[key] or 0 for m in client_system)
        cpu = metrics["client_cpu_cores"]
        datagrams = metrics["rx_s"] + metrics["tx_s"]
        metrics["client_cpu_us_per_datagram"] = ratio(cpu * 1e6, datagrams)
        metrics["client_kb_per_conn"] = ratio(metrics["client_rss_mb"] * 1024, metrics["active_mean"])
        # The busiest thread is the ceiling: the work of a shard cannot move.
        metrics["client_busiest_thread"] = max(m["busiest_thread"] for m in client_system)
    if server_system:
        workers = {k: v for k, v in server_system["cpu_by_thread"].items() if k.startswith("worker")}
        metrics["server_worker_cpu_cores"] = sum(workers.values())
        metrics["server_busiest_worker"] = max(workers.values(), default=None)
        metrics["server_rss_mb"] = server_system["rss_mb"]
        metrics["server_udp_rcvbuf_errors"] = server_system["udp_rcvbuf_errors"]
        metrics["server_nic_drops"] = server_system["nic_drops"]
        busy = server_system["cpu_busy"].values()
        # Interrupts included, which no thread is charged for.
        metrics["server_machine_cpu_cores"] = sum(b or 0 for b in busy)
        # Everything the VM ran that is neither the server nor the clients.
        # Kernel network work outside process context is included.
        metrics["other_cpu_cores"] = (
            sum(b or 0 for b in busy)
            - server_system["cpu_cores"]
            - metrics.get("client_cpu_cores", 0)
        )

    for name, delta in s.items():
        if name not in ("timestamp_ms", "worker") and not name.endswith("_max"):
            metrics[f"server_{name}_s"] = delta / server_secs
    metrics["tx_delivery_ratio"] = ratio(metrics["server_pixels_received_s"], metrics["tx_s"])
    deltas_sent = s.get("dgram_enqueued")
    metrics["delivery_ratio"] = ratio(ratio(c["rx_datagrams"], secs), ratio(deltas_sent, server_secs))
    metrics["server_cpu_us_per_update"] = ratio(
        (metrics.get("server_worker_cpu_cores") or 0) * 1e6, metrics["updates_s"]
    )
    metrics["server_bytes_per_update"] = ratio(
        metrics.get("server_udp_tx_bytes_s"), metrics["updates_s"]
    )

    # A run that did not apply the intended load must not be compared.
    if metrics["active_mean"] < 0.99 * config["clients"]:
        problems.append(f"only {metrics['active_mean']:.0f} of {config['clients']} clients connected")
    if (metrics["fidelity"] or 1) < 0.99:
        problems.append(f"generator sent {metrics['fidelity']:.1%} of the scheduled load")
    if (metrics.get("client_busiest_thread") or 0) > 0.9:
        problems.append("a load generator thread is saturated")
    if (metrics.get("server_busiest_worker") or 0) > 0.95:
        problems.append("a server worker is saturated")
    for log in run_dir.glob("*.log"):
        text = log.read_text(errors="replace")
        # Old servers panic with EINTR when they are stopped, after the window.
        if text.count("panicked") > text.count('kind: Interrupted'):
            problems.append(f"panic in {log.name}")
    return metrics, problems
