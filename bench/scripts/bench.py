#!/usr/bin/env python3
"""Cell vs Docker benchmark harness.

Subcommands: docker-image, provenance, b1, b2, b3, b4, b5, report, all.
Raw results go to bench/results/raw/<run>/<bench>.jsonl; `report` writes RESULTS.md.
All addresses and sizes can be overridden with environment variables (see CONFIG below).
Load is generated on the same host, pinned to LOAD_CPUS; the cell/container is pinned to APP_CPUS.
"""
import argparse
import json
import os
import re
import socket
import statistics
import subprocess as sp
import sys
import time
from pathlib import Path
from urllib.parse import urlsplit

BENCH = Path(__file__).resolve().parent.parent
REPO = BENCH.parent
E = os.environ.get

# ---- CONFIG -------------------------------------------------------------------------------
HOST_IF = E("HOST_IF", "eth0")
CELL_V4, CELL_V6 = E("CELL_V4", "192.0.2.10"), E("CELL_V6", "fd42:ce11::10")
DOCKER_V4, DOCKER_V6 = E("DOCKER_V4", "192.0.2.11"), E("DOCKER_V6", "fd42:ce11::11")
SUBNET4, GW4, SUBNET6 = E("SUBNET4", "192.0.2.0/24"), E("GW4", "192.0.2.1"), E("SUBNET6", "fd42:ce11::/64")
V6_PREFIX = SUBNET6.split("::/")[0]
SHIM_V4, SHIM_V6 = E("SHIM_V4", "192.0.2.12"), E("SHIM_V6", f"{V6_PREFIX}::fffe")
APP_CPUS, LOAD_CPUS = E("APP_CPUS", "0-1"), E("LOAD_CPUS", "2-3")
DURATION, WARMUP, REPS = int(E("DURATION", "60")), int(E("WARMUP", "30")), int(E("REPS", "5"))
THREADS, CONNS = int(E("THREADS", "2")), int(E("CONNS", "256"))
B1_RUNS, B3_N, B5_IDLE = int(E("B1_RUNS", "20")), int(E("B3_N", "10")), int(E("B5_IDLE", "300"))
CELLS_YAML = BENCH / "cells.yaml"
DIMG = "nginx-node:bench"
SCENARIOS = ["C", "C-nofw", "D-bridge", "D-ipvlan"]
DOCKER_ARGS = [
    "--init", "--cpus", "2", "--cpuset-cpus", APP_CPUS, "--memory", "512m", "--memory-swap", "512m",
    "--pids-limit", "512", "--ulimit", "nofile=1048576:1048576",
    "-v", f"{BENCH}/app:/app:ro", "-v", f"{BENCH}/nginx.conf:/etc/nginx/nginx.conf:ro",
]
VERIFY_PKGS = ["glibc", "openssl-libs", "pcre2", "zlib", "libuv"]
# ------------------------------------------------------------------------------------------

RES = None


def log(msg):
    print(f"[{time.strftime('%H:%M:%S')}] {msg}", file=sys.stderr, flush=True)


def sh(cmd, check=True):
    r = sp.run(cmd, shell=isinstance(cmd, str), text=True, stdout=sp.PIPE, stderr=sp.STDOUT)
    if check and r.returncode != 0:
        raise RuntimeError(f"command failed ({r.returncode}): {cmd}\n{r.stdout}")
    return r.stdout


def emit(rec):
    rec.setdefault("ts", time.strftime("%Y-%m-%dT%H:%M:%S"))
    with open(RES / f"{rec['bench']}.jsonl", "a") as f:
        f.write(json.dumps(rec) + "\n")


def host_v4():
    out = sh(["ip", "-4", "-br", "addr", "show", HOST_IF])
    return out.split()[2].split("/")[0]


def host_mac():
    return Path(f"/sys/class/net/{HOST_IF}/address").read_text().strip()


# ---- runtime control ---------------------------------------------------------------------

def docker_off():
    sh("systemctl stop docker docker.socket containerd", check=False)


def docker_on():
    sh("systemctl start containerd docker")
    for _ in range(300):
        if sp.run(["docker", "info"], stdout=sp.DEVNULL, stderr=sp.DEVNULL).returncode == 0:
            return
        time.sleep(0.1)
    raise RuntimeError("docker did not start")


def docker_running():
    return sp.run(["systemctl", "is-active", "--quiet", "docker"]).returncode == 0


def docker_rm_all():
    if docker_running():
        ids = sh("docker ps -aq", check=False).split()
        if ids:
            sh(["docker", "rm", "-f", *ids], check=False)


def cell_names():
    lines = sh("cell ps", check=False).splitlines()[1:]
    return [l.split()[0] for l in lines if l.strip()]


def cells_down():
    names = cell_names()
    if names:
        sh(["cell", "down", *names], check=False)


