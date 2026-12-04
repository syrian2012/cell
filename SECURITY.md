# Security policy

Cell is **alpha software** and its runtime runs as **root** on the host. Do not use it to isolate untrusted
workloads yet. Known gaps (no seccomp profile, no SELinux policy, one shared subuid range for all cells) are
listed in the [changelog](CHANGELOG.md) and in the README.

## Supported versions

Only the latest release receives fixes (currently 0.0.x).

## Reporting a vulnerability

Please report vulnerabilities **privately** using GitHub's *Security → Report a vulnerability* on this
repository. Do not open a public issue.

Include: the Cell version (`cell --version`), the host OS and kernel, steps to reproduce, and the impact you
expect. You can expect an acknowledgement within a few days. Reports that show an escape from a cell, or in-cell
root changing the network, firewall, mounts or hostname, are the highest priority.
