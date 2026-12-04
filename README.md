# Cell

[![CI](https://github.com/syrian2012/cell/actions/workflows/ci.yml/badge.svg)](https://github.com/syrian2012/cell/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**A lightweight, daemonless container runtime that reuses the host OS instead of a base image.**

> **Status: alpha (0.0.1).** AlmaLinux 9 on x86_64 only. The runtime runs as root and has no seccomp profile or
> SELinux policy. Do not use it to isolate untrusted workloads. See [Limitations](#limitations).

A Cell is an isolated group of processes that shares the host's `/usr` (read-only) and only adds the packages the
host does not already have. Each cell gets its own public IPv4 and IPv6 address on the host's network card through
**ipvlan**, with no NAT, no bridge and no daemon. Starting one takes about 5 ms of runtime work; the rest is your
application booting.

```
 Cellfile ──► cell-build.sh ──► image.tar.zst + manifest.json ──► cell image import
                                                                         │
 cells.yaml ──────────────────────────────────────────────────────► cell up
                                                                         │
   ┌─────────────────────────────────────────────────────────────────────┴──────────────┐
   │ Cell:  mount, pid, net, uts, ipc, cgroup, user namespaces                           │
   │ /usr = image/usr ⊕ host /usr (ro)    /etc = generated ⊕ image/etc ⊕ skel-etc (ro)  │
   │ /var = image/var + writable layer    eth0 = ipvlan L2, public IPv4 + IPv6          │
   │ PID 1 = cell init → your processes (restarted with backoff)                        │
   └────────────────────────────────────────────────────────────────────────────────────┘
```

## Why

Compared with running the same nginx + Node.js in a Docker container on the same host:

- **No base image.** The image holds only the extra packages (22.6 MB compressed against 117.4 MB for the equivalent Docker image).
- **No daemon.** Nothing runs when no cell is running; there is no `dockerd`, `containerd` or per-container shim.
- **Direct addressing.** Cells use ipvlan with real addresses, not NAT.
- **Safer by construction.** Every namespace except the user namespace is created by real root *before* the cell enters its user namespace, so root inside a cell cannot change its network, firewall, mounts or hostname.

The trade-off: a cell uses the host's libraries, so the host and its cells must stay on the same major OS version
(an image built for another major version is rejected on import).

## Measured results (preliminary)

Same nginx 1.20 + Node.js 22, identical package versions, same limits (2 CPUs, 512 MB, 512 pids, open-files
1048576). Host: AlmaLinux 9.9 VM, 4 vCPU, 1.6 GB RAM, kernel 5.14.0-741.el9. Docker 29.10.1. Startup figures are the median of 20 runs.

| Test | Cell | Docker (bridge + NAT) | Docker (ipvlan) |
|---|---|---|---|
| Start until first HTTP 200, warm | **152 ms** | 377 ms | 421 ms |
| Start until first HTTP 200, cold cache | **251 ms** | 581 ms | 552 ms |
| Image size, compressed (zstd) | **22.6 MB** | 117.4 MB | 117.4 MB |
| Image size, unpacked | **93.4 MB** | 471.4 MB | 471.4 MB |
| Idle management processes, RSS (short run) | **2.7 MB** | ~168 MB | ~173 MB |

- Cell's own runtime work (namespaces, network, firewall, filesystem, user switch) is about **5.3 ms** (median);
  the rest of the startup time is nginx and Node.js booting.
- **Request latency is the same.** Under fixed request rates from a separate machine over the LAN (static page,
  `/node` proxy, and a 220 KB page with 50 images), Cell and Docker answer equally fast, with or without Cell's
  firewall. Both run the same nginx and Node.js on the same kernel, so this is expected.
- The maximum-throughput and 50-instance density benchmarks were only smoke-tested and are **not** reported yet.

These numbers come from one small VM and should be read as indicative. Reproduce them on your hardware with
[`bench/`](bench/) (see below).

## Requirements

- AlmaLinux 9.x, x86_64, kernel `5.14.0-*.el9`, cgroup v2 (the EL9 default), XFS with `ftype=1`
- Modules `ipvlan` and `overlay`; `nftables`, `zstd`, `tar`
- Root. SELinux must be **permissive** for now (`setenforce 0`)
- A network where the extra addresses reach the host's port. If you run in a VM, the hypervisor must allow
  several IP addresses behind one MAC (required by ipvlan)

## Quick start

Prepare the host once:

```bash
useradd --system --shell /sbin/nologin --no-create-home cell
usermod --add-subuids 1000000-1065535 --add-subgids 1000000-1065535 cell
mkdir -p /var/lib/cell/{base,images,cells,build} /run/cell && chmod 0711 /var/lib/cell
dnf -y install nftables zstd tar jq
setenforce 0
```

Install a release (or build from source with `make install`, which needs a Rust toolchain):

```bash
tar -xzf cell-0.0.1-x86_64-linux-el9.tar.gz && cd cell-0.0.1-x86_64-linux-el9
install -m 0755 cell cell-build.sh /usr/local/bin/
```

Build and import the example image (nginx + Node.js), then edit `bench/cells.yaml`: set `net.parent` to your
interface and use addresses that are free on your network (the file ships with documentation addresses).

```bash
cell-build.sh base-sync
cell-build.sh build bench/Cellfile
cell image import /var/lib/cell/build/nginx-node/out
cd bench && cell up --timing -f cells.yaml web1
curl http://<your cell address>/node          # {"ok":true,"from":"node"}
```

Use it:

```bash
cell ps                       # name, pid, status, image, uptime, addresses
cell exec web1 -- sh          # enter the cell
cell logs web1 nginx          # per-process logs
cell down web1                # stop and remove everything it created
```

**Reaching a cell from the host itself** does not work through the host's own interface (an ipvlan property).
Test from another machine, or create a host-side `ipvlan` shim as shown in the benchmark script. If your cell
address uses a subnet prefix (for example `/24`) the shim works; a `/32` address needs a host route instead.

## Files

| File | Purpose |
|---|---|
| `Cellfile` | Describes an image: `name`, `base host`, `module`, `pkg`, `run`, `proc`, `env` ([example](bench/Cellfile)) |
| `cells.yaml` | Declares cells: image, hostname, resources, mounts, network, `allow` ports, `ephemeral` ([example](bench/cells.yaml)) |
| `cell-build.sh` | `base-sync` builds a whitelisted copy of the host's `/etc`; `build` produces the image and manifest |

## Benchmarks and tests

```bash
make test                 # unit tests
make lint                 # clippy, warnings as errors
sudo make itest           # end-to-end acceptance checks on an AlmaLinux 9 host (27 checks)
sudo python3 bench/scripts/bench.py all    # Cell vs Docker: needs Docker, wrk, mpstat; see the script header
python3 bench/scripts/gen-bigpage.py       # generate the large page used for the web-response test
```

The benchmark script reads host addresses from environment variables (`HOST_IF`, `CELL_V4`, `DOCKER_V4`, `GW4`, ...)
with documentation-range defaults.

## Limitations

- **Alpha.** Breaking changes can happen in any 0.x release.
- **One distribution and architecture:** AlmaLinux 9.x on x86_64.
- **Root runtime**, no seccomp profile, no SELinux policy (permissive mode is required).
- **Weak isolation between cells at the file level:** all cells map the same UID range (`0 → 1000000`).
- **Host updates change the `/usr` that cells run on.** Import checks the OS major version and warns when the
  host package set changed since the image was built.
- cgroups live outside systemd's managed tree; there is no `Delegate=yes` integration yet.
- No `/sys` inside cells, no inter-cell networking, no registry, no image layers beyond one.
- The in-cell init uses about 2.6 MB RSS (target 2 MB); only about 144 KB of it is private memory.
- Outbound IPv6 was not verified on a network with global IPv6.

## Repository layout

```
src/            the `cell` binary (Rust, single-threaded, no async runtime)
builder/        cell-build.sh
tests/          end-to-end acceptance checks
bench/          Cell vs Docker benchmark harness and test application
scripts/        release packaging
```

Startup is organised in numbered steps S1 to S20 (listed in the header of `src/up.rs`); every error message
names the step that failed.

## Contributing

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) and the [Code of Conduct](CODE_OF_CONDUCT.md);
report security problems as described in [SECURITY.md](SECURITY.md).

## License

Apache License 2.0. See [LICENSE](LICENSE).