def docker_network(kind):
    """kind: 'v46' (bench-ipvlan, IPv4+IPv6) or 'v6' (bench-v6, IPv6 only). Only one exists at a time."""
    want, other = ("bench-ipvlan", "bench-v6") if kind == "v46" else ("bench-v6", "bench-ipvlan")
    sh(["docker", "network", "rm", other], check=False)
    if sp.run(["docker", "network", "inspect", want], stdout=sp.DEVNULL, stderr=sp.DEVNULL).returncode == 0:
        return
    base = ["docker", "network", "create", "-d", "ipvlan", "-o", f"parent={HOST_IF}", "-o", "ipvlan_mode=l2"]
    if kind == "v46":
        # --ip-range keeps Docker from ever handing out other LAN addresses.
        sh(base + ["--subnet", SUBNET4, "--gateway", GW4, "--ip-range", f"{DOCKER_V4}/32",
                   "--ipv6", "--subnet", SUBNET6, "--ip-range", f"{V6_PREFIX}::200/120", want])
    else:
        sh(base + ["--ipv4=false", "--ipv6", "--subnet", SUBNET6, "--ip-range", f"{V6_PREFIX}::200/120", want])


def shim_up(extra=()):
    """Host-side ipvlan so the host can reach cells/containers on the same parent.
    Static neighbour entries (all ipvlan slaves share the parent MAC) avoid ARP/NDP delays."""
    if sp.run(["ip", "link", "show", "cellshim"], stdout=sp.DEVNULL, stderr=sp.DEVNULL).returncode != 0:
        sh(["ip", "link", "add", "cellshim", "link", HOST_IF, "type", "ipvlan", "mode", "l2"])
    sh(["ip", "addr", "replace", f"{SHIM_V4}/32", "dev", "cellshim"])
    sh(["ip", "addr", "replace", f"{SHIM_V6}/128", "dev", "cellshim", "nodad"])
    sh(["ip", "link", "set", "cellshim", "up"])
    mac = host_mac()
    for a in [CELL_V4, DOCKER_V4, CELL_V6, DOCKER_V6, *extra]:
        fam = "-6" if ":" in a else "-4"
        plen = 128 if ":" in a else 32
        sh(["ip", fam, "route", "replace", f"{a}/{plen}", "dev", "cellshim"])
        sh(["ip", fam, "neigh", "replace", a, "lladdr", mac, "dev", "cellshim", "nud", "permanent"])


def shim_down():
    sh(["ip", "link", "del", "cellshim"], check=False)


def pin_cell(name):
    for d in ["/sys/fs/cgroup", "/sys/fs/cgroup/cell"]:
        ctl = Path(d) / "cgroup.subtree_control"
        if "cpuset" not in ctl.read_text():
            ctl.write_text("+cpuset")
    Path(f"/sys/fs/cgroup/cell/{name}/cpuset.cpus").write_text(APP_CPUS)


def prepare(sc):
    """Fairness rule 1: only one runtime is active per measurement."""
    if sc.startswith("C"):
        docker_rm_all()
        docker_off()
    else:
        cells_down()
        docker_on()
        docker_rm_all()
        if sc == "D-ipvlan":
            docker_network("v46")


def start_cmd(sc, name="web1"):
    if sc == "C":
        return ["cell", "up", "--timing", "-f", str(CELLS_YAML), name]
    if sc == "C-nofw":
        return ["cell", "up", "--timing", "--no-firewall", "-f", str(CELLS_YAML), name]
    if sc == "D-bridge":
        return ["docker", "run", "-d", "--name", name, *DOCKER_ARGS, "-p", "80:80", DIMG]
    if sc == "D-ipvlan":
        return ["docker", "run", "-d", "--name", name, *DOCKER_ARGS, "--network", "bench-ipvlan",
                "--ip", DOCKER_V4, "--ip6", DOCKER_V6, DIMG]
    raise ValueError(sc)


def stop(sc, name="web1"):
    if sc.startswith("C"):
        sh(["cell", "down", name], check=False)
    else:
        sh(["docker", "rm", "-f", name], check=False)


def urls(sc):
    if sc.startswith("C"):
        v4, v6 = CELL_V4, CELL_V6
    elif sc == "D-ipvlan":
        v4, v6 = DOCKER_V4, DOCKER_V6
    else:
        v4, v6 = host_v4(), None  # D-bridge: published port on the host address (DNAT); no IPv6 on this LAN
    return {
        "static_v4": f"http://{v4}/index.html",
        "node_v4": f"http://{v4}/node",
        "node_v6": f"http://[{v6}]/node" if v6 else None,
    }


def b1_url(sc):
    # B1: Cell and D-ipvlan over IPv6 through cellshim, D-bridge through 127.0.0.1.
    return "http://127.0.0.1/node" if sc == "D-bridge" else urls(sc)["node_v6"]


