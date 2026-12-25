"""Build any revision and run it in the local Docker (OrbStack) stack.

One run is a (server revision, client revision, scenario) triple. Sources come
from `git archive`, so the working tree is never touched, and binaries are kept
in a Docker volume keyed by commit, so nothing compiles during a measurement.
"""

import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import analyze

ROOT = Path(__file__).resolve().parent.parent
COMPOSE = ["docker", "compose", "-f", str(ROOT / "docker" / "compose.bench.yml")]
IMAGE = "canvas-bench-builder"
ARTIFACTS = "canvas-bench-artifacts"
CACHE = "canvas-bench-cache"
SECCOMP = ROOT / "docker" / "seccomp-io-uring.json"
RESULTS = ROOT / "bench_results"
SOURCE_DIRS = ["server", "client", "protocol", "buffer_ring"]

# Same flags as ansible/roles/build.
RUSTFLAGS = "-C target-cpu=native"
SERVER_PROFILE = ["--config", 'profile.release.lto="fat"', "--config", "profile.release.codegen-units=1"]

DOCKERFILE = """\
FROM rust:1-bookworm
RUN apt-get update && apt-get install -y cmake clang pkg-config python3 && rm -rf /var/lib/apt/lists/*
"""


def sh(*args, check=True, env=None, stdin=None):
    result = subprocess.run(args, text=True, capture_output=True, env=env, input=stdin)
    if check and result.returncode:
        sys.exit(f"command failed: {' '.join(args)}\n{result.stdout}{result.stderr}")
    return result.stdout.strip()


def native_platform():
    arch = {"arm64": "arm64", "aarch64": "arm64", "x86_64": "amd64"}[platform.machine()]
    return f"linux/{arch}"


def resolve(revision):
    """Full commit id. WORKTREE means the uncommitted sources as they are now."""
    if revision == "WORKTREE":
        return snapshot_worktree()
    return sh("git", "-C", str(ROOT), "rev-parse", "--verify", f"{revision}^{{commit}}")


def snapshot_worktree():
    """Commit object for the current sources, new files included.

    Uses a throwaway index, so the real index, branch and files stay as they
    are. Dates are fixed so that identical sources give an identical id.
    """
    git = ["git", "-C", str(ROOT)]
    with tempfile.TemporaryDirectory() as tmp:
        env = {
            **os.environ,
            "GIT_INDEX_FILE": f"{tmp}/index",
            "GIT_AUTHOR_DATE": "2000-01-01T00:00:00Z",
            "GIT_COMMITTER_DATE": "2000-01-01T00:00:00Z",
        }
        sh(*git, "read-tree", "HEAD", env=env)
        sh(*git, "add", "-u", env=env)
        sh(*git, "add", *[d for d in SOURCE_DIRS if (ROOT / d).is_dir()], env=env)
        tree = sh(*git, "write-tree", env=env)
        return sh(*git, "commit-tree", tree, "-p", "HEAD", "-m", "uncommitted changes", env=env)


def describe(commit):
    return sh("git", "-C", str(ROOT), "log", "-1", "--format=%s", commit)


def ensure_image():
    if not sh("docker", "images", "-q", IMAGE):
        print("building the toolchain image (once)")
        sh("docker", "build", "--platform", native_platform(), "-t", IMAGE, "-", stdin=DOCKERFILE)


def build(commit, package):
    """Compile `server` or `client` at a commit unless it is already cached."""
    ensure_image()
    in_volume = ["docker", "run", "--rm", "-i", "-v", f"{ARTIFACTS}:/artifacts", "-v", f"{CACHE}:/cache"]
    binary = f"/artifacts/{commit}/{package}"
    if subprocess.run([*in_volume, IMAGE, "test", "-x", binary]).returncode == 0:
        return
    print(f"building {package} at {commit[:9]}")
    profile = " ".join(f"'{a}'" for a in SERVER_PROFILE) if package == "server" else ""
    script = f"""
        set -e
        mkdir -p /src /artifacts/{commit} && tar -xm -C /src && cd /src  # -m: fresh mtimes, or cargo may reuse another commit
        export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/target-{package} RUSTFLAGS='{RUSTFLAGS}'
        cargo build --release --locked -p {package} {profile} --bins --examples
        cp /cache/target-{package}/release/{package} {binary}.tmp
        for e in uring_probe; do
            f=/cache/target-{package}/release/examples/$e
            if [ {package} = server ] && [ -x $f ]; then cp $f /artifacts/{commit}/; fi
        done
        mv {binary}.tmp {binary}
    """
    archive = subprocess.run(
        ["git", "-C", str(ROOT), "archive", commit], check=True, capture_output=True
    ).stdout
    result = subprocess.run([*in_volume, IMAGE, "sh", "-c", script], input=archive, capture_output=True)
    if result.returncode:
        sys.exit(f"build of {package} at {commit[:9]} failed:\n{result.stderr.decode()[-3000:]}")


