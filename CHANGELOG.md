# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/) (0.x versions may make breaking changes in any release).

## [Unreleased]

## [0.0.1] - 2026-12-04

First alpha release. Target: AlmaLinux 9.x on x86_64 only. Not for production use.

### Added
- `cell` runtime (one binary, no daemon): `up`, `down`, `ps`, `exec`, `logs`,
  `image import|ls|rm`, and the in-cell init (`__init`).
- Isolation with mount, pid, net, uts, ipc, cgroup and user namespaces. Every namespace except the user
  namespace is owned by the initial user namespace, so root inside a cell cannot change networking, the
  firewall, mounts or the hostname.
- Root filesystem built from the host's `/usr` plus the image's extra packages, with no file copies.
- ipvlan L2 networking with a direct IPv4/IPv6 address per cell (no NAT), and an in-cell nftables firewall.
- cgroup v2 limits for CPU, memory and pids.
- `cell-build.sh`: builds an image holding only the packages beyond the host's, from a `Cellfile`.
- Integration test suite (`make itest`) and a Cell-vs-Docker benchmark harness (`bench/`).

### Known limitations
- All cells share one subuid range (isolation between cells at the file level is weak).
- Runs as root; no seccomp profile and no SELinux policy (SELinux must be permissive).
- The init process uses about 2.6 MB RSS (target was 2 MB); most of it is shared file pages.
- cgroups are created outside systemd's tree.
- IPv6 outbound was not verified on a network with global IPv6.