def http_ok(url, connect_timeout=0.005):
    u = urlsplit(url)
    host, port = u.hostname, u.port or 80
    fam = socket.AF_INET6 if ":" in host else socket.AF_INET
    try:
        with socket.socket(fam, socket.SOCK_STREAM) as s:
            s.settimeout(connect_timeout)
            s.connect((host, port))
            s.settimeout(2)
            s.sendall(f"GET {u.path or '/'} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n".encode())
            return s.recv(64).split(b"\r\n", 1)[0].split(b" ")[1:2] == [b"200"]
    except OSError:
        return False


def wait_200(url, timeout=60.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if http_ok(url):
            return time.monotonic()
        time.sleep(0.001)
    raise RuntimeError(f"{url} did not return 200 within {timeout}s")


def start_and_wait(sc, name="web1"):
    p = sp.run(start_cmd(sc, name), text=True, stdout=sp.PIPE, stderr=sp.STDOUT)
    if p.returncode != 0:
        raise RuntimeError(f"start {sc} failed: {p.stdout}")
    if sc.startswith("C"):
        pin_cell(name)
    for u in [x for x in urls(sc).values() if x]:
        wait_200(u)
    return p.stdout


# ---- docker image + provenance ------------------------------------------------------------

def rpm_q(pkgs, docker=False):
    fmt = "%{NAME} %{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}\\n"
    cmd = ["rpm", "-q", "--qf", fmt, *pkgs]
    if docker:
        cmd = ["docker", "run", "--rm", "--entrypoint", "rpm", DIMG, "-q", "--qf", fmt, *pkgs]
    out = sp.run(cmd, text=True, stdout=sp.PIPE, stderr=sp.STDOUT).stdout
    res = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0] in pkgs:
            res[parts[0]] = parts[1]
    return res


def cmd_docker_image(args):
    pkgfile = Path("/var/lib/cell/build/nginx-node/out/packages.txt")
    if not pkgfile.exists():
        sys.exit(f"{pkgfile} missing: build the Cell image first (cell-build.sh build bench/Cellfile)")
    pkgs = [l for l in pkgfile.read_text().split() if l]
    docker_on()
    log(f"building {DIMG} with {len(pkgs)} packages")
    sh(["docker", "build", "-q", "--build-arg", "PKGS=" + " ".join(pkgs), "-t", DIMG, str(BENCH)])
    host = rpm_q(VERIFY_PKGS)
    dock = rpm_q(VERIFY_PKGS + ["nginx", "nodejs"], docker=True)
    cell = {}
    for nevra in pkgs:
        m = re.match(r"^(nginx|nodejs)-(\d+:)?(\d.+)$", nevra)
        if m:
            cell[m.group(1)] = (m.group(2) or "0:") + m.group(3)
    rows, bad = [], []
    for p in VERIFY_PKGS + ["nginx", "nodejs"]:
        c = cell.get(p) if p in ("nginx", "nodejs") else host.get(p)
        d = dock.get(p)
        if p in VERIFY_PKGS and (c is None or d is None):
            same = None  # library not present on one side (e.g. libuv: node bundles its own), not used
        else:
            same = c == d
        rows.append({"package": p, "cell": c, "docker": d, "match": same})
        if same is False:
            bad.append(p)
    report = {"verified": not bad, "packages": rows}
    (BENCH / "results").mkdir(exist_ok=True)
    (BENCH / "results" / "versions.json").write_text(json.dumps(report, indent=2) + "\n")
    for r in rows:
        log(f"  {r['package']:<14} cell={r['cell']}  docker={r['docker']}  { {True: 'OK', False: 'MISMATCH', None: 'n/a'}[r['match']] }")
    if bad and not E("FORCE"):
        sys.exit(f"version mismatch for {', '.join(bad)}: refusing to benchmark (set FORCE=1 to override)")