def load_config(scenario, profile="local", overrides=None):
    """Profile defaults, then the scenario's own values, then the command line."""
    data = json.loads((ROOT / "bench" / "scenarios.json").read_text())
    if scenario not in data["scenarios"]:
        sys.exit(f"unknown scenario {scenario}; choose from {', '.join(data['scenarios'])}")
    config = {**data["profiles"][profile], **data["scenarios"][scenario]}
    config.update({k: v for k, v in (overrides or {}).items() if v is not None})
    config.pop("comment", None)
    config["scenario"] = scenario
    config["churns"] = scenario in ("churn", "ramp")
    return config


def client_args(config, seed):
    """Options common to every load generator process."""
    clients = config["clients"]
    if clients % config["processes"]:
        sys.exit("clients must be divisible by processes")
    args = config["client_args"].format(
        cooldown_ms=config["cooldown_secs"] * 1000,
        burst_ms=(config["cooldown_secs"] + 1) * 1000,
    )
    # Painting starts with the ramp: the warmup absorbs the first phase.
    return (
        f"--clients {clients // config['processes']} --endpoints {config['endpoints']}"
        f" --max-conn-jitter {config['ramp_secs'] * 1000} --seed {seed}"
        f" {args} {config.get('extra_client_args', '')}"
    ).strip()


def server_args(config):
    return f"--cooldown-secs {config['cooldown_secs']} {config.get('extra_server_args', '')}".strip()


def environment():
    """Facts about the machine that a result depends on."""
    info = json.loads(sh("docker", "info", "--format", "{{json .}}"))
    others = [n for n in sh("docker", "ps", "--format", "{{.Names}}").splitlines() if "canvas" not in n]
    return {
        "docker_context": sh("docker", "context", "show"),
        "docker_host_os": info["OperatingSystem"],
        "kernel": info["KernelVersion"],
        "arch": info["Architecture"],
        "vm_cpus": info["NCPU"],
        "vm_memory_gb": round(info["MemTotal"] / 2**30, 1),
        "image": sh("docker", "images", "-q", "--no-trunc", IMAGE),
        "rustflags": RUSTFLAGS,
        "other_containers": others,
    }


def run_once(server, client, config, out_dir, seed=1):
    """One measurement on a fresh server. Returns the saved record."""
    out_dir = Path(out_dir).resolve()
    if out_dir.exists():
        shutil.rmtree(out_dir)  # an interrupted run of this same slot
    out_dir.mkdir(parents=True)
    env = {
        **os.environ,
        "BENCH_IMAGE": IMAGE,
        "BENCH_PLATFORM": native_platform(),
        "BENCH_DIR": str(ROOT / "bench"),
        "BIN_VOLUME": ARTIFACTS,
        "RUN_DIR": str(out_dir),
        "SECCOMP_PROFILE": str(SECCOMP),
        "SERVER_CPUS": config["server_cpus"],
        "CLIENT_CPUS": config["client_cpus"],
        "SERVER_COMMIT": server,
        "CLIENT_COMMIT": client,
        "WORKERS": str(config["server_workers"]),
        "PROCESSES": str(config["processes"]),
        "SERVER_ARGS": server_args(config),
        "CLIENT_ARGS": client_args(config, seed),
    }
    down = [*COMPOSE, "down", "--volumes", "--timeout", "3"]
    sh(*down, env=env)
    try:
        sh(*COMPOSE, "up", "-d", "server", "monitor", env=env)
        time.sleep(2)
        sh(*COMPOSE, "up", "-d", "--no-deps", "loadgen", env=env)
        time.sleep(config["ramp_secs"] + config["warmup_secs"] + config["measure_secs"] + 3)
        running = sh(*COMPOSE, "ps", "--services", "--status", "running", env=env).splitlines()
        sh(*COMPOSE, "stop", "--timeout", "3", "loadgen", env=env)
    finally:
        sh(*down, env=env, check=False)

    metrics, problems = analyze.analyze(out_dir, config)
    problems += [f"{s} exited early" for s in ("server", "loadgen") if s not in running]
    record = {
        "server": server,
        "client": client,
        "client_subject": describe(client),
        "server_subject": describe(server),
        "seed": seed,
        "config": config,
        "client_args": env["CLIENT_ARGS"],
        "server_args": env["SERVER_ARGS"],
        "environment": environment(),
        "problems": problems,
        "metrics": metrics,
    }
    # Written last: its presence marks the run as complete.
    (out_dir / "run.json").write_text(json.dumps(record, indent=2))
    return record


def preflight():
    """Check the environment by doing, not by reading version numbers."""
    if not SECCOMP.exists():
        sys.exit(f"missing {SECCOMP}")
    env = environment()
    for key, value in env.items():
        print(f"{key}: {value}", flush=True)
    if native_platform().split("/")[1] not in {"aarch64": "arm64", "x86_64": "amd64"}[env["arch"]]:
        sys.exit("the Docker VM does not run the native architecture")
    if env["other_containers"]:
        print("warning: other containers share this VM and add noise")
    head = resolve("HEAD")
    build(head, "server")
    probe = subprocess.run(
        ["docker", "run", "--rm", "--security-opt", f"seccomp={SECCOMP}", "-v", f"{ARTIFACTS}:/artifacts:ro",
         IMAGE, f"/artifacts/{head}/uring_probe"]
    )  # fmt: skip
    return probe.returncode == 0
