# Contributing to Cell

Thanks for your interest. Cell is an early alpha, so small, focused contributions and clear bug reports are the
most useful. By contributing you agree that your contribution is licensed under the
[Apache License 2.0](LICENSE) (section 5 of the license).

Please follow the [Code of Conduct](CODE_OF_CONDUCT.md).

## Where to start

- Look at issues labelled `good first issue` or `help wanted`.
- For anything larger than a bug fix, **open an issue first** so we can agree on the approach.

## Development environment

The runtime uses Linux namespaces, cgroup v2, overlayfs and ipvlan, and targets **AlmaLinux 9.x on x86_64**.

- **Unit tests, formatting and lints** run on any Linux with a recent stable Rust toolchain.
- **Integration tests and benchmarks** need root on an AlmaLinux 9 host (a VM is fine, but it must allow
  ipvlan: the hypervisor bridge has to accept several IP addresses behind one MAC).

Host preparation (user, subuid range, directories, nftables) is described in the README quick start.

## Build, test, lint

```
make build      # cargo build --release
make test       # unit tests
make lint       # cargo clippy -- -D warnings
cargo fmt       # formatting (CI runs cargo fmt --check)
sudo make itest # end-to-end checks; needs root, the nginx-node image imported, and a free address (see README)
```

Before opening a pull request, run `cargo fmt`, `make lint` and `make test`. If you touched the runtime, run
`make itest` on an AlmaLinux 9 host and say so in the pull request.

## Guidelines

- Keep the runtime **single-threaded and synchronous**: it calls `fork()` between namespace steps. Do not add
  `tokio` or any library that starts threads.
- Every startup failure must name its step (`S1`..`S20`, listed in `src/up.rs`) so errors stay diagnosable.
- Prefer small pull requests that do one thing, with tests where practical.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`,
  `docs:`, `test:`, `chore:`).
- Do not commit credentials, real IP addresses of your infrastructure, or generated benchmark output.

## Reporting bugs

Use the bug report template and include `cell --version`, `uname -r`, `getenforce`, your `cells.yaml` (with
addresses replaced) and the full error message, including its `S#` step.

Security problems: see [SECURITY.md](SECURITY.md). Do not file them as public issues.