def cmd_provenance(args):
    def rd(p, default="n/a"):
        try:
            return Path(p).read_text().strip()
        except OSError:
            return default
    sha = sh(["git", "-C", str(REPO), "rev-parse", "--short", "HEAD"], check=False).strip()
    dirty = sh(["git", "-C", str(REPO), "status", "--porcelain", "--", "src", "builder"], check=False).strip()
    was_on = docker_running()
    if not was_on:
        docker_on()
    dver = sh(["docker", "version", "--format", "{{.Server.Version}}"], check=False).strip()
    cver = sh(["containerd", "--version"], check=False).strip()
    if not was_on:
        docker_off()
    img = json.loads(Path(sorted(Path("/var/lib/cell/images").glob("nginx-node@*"))[-1] / "manifest.json").read_text())
    p = {
        "kernel": os.uname().release,
        "os": rd("/etc/os-release").split("PRETTY_NAME=")[1].split("\n")[0].strip('"'),
        "cpu_model": next((l.split(":", 1)[1].strip() for l in rd("/proc/cpuinfo").splitlines() if l.startswith("model name")), "n/a"),
        "cpus": os.cpu_count(),
        "mem_total_kb": int(re.search(r"MemTotal:\s+(\d+)", rd("/proc/meminfo")).group(1)),
        "cpu_governor": rd("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor", "n/a (VM, no cpufreq)"),
        "selinux": sh("getenforce", check=False).strip(),
        "docker": dver,
        "containerd": cver,
        "cell_git_sha": sha + ("-dirty" if dirty else ""),
        "cell_image": f"{img['name']}@{img['id'][7:19]}",
        "packages": [x for x in img["packages"] if x.startswith(("nginx-", "nodejs-"))],
        "config": {k: globals()[k] for k in ["APP_CPUS", "LOAD_CPUS", "DURATION", "WARMUP", "REPS", "THREADS",
                                              "CONNS", "B1_RUNS", "B3_N", "B5_IDLE"]},
        "loadgen": "same host as the runtimes (wrk/wrk2 pinned to LOAD_CPUS); not a separate machine",
    }
    (RES / "provenance.json").write_text(json.dumps(p, indent=2) + "\n")
    log(f"provenance: {p['kernel']} docker {dver} cell {p['cell_git_sha']} selinux {p['selinux']}")


# ---- B1: startup until first 200 --------------------------------------------------------

def cmd_b1(args):
    shim_up()
    for sc in args.scenarios:
        prepare(sc)
        url = b1_url(sc)
        stop(sc)
        for mode in ["cold", "warm"]:
            for i in range(B1_RUNS):
                if mode == "cold":
                    sh("sync; echo 3 > /proc/sys/vm/drop_caches")
                t0 = time.monotonic()
                p = sp.Popen(start_cmd(sc), text=True, stdout=sp.PIPE, stderr=sp.STDOUT)
                t1 = wait_200(url)
                out, _ = p.communicate()
                ms = (t1 - t0) * 1000
                rec = {"bench": "B1", "scenario": sc, "mode": mode, "run": i, "ms": round(ms, 2), "rc": p.returncode}
                m = re.search(r"timing\(us\): (.*)", out or "")
                if m:
                    rec["timing_us"] = {k: int(v) for k, v in re.findall(r"(t_\w+)=(\d+)", m.group(1))}
                emit(rec)
                stop(sc)
                time.sleep(0.3)
            vals = [json.loads(l)["ms"] for l in open(RES / "B1.jsonl") if f'"scenario": "{sc}", "mode": "{mode}"' in l]
            log(f"B1 {sc:<9} {mode}: p50={statistics.median(vals):.1f}ms")


# ---- B2: throughput and latency -----------------------------------------------------------

UNITS = {"us": 1e-3, "ms": 1.0, "s": 1e3, "m": 6e4}


def to_ms(v):
    m = re.match(r"([\d.]+)(us|ms|s|m)$", v)
    return float(m.group(1)) * UNITS[m.group(2)] if m else None


def parse_wrk(out):
    r = {"rps": float(re.search(r"Requests/sec:\s+([\d.]+)", out).group(1))}
    r["requests"] = int(re.search(r"(\d+) requests in", out).group(1))
    errs = re.search(r"Socket errors: connect (\d+), read (\d+), write (\d+), timeout (\d+)", out)
    non2xx = re.search(r"Non-2xx or 3xx responses: (\d+)", out)
    r["errors"] = (sum(map(int, errs.groups())) if errs else 0) + (int(non2xx.group(1)) if non2xx else 0)
    for pct, val in re.findall(r"^\s+(50|75|90|99)%\s+(\S+)$", out, re.M):
        r[f"p{pct}_ms"] = to_ms(val)
    for pct, val in re.findall(r"^\s+(50\.000|90\.000|99\.000|99\.900|99\.990)%\s+(\S+)$", out, re.M):
        r[f"p{pct.rstrip('0').rstrip('.')}_ms"] = to_ms(val)
    return r


def mpstat_start(seconds):
    return sp.Popen(["mpstat", "-P", "ALL", "1", str(seconds)], text=True, stdout=sp.PIPE, stderr=sp.DEVNULL,
                    env={**os.environ, "LC_ALL": "C"})


def mpstat_finish(p):
    out, _ = p.communicate()
    util = {}
    for line in out.splitlines():
        f = line.split()
        if f and f[0] == "Average:" and len(f) > 2 and f[1] != "CPU":
            util[f[1]] = round(100 - float(f[-1]), 1)
    return util


def run_load(tool, url, seconds, rate=None):
    cmd = ["taskset", "-c", LOAD_CPUS, tool, f"-t{THREADS}", f"-c{CONNS}", f"-d{seconds}s", "--latency"]
    if rate:
        cmd += ["-R", str(rate)]
    mp = mpstat_start(seconds)
    out = sh(cmd + [url])
    r = parse_wrk(out)
    r["cpu_util"] = mpstat_finish(mp)
    return r


def b2_phase(sc, phase, rates=None):
    prepare(sc)
    stop(sc)
    start_and_wait(sc)
    try:
        for test, url in urls(sc).items():
            if not url:
                emit({"bench": "B2", "phase": phase, "scenario": sc, "test": test, "na": "no IPv6 path for this scenario"})
                continue
            tool = "wrk" if phase == "max" else "wrk2"
            rate = rates[test] if rates else None
            run_load(tool, url, WARMUP, rate)  # warm-up, discarded
            for rep in range(REPS):
                r = run_load(tool, url, DURATION, rate)
                emit({"bench": "B2", "phase": phase, "scenario": sc, "test": test, "rep": rep, "rate": rate, **r})
                log(f"B2 {phase} {sc:<9} {test:<10} rep{rep}: {r['rps']:.0f} rps p99={r.get('p99_ms')}ms err={r['errors']}")
    finally:
        stop(sc)


def cmd_b2(args):
    shim_up()
    if "max" in args.phases:
        for sc in args.scenarios:
            b2_phase(sc, "max")
    if "rate" in args.phases and E("RATES"):
        # Fixed rates given explicitly, e.g. RATES=static_v4=45000,node_v4=15000,node_v6=15000
        rates = {k: int(v) for k, v in (x.split("=") for x in E("RATES").split(","))}
        log(f"B2 fixed rates (given): {rates}")
        emit({"bench": "B2", "phase": "rates", "rates": rates})
        for sc in args.scenarios:
            b2_phase(sc, "rate", rates)
    elif "rate" in args.phases:
        recs = [json.loads(l) for l in open(RES / "B2.jsonl")]
        rates = {}
        for test in ["static_v4", "node_v4", "node_v6"]:
            meds = []
            for sc in args.scenarios:
                v = [r["rps"] for r in recs if r.get("phase") == "max" and r["scenario"] == sc and r["test"] == test and "rps" in r]
                if v:
                    meds.append(statistics.median(v))
            rates[test] = int(min(meds) * 0.7) if meds else None
        log(f"B2 fixed rates (70% of the slowest scenario's max): {rates}")
        emit({"bench": "B2", "phase": "rates", "rates": rates})
        for sc in args.scenarios:
            b2_phase(sc, "rate", rates)


# ---- B3: density ---------------------------------------------------------------------------

def meminfo(key="MemAvailable"):
    return int(re.search(rf"{key}:\s+(\d+)", Path("/proc/meminfo").read_text()).group(1))


def rss_kb(pids):
    tot = 0
    for pid in pids:
        try:
            tot += int(re.search(r"VmRSS:\s+(\d+)", Path(f"/proc/{pid}/status").read_text()).group(1))
        except (OSError, AttributeError):
            pass
    return tot


def pids_of(pattern):
    return [int(p) for p in sh(["pgrep", "-f", pattern], check=False).split()]


def docker_mgmt_pids():
    return pids_of("^/usr/bin/dockerd") + pids_of("^/usr/bin/containerd$") + pids_of("containerd-shim-runc-v2")


def b3_addr(i, base):
    return f"{V6_PREFIX}::{base + i:x}"


def cmd_b3(args):
    n = B3_N
    cell_addrs = [b3_addr(i, 0x100) for i in range(n)]
    dock_addrs = [b3_addr(i, 0x200) for i in range(n)]
    shim_up(cell_addrs + dock_addrs)
    # --- Cell
    if "C" in args.scenarios:
        prepare("C")
        cfg = RES / "cells-b3.yaml"
        lines = ["version: 1", "cells:"]
        for i, a in enumerate(cell_addrs):
            lines += [f"  b3-{i}:", "    image: nginx-node", f"    hostname: b3-{i}",
                      "    resources: { cpus: 2, memory: 512M, pids: 512 }",
                      f"    mounts: ['{BENCH}/app:/app:ro', '{BENCH}/nginx.conf:/etc/nginx/nginx.conf:ro']",
                      f"    net: {{ parent: {HOST_IF}, ipv6: {{ address: '{a}/64' }}, allow: ['tcp/80'] }}",
                      "    ephemeral: true"]
        cfg.write_text("\n".join(lines) + "\n")
        sh("sync; echo 3 > /proc/sys/vm/drop_caches")
        time.sleep(2)
        before = meminfo()
        t0 = time.monotonic()
        sh(["cell", "up", "-f", str(cfg)])
        for i in range(n):
            pin_cell(f"b3-{i}")
        for a in cell_addrs:
            wait_200(f"http://[{a}]/node")
        t_all = (time.monotonic() - t0) * 1000
        time.sleep(10)
        after = meminfo()
        cg = sum(int(Path(f"/sys/fs/cgroup/cell/b3-{i}/memory.current").read_text()) for i in range(n))
        mgmt = rss_kb(pids_of("^cell __init"))
        emit({"bench": "B3", "scenario": "C", "n": n, "start_all_ms": round(t_all, 1),
              "memavail_delta_kb": before - after, "per_instance_kb": (before - after) // n,
              "cgroup_sum_kb": cg // 1024, "cgroup_per_instance_kb": cg // 1024 // n, "mgmt_rss_kb": mgmt})
        log(f"B3 C: {n} cells up in {t_all:.0f}ms, {(before - after) / n / 1024:.1f} MB/instance (MemAvailable)")
        sh(["cell", "down", *[f"b3-{i}" for i in range(n)]], check=False)
    # --- Docker (ipvlan, IPv6 only)
    if "D-ipvlan" in args.scenarios:
        cells_down()
        docker_off()
        sh("sync; echo 3 > /proc/sys/vm/drop_caches")
        time.sleep(2)
        before = meminfo()  # baseline without the daemons: their cost is part of running containers
        docker_on()
        docker_rm_all()
        docker_network("v6")
        t0 = time.monotonic()
        for i, a in enumerate(dock_addrs):
            sh(["docker", "run", "-d", "--name", f"b3-{i}", *DOCKER_ARGS, "--network", "bench-v6", "--ip6", a, DIMG])
        for a in dock_addrs:
            wait_200(f"http://[{a}]/node")
        t_all = (time.monotonic() - t0) * 1000
        time.sleep(10)
        after = meminfo()
        cg = 0
        for i in range(n):
            cid = sh(["docker", "inspect", "-f", "{{.Id}}", f"b3-{i}"]).strip()
            cg += int(Path(f"/sys/fs/cgroup/system.slice/docker-{cid}.scope/memory.current").read_text())
        mgmt = rss_kb(docker_mgmt_pids())
        emit({"bench": "B3", "scenario": "D-ipvlan", "n": n, "start_all_ms": round(t_all, 1),
              "memavail_delta_kb": before - after, "per_instance_kb": (before - after) // n,
              "cgroup_sum_kb": cg // 1024, "cgroup_per_instance_kb": cg // 1024 // n, "mgmt_rss_kb": mgmt})
        log(f"B3 D-ipvlan: {n} containers up in {t_all:.0f}ms, {(before - after) / n / 1024:.1f} MB/instance (MemAvailable)")
        docker_rm_all()
        docker_network("v46")


# ---- B4: image size -------------------------------------------------------------------------

def cmd_b4(args):
    layer = Path("/var/lib/cell/build/nginx-node/out/image.tar.zst")
    img = sorted(Path("/var/lib/cell/images").glob("nginx-node@*"))[-1]
    rootfs = int(sh(["du", "-s", "--block-size=1", str(img / "rootfs")]).split()[0])
    emit({"bench": "B4", "scenario": "C", "compressed_bytes": layer.stat().st_size, "unpacked_bytes": rootfs})
    docker_on()
    size = int(sh(["docker", "image", "inspect", "-f", "{{.Size}}", DIMG]).strip())
    comp = int(sh(f"docker save {DIMG} | zstd -19 -T0 -q -c | wc -c").strip())
    emit({"bench": "B4", "scenario": "D", "compressed_bytes": comp, "unpacked_bytes": size})
    log(f"B4 Cell: {layer.stat().st_size / 2**20:.1f} MB zst, {rootfs / 2**20:.1f} MB unpacked; "
        f"Docker: {comp / 2**20:.1f} MB zst, {size / 2**20:.1f} MB unpacked")


# ---- B5: idle cost --------------------------------------------------------------------------

def cpu_ticks(pids):
    tot = 0
    for pid in pids:
        try:
            f = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            tot += int(f[11]) + int(f[12])
        except OSError:
            pass
    return tot


def cmd_b5(args):
    hz = os.sysconf("SC_CLK_TCK")
    window = 60
    for sc in args.scenarios:
        prepare(sc)
        stop(sc)
        start_and_wait(sc)
        log(f"B5 {sc}: idling {B5_IDLE}s")
        time.sleep(B5_IDLE)
        pids = pids_of("^cell __init") if sc.startswith("C") else docker_mgmt_pids()
        t0 = cpu_ticks(pids)
        time.sleep(window)
        cpu = (cpu_ticks(pids) - t0) / hz / window * 100
        rec = {"bench": "B5", "scenario": sc, "mgmt_processes": len(pids), "mgmt_rss_kb": rss_kb(pids),
               "mgmt_cpu_pct": round(cpu, 3)}
        emit(rec)
        log(f"B5 {sc}: {rec}")
        stop(sc)


# ---- remote load generator: up / down / ingest -------------------------------------------

def cmd_up(args):
    """Start one scenario and leave it running (load comes from another machine)."""
    sc = args.scenarios[0]
    shim_up()
    prepare(sc)
    stop(sc)
    start_and_wait(sc)
    log(f"{sc} up")


def cmd_down(args):
    stop(args.scenarios[0])
    log(f"{args.scenarios[0]} down")


def cmd_ingest(args):
    """Parse wrk/wrk2 output from stdin and store it as a B2 record."""
    out = sys.stdin.read()
    if "Requests/sec" not in out:
        raise RuntimeError(f"no wrk output on stdin:\n{out[-2000:]}")
    r = parse_wrk(out)
    rec = {"bench": "B2", "phase": args.phase, "scenario": args.scenarios[0], "test": args.test,
           "rep": args.rep, "rate": args.rate, "loadgen": args.loadgen, **r}
    emit(rec)
    log(f"B2 {args.phase} {rec['scenario']:<9} {args.test:<10} rep{args.rep}: {r['rps']:.0f} rps "
        f"p50={r.get('p50_ms')} p99={r.get('p99_ms')} p99.9={r.get('p99.9_ms')} err={r['errors']}")


# ---- report ---------------------------------------------------------------------------------

def load(name):
    p = RES / f"{name}.jsonl"
    return [json.loads(l) for l in open(p)] if p.exists() else []


def pctl(v, q):
    v = sorted(v)
    if not v:
        return None
    k = (len(v) - 1) * q
    lo = int(k)
    return v[lo] + (v[min(lo + 1, len(v) - 1)] - v[lo]) * (k - lo)


def fmt(x, nd=1):
    return "—" if x is None else f"{x:,.{nd}f}"


def cmd_report(args):
    b1, b2, b3, b4, b5 = load("B1"), load("B2"), load("B3"), load("B4"), load("B5")
    prov = json.loads((RES / "provenance.json").read_text()) if (RES / "provenance.json").exists() else {}
    cols = SCENARIOS
    rows = []

    def row(label, metric, fn):
        rows.append([label, metric] + [fn(sc) for sc in cols])

    for mode in ["cold", "warm"]:
        def f(sc, mode=mode):
            v = [r["ms"] for r in b1 if r["scenario"] == sc and r["mode"] == mode]
            return f"{fmt(pctl(v, .5))} / {fmt(pctl(v, .95))}" if v else "—"
        row(f"B1 {mode}", "ms to first 200 (p50 / p95)", f)

    def b2cell(sc, test, phase="max"):
        rs = [r for r in b2 if r.get("phase") == phase and r.get("scenario") == sc and r.get("test") == test]
        if any("na" in r for r in rs):
            return "n/a"
        rs = [r for r in rs if "rps" in r]
        if not rs:
            return "—"
        rps = [r["rps"] for r in rs]
        med = lambda k: (fmt(statistics.median([r[k] for r in rs if r.get(k) is not None]), 2)
                         if any(r.get(k) is not None for r in rs) else "—")
        if phase == "rate":
            return f"{med('p50_ms')} / {med('p90_ms')} / {med('p99_ms')} / {med('p99.9_ms')}"
        return f"{fmt(statistics.median(rps), 0)} / {med('p99_ms')}"

    for test, label in [("static_v4", "B2 static v4"), ("node_v4", "B2 node v4"), ("node_v6", "B2 node v6")]:
        row(label, "RPS / p99 ms (median of reps)", lambda sc, t=test: b2cell(sc, t))
    rates = next((r["rates"] for r in b2 if r.get("phase") == "rates"), {})
    for test, label in [("static_v4", "B2 static v4 @rate"), ("node_v4", "B2 node v4 @rate"), ("node_v6", "B2 node v6 @rate")]:
        if rates.get(test):
            row(f"{label} {rates[test]}/s", "response ms p50 / p90 / p99 / p99.9", lambda sc, t=test: b2cell(sc, t, "rate"))
            row(f"{label} {rates[test]}/s", "achieved RPS", lambda sc, t=test: fmt(statistics.median(
                [r["rps"] for r in b2 if r.get("phase") == "rate" and r.get("scenario") == sc and r.get("test") == t and "rps" in r] or [0]), 0))

    def b3f(key, div=1024, nd=1):
        def f(sc):
            r = next((x for x in b3 if x["scenario"] == sc), None)
            return fmt(r[key] / div, nd) if r else "—"
        return f
    n = next((x["n"] for x in b3), B3_N)
    row("B3", f"MB per instance ({n}, MemAvailable)", b3f("per_instance_kb"))
    row("B3", f"MB per instance ({n}, cgroup memory)", b3f("cgroup_per_instance_kb"))
    row("B3", f"time to start {n} instances (ms)", b3f("start_all_ms", 1, 0))

    def b4f(key):
        def f(sc):
            r = next((x for x in b4 if (sc == "C" and x["scenario"] == "C") or (sc in ("D-bridge", "D-ipvlan") and x["scenario"] == "D")), None)
            return fmt(r[key] / 2**20) if r else "—"
        return f
    row("B4", "image size MB (zstd -19)", b4f("compressed_bytes"))
    row("B4", "image size MB (unpacked)", b4f("unpacked_bytes"))

    def b5f(key, div=1, nd=1):
        def f(sc):
            r = next((x for x in b5 if x["scenario"] == sc), None)
            return fmt(r[key] / div, nd) if r else "—"
        return f
    row("B5", "management RSS MB (idle)", b5f("mgmt_rss_kb", 1024))
    row("B5", "management CPU % (idle)", b5f("mgmt_cpu_pct", 1, 3))

    md = ["# Cell vs Docker — results", ""]
    if prov:
        md += [f"- Run: `{RES.name}`", f"- Host: {prov.get('os')}, kernel `{prov.get('kernel')}`, {prov.get('cpus')} vCPU "
               f"({prov.get('cpu_model')}), {prov.get('mem_total_kb', 0) // 1024} MB RAM",
               f"- Docker {prov.get('docker')}, {prov.get('containerd')}; cell `{prov.get('cell_git_sha')}`, image "
               f"`{prov.get('cell_image')}`; SELinux {prov.get('selinux')}; governor {prov.get('cpu_governor')}",
               f"- Load: {prov.get('loadgen')}; app CPUs {APP_CPUS}, load CPUs {LOAD_CPUS}; "
               f"wrk -t{THREADS} -c{CONNS}, {DURATION}s x {REPS} reps after {WARMUP}s warm-up", ""]
    md += ["| Test | Metric | " + " | ".join(cols) + " |", "|---|---|" + "---|" * len(cols)]
    md += ["| " + " | ".join(r) + " |" for r in rows]
    vfile = BENCH / "results" / "versions.json"
    if vfile.exists():
        v = json.loads(vfile.read_text())
        md += ["", "Package versions (Cell uses the host's libraries):", "",
               "| Package | Cell | Docker | Match |", "|---|---|---|---|"]
        md += [f"| {r['package']} | {r['cell']} | {r['docker']} | { {True: 'yes', False: 'NO', None: 'n/a (not present on both sides)'}[r['match']] } |" for r in v["packages"]]
    out = RES / "RESULTS.md"
    out.write_text("\n".join(md) + "\n")
    print("\n".join(md))
    log(f"wrote {out}")


def main():
    global RES
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("cmd", choices=["docker-image", "provenance", "b1", "b2", "b3", "b4", "b5", "report", "all",
                                    "up", "down", "ingest"])
    ap.add_argument("--test", help="ingest: test name (static_v4, node_v4, node_v6)")
    ap.add_argument("--rate", type=int, help="ingest: fixed rate used")
    ap.add_argument("--rep", type=int, default=0)
    ap.add_argument("--phase", default="rate")
    ap.add_argument("--loadgen", default="remote")
    ap.add_argument("--res", help="results directory (default: new timestamped dir; `report` uses the latest)")
    ap.add_argument("--scenarios", default=",".join(SCENARIOS))
    ap.add_argument("--phases", default="max,rate", help="B2 phases")
    a = ap.parse_args()
    a.scenarios = a.scenarios.split(",")
    a.phases = a.phases.split(",")
    raw = BENCH / "results" / "raw"
    if a.res:
        RES = Path(a.res)
    elif a.cmd in ("report", "up", "down", "ingest"):
        RES = sorted(p for p in raw.iterdir() if p.is_dir())[-1]
    else:
        RES = raw / time.strftime("%Y%m%d-%H%M%S")
    RES.mkdir(parents=True, exist_ok=True)
    if os.geteuid() != 0:
        sys.exit("run as root")
    steps = {"docker-image": cmd_docker_image, "provenance": cmd_provenance, "b1": cmd_b1, "b2": cmd_b2,
             "b3": cmd_b3, "b4": cmd_b4, "b5": cmd_b5, "report": cmd_report,
             "up": cmd_up, "down": cmd_down, "ingest": cmd_ingest}
    try:
        if a.cmd == "all":
            for s in ["docker-image", "provenance", "b4", "b1", "b2", "b3", "b5", "report"]:
                log(f"=== {s} ===")
                steps[s](a)
        else:
            steps[a.cmd](a)
    finally:
        if a.cmd in ("b1", "b2", "b3", "b5", "all", "down"):
            cells_down()
            docker_rm_all()
            shim_down()
    log(f"results: {RES}")


if __name__ == "__main__":
    main()
