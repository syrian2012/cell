//! `cell up`. Three processes:
//! - P: this CLI process (host view): validation, cgroup, ipvlan creation, state.
//! - A: forked from P, real root in the init user namespace; unshares every namespace except user,
//!   configures network, firewall, hostname and rootfs, so all of them are owned by the init userns.
//! - B: A's first child = PID 1 of the new pid namespace; pivots, enters a new user namespace,
//!   drops to in-cell root and execs `cell __init`.
//!
//! Every startup error is tagged with the step that failed, `S<n>`:
//!
//! - S1  load `cells.yaml`, resolve the image, validate against the host (nothing is created yet)
//! - S2  create the cell directories and generate hosts, hostname and resolv.conf
//! - S3  create the cgroup and apply the limits
//! - S4  prepare the init executable and config descriptors and the sync pipes
//! - S5  create A, directly inside the cgroup
//! - S6  A: unshare the mount, uts, ipc, net and cgroup namespaces
//! - S7  P: create the ipvlan inside A's network namespace
//! - S8  A: configure addresses, routes and the firewall
//! - S9  A: set the hostname
//! - S10 A: build the root filesystem
//! - S11 A: apply the user bind mounts
//! - S12 A: unshare the pid namespace and create B (PID 1 of the cell)
//! - S13 B: mount /proc and mask sensitive entries
//! - S14 B: pivot_root and make / read-only
//! - S15 B: unshare the user namespace
//! - S16 A: write B's uid_map and gid_map
//! - S17 B: become root in the user namespace, set no_new_privs
//! - S18 B: exec `cell __init`
//! - S19 A: report B's host PID to P
//! - S20 P: write state.json

use crate::config::{self, CellConfig};
use crate::error::{step_err, StepContext};
use crate::image;
use crate::init::InitConfig;
use crate::paths::{cell_dir, run_dir, ID_BASE, ID_RANGE, SKEL_ETC};
use crate::rootfs::{self, Layout};
use crate::state::State;
use crate::sys::{self, expect, recv, send, SYNC_TIMEOUT_MS};
use crate::timing::{self, now_us};
use anyhow::{bail, Context, Result};
use std::net::IpAddr;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

pub fn up(file: &Path, names: &[String], show_timing: bool, firewall: bool) -> Result<i32> {
    let t_start = now_us();
    let cells = config::load(file).step(1, "load cells.yaml")?;
    let selected: Vec<&CellConfig> = if names.is_empty() {
        cells.iter().collect()
    } else {
        names
            .iter()
            .map(|n| {
                cells.iter().find(|c| &c.name == n).ok_or_else(|| {
                    step_err(
                        1,
                        format!("cell {n:?} is not defined in {}", file.display()),
                    )
                })
            })
            .collect::<Result<_>>()?
    };
    let mut failed = 0;
    for (i, c) in selected.into_iter().enumerate() {
        let t0 = if i == 0 { t_start } else { now_us() };
        if let Err(e) = start(c, t0, show_timing, firewall) {
            eprintln!("cell: {}: {e:#}", c.name);
            failed += 1;
        }
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

/// Checks against the live host; all of them run before any side effect (cell-config spec).
fn validate_env(c: &CellConfig, img: &Path) -> Result<()> {
    if sys::if_index(&c.net.parent).is_none() {
        bail!("parent interface {:?} does not exist", c.net.parent);
    }
    if !Path::new(SKEL_ETC).is_dir() {
        bail!("{SKEL_ETC} is missing (run `cell-build.sh base-sync` first)");
    }
    for m in &c.mounts {
        if m.src.symlink_metadata().is_err() {
            bail!("mount source {} does not exist", m.src.display());
        }
        let in_etc = m.dst.strip_prefix("/etc").ok();
        let in_usr = m.dst.strip_prefix("/usr").ok();
        let exists = match (in_etc, in_usr) {
            (Some(rel), _) => {
                ["hosts", "hostname", "resolv.conf"]
                    .iter()
                    .any(|g| rel == Path::new(g))
                    || img.join("etc").join(rel).symlink_metadata().is_ok()
                    || Path::new(SKEL_ETC).join(rel).symlink_metadata().is_ok()
            }
            (_, Some(rel)) => {
                img.join("usr").join(rel).symlink_metadata().is_ok()
                    || Path::new("/usr").join(rel).symlink_metadata().is_ok()
            }
            _ => true,
        };
        if !exists {
            bail!(
                "mount target {} must already exist in the image (/etc and /usr are read-only)",
                m.dst.display()
            );
        }
    }
    let host = sys::host_addresses()?;
    for ip in c.net.addrs() {
        if host.contains(&ip) {
            bail!("address {ip} is already used by the host");
        }
        for s in State::all()? {
            if s.name != c.name
                && s.alive()
                && s.ips.iter().any(|x| x.parse::<IpAddr>().ok() == Some(ip))
            {
                bail!("address {ip} is already used by running cell {:?}", s.name);
            }
        }
    }
    Ok(())
}

fn host_nameservers() -> Vec<String> {
    std::fs::read_to_string("/etc/resolv.conf")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .map(|s| s.trim().to_string())
        .filter(|s| {
            s.parse::<IpAddr>()
                .map(|ip| !ip.is_loopback())
                .unwrap_or(false)
        })
        .collect()
}

/// S2: cell directories and generated /etc files.
fn prepare_dirs(c: &CellConfig) -> Result<bool> {
    let dir = cell_dir(&c.name);
    let created = !dir.exists();
    std::fs::create_dir_all(&dir)?;
    for (d, owner, mode) in [
        ("var-upper", ID_BASE, 0o755),
        ("var-work", 0, 0o700),
        ("gen-etc", 0, 0o755),
    ] {
        let p = dir.join(d);
        if !p.exists() {
            std::fs::create_dir(&p).with_context(|| format!("mkdir {}", p.display()))?;
        }
        sys::chown(&p, owner, owner)?;
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(mode))?;
    }
    let gen = dir.join("gen-etc");
    std::fs::write(gen.join("hostname"), format!("{}\n", c.hostname))?;
    let mut hosts = String::from("127.0.0.1   localhost localhost.localdomain\n::1         localhost localhost.localdomain\n");
    for ip in c.net.addrs() {
        hosts.push_str(&format!("{ip:<11} {}\n", c.hostname));
    }
    std::fs::write(gen.join("hosts"), hosts)?;
    let ns: Vec<String> = if c.net.dns.is_empty() {
        host_nameservers()
    } else {
        c.net.dns.iter().map(|d| d.to_string()).collect()
    };
    let resolv: String = ns.iter().map(|n| format!("nameserver {n}\n")).collect();
    std::fs::write(gen.join("resolv.conf"), resolv)?;
    std::fs::create_dir_all(run_dir(&c.name).join("root"))?;
    Ok(created)
}

fn cleanup_dirs(c: &CellConfig, created: bool) {
    let dir = cell_dir(&c.name);
    let _ = std::fs::remove_file(State::path(&c.name));
    let _ = std::fs::remove_dir_all(run_dir(&c.name));
    if created || c.ephemeral {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        let _ = std::fs::remove_dir_all(dir.join("gen-etc"));
    }
}

fn is_io_kind(e: &anyhow::Error, k: std::io::ErrorKind) -> bool {
    e.downcast_ref::<std::io::Error>()
        .map(|io| io.kind() == k)
        .unwrap_or(false)
}

/// Wait for a message from a child; translate EOF/timeout into a step-tagged error.
fn wait_for(fd: RawFd, tag: u8, step: u8, what: &str, timeout: i32) -> Result<Vec<u8>> {
    expect(fd, tag, timeout).map_err(|e| {
        if e.downcast_ref::<std::io::Error>().is_some() {
            e.context(format!("S{step}: {what}"))
        } else {
            e
        }
    })
}

fn start(c: &CellConfig, t0: u64, show_timing: bool, firewall: bool) -> Result<()> {
    // S1: image, compatibility, environment checks.
    let (img_dir, man) = image::resolve(&c.image).step(1, "resolve image")?;
    let host = image::host_base().step(1, "read host os-release")?;
    if host.major != man.base.major {
        return Err(step_err(
            1,
            format!(
                "image {} was built for major {}, host is {}",
                man.reference(),
                man.base.major,
                host.major
            ),
        ));
    }
    if let Some(s) = State::load(&c.name)? {
        if s.alive() {
            return Err(step_err(
                1,
                format!("cell {:?} is already running (pid {})", c.name, s.pid),
            ));
        }
        let _ = crate::cgroup::remove(&s.cgroup);
        let _ = std::fs::remove_file(State::path(&c.name));
    }
    validate_env(c, &img_dir.join("rootfs")).step(1, "validate")?;
    let t1 = now_us();

    let created = prepare_dirs(c).step(2, "prepare cell directories")?;
    let cg = match crate::cgroup::create(c).step(3, "create cgroup") {
        Ok(cg) => cg,
        Err(e) => {
            cleanup_dirs(c, created);
            return Err(e);
        }
    };
    let t2 = now_us();

    let res = (|| -> Result<(i32, i32, Vec<u64>, u64, u64, u64)> {
        // S4: init exe fd, config, sync pipes.
        let exe = sys::open_path(Path::new("/proc/self/exe"), libc::O_PATH)
            .step(4, "open /proc/self/exe")?;
        let mut env = man.env.clone();
        env.retain(|e| !e.starts_with("HOSTNAME="));
        let icfg = InitConfig {
            procs: man.procs.clone(),
            env,
            hostname: c.hostname.clone(),
        };
        let cfg = sys::memfd("cell-init-config", &serde_json::to_vec(&icfg)?)
            .step(4, "create init config")?;
        let (p2a_r, p2a_w) = sys::pipe().step(4, "sync pipe")?;
        let (a2p_r, a2p_w) = sys::pipe().step(4, "sync pipe")?;
        let layout = Layout {
            root: run_dir(&c.name).join("root"),
            image: img_dir.join("rootfs"),
            cell_dir: cell_dir(&c.name),
            mounts: &c.mounts,
        };
        let t3 = now_us();

        // S5: fork A.
        let cg_fd = sys::open_path(&cg, libc::O_PATH | libc::O_DIRECTORY).step(5, "open cgroup")?;
        let (a_pid, in_cgroup) =
            match sys::fork_into_cgroup(cg_fd.as_raw_fd()).step(5, "fork into cgroup")? {
                Some(p) => (p, true),
                None => (sys::fork().step(5, "fork")?, false),
            };
        if a_pid == 0 {
            drop(p2a_w);
            drop(a2p_r);
            let code = match run_a(
                c,
                &layout,
                firewall,
                p2a_r.as_raw_fd(),
                a2p_w.as_raw_fd(),
                &exe,
                &cfg,
            ) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = send(a2p_w.as_raw_fd(), b'E', format!("{e:#}").as_bytes());
                    1
                }
            };
            unsafe { libc::_exit(code) };
        }
        drop(p2a_r);
        drop(a2p_w);
        let r = (|| -> Result<(i32, Vec<u64>, u64, u64)> {
            if !in_cgroup {
                crate::cgroup::add_proc(&cg, a_pid).step(5, "add process to cgroup")?;
            }
            send(p2a_w.as_raw_fd(), b'G', &[]).step(5, "signal go")?;
            wait_for(
                a2p_r.as_raw_fd(),
                b'N',
                6,
                "waiting for namespaces",
                SYNC_TIMEOUT_MS,
            )?;
            // S7: ipvlan created directly inside A's netns.
            let tl0 = now_us();
            crate::netlink::create_cell_link(&c.net.parent, a_pid)
                .step(7, "create network link")?;
            let tl1 = now_us();
            send(p2a_w.as_raw_fd(), b'L', &[]).step(7, "signal link-ready")?;
            let p = wait_for(
                a2p_r.as_raw_fd(),
                b'P',
                19,
                "waiting for cell init",
                3 * SYNC_TIMEOUT_MS,
            )?;
            if p.len() != 4 + 8 * 10 {
                bail!("S19: protocol error: bad payload length {}", p.len());
            }
            let b_pid = i32::from_le_bytes(p[0..4].try_into().unwrap());
            let ts = p[4..]
                .chunks(8)
                .map(|ch| u64::from_le_bytes(ch.try_into().unwrap()))
                .collect();
            Ok((b_pid, ts, tl0, tl1))
        })();
        let st = sys::waitpid(a_pid).ok().map(sys::exit_code);
        match r {
            Ok((b_pid, ts, tl0, tl1)) if st == Some(0) => Ok((a_pid, b_pid, ts, tl0, tl1, t3)),
            Ok(_) => bail!("S19: setup process exited with status {st:?}"),
            Err(e) => Err(e),
        }
    })();

    let (_a_pid, b_pid, ts, tl0, tl1, t3) = match res {
        Ok(v) => v,
        Err(e) => {
            let _ = crate::cgroup::remove(&cg);
            cleanup_dirs(c, created);
            return Err(e);
        }
    };

    // ts = [a0, a1, n0, n1, n2, r1, b0, b1, b2, ex]
    let (a0, a1, n0, n1, n2, r1, b0, b1, b2, ex) = (
        ts[0], ts[1], ts[2], ts[3], ts[4], ts[5], ts[6], ts[7], ts[8], ts[9],
    );
    let d = |a: u64, b: u64| b.saturating_sub(a);
    let timings: Vec<(String, u64)> = timing::PHASES
        .iter()
        .zip([
            d(t0, t1),
            d(t1, t2),
            d(t3, a0),
            d(a0, a1),
            d(tl0, tl1),
            d(n0, n1),
            d(n1, n2),
            d(n2, r1),
            d(r1, b0),
            d(b0, b1),
            d(b1, b2),
            d(b2, ex),
            d(t0, ex),
        ])
        .map(|(k, v)| (k.to_string(), v))
        .collect();

    let state = State {
        name: c.name.clone(),
        pid: b_pid,
        pid_start: sys::proc_start_time(b_pid).unwrap_or(0),
        image: man.reference(),
        image_dir: img_dir,
        ips: c.net.addrs().iter().map(|i| i.to_string()).collect(),
        cgroup: cg.clone(),
        hostname: c.hostname.clone(),
        ephemeral: c.ephemeral,
        firewall,
        started_unix: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        timings: timings.clone(),
    };
    if let Err(e) = state.save().step(20, "write state") {
        let _ = crate::cgroup::remove(&cg);
        cleanup_dirs(c, created);
        return Err(e);
    }
    println!(
        "{} started: pid={} ips={} image={} runtime={:.2}ms",
        c.name,
        b_pid,
        state.ips.join(","),
        state.image,
        d(t0, ex) as f64 / 1000.0
    );
    if show_timing {
        timing::print(&c.name, &timings);
    }
    Ok(())
}

/// Process A. Returns Err with a step-tagged message on failure (sent to P by the caller).
fn run_a(
    c: &CellConfig,
    l: &Layout,
    firewall: bool,
    p2a: RawFd,
    a2p: RawFd,
    exe: &OwnedFd,
    cfg: &OwnedFd,
) -> Result<()> {
    expect(p2a, b'G', SYNC_TIMEOUT_MS).step(5, "wait for go")?;
    let a0 = now_us();
    sys::unshare(
        libc::CLONE_NEWNS
            | libc::CLONE_NEWUTS
            | libc::CLONE_NEWIPC
            | libc::CLONE_NEWNET
            | libc::CLONE_NEWCGROUP,
    )
    .step(6, "unshare namespaces")?;
    crate::netlink::pre_link_sysctls().step(8, "network sysctls")?;
    let a1 = now_us();
    send(a2p, b'N', &[]).step(6, "signal ns-ready")?;
    expect(p2a, b'L', SYNC_TIMEOUT_MS).step(7, "wait for link")?;
    let n0 = now_us();
    crate::netlink::configure(&c.net).step(8, "configure network")?;
    let n1 = now_us();
    if firewall {
        crate::firewall::load(&c.net.allow).step(8, "load nftables firewall")?;
    }
    let n2 = now_us();
    sys::sethostname(&c.hostname).step(9, "sethostname")?;
    rootfs::prepare(l).step(10, "build rootfs")?;
    rootfs::user_mounts(l).step(11, "user mounts")?;
    let r1 = now_us();

    let (a2b_r, a2b_w) = sys::pipe().step(12, "sync pipe")?;
    let (b2a_r, b2a_w) = sys::pipe().step(12, "sync pipe")?;
    // The pid namespace is unshared last: the first child forked afterwards becomes its PID 1,
    // so helpers such as nft must run before this point.
    sys::unshare(libc::CLONE_NEWPID).step(12, "unshare pid namespace")?;
    let b = sys::fork().step(12, "fork init")?;
    if b == 0 {
        drop(a2b_w);
        drop(b2a_r);
        let b2a = sys::dup_high(b2a_w.as_raw_fd()).unwrap_or(b2a_w.as_raw_fd());
        let err = run_b(l, a2b_r.as_raw_fd(), b2a, exe, cfg);
        let _ = send(b2a, b'E', format!("{err:#}").as_bytes());
        unsafe { libc::_exit(1) };
    }
    drop(a2b_r);
    drop(b2a_w);
    expect(b2a_r.as_raw_fd(), b'U', SYNC_TIMEOUT_MS).step(15, "wait for user namespace")?;
    let map = format!("0 {ID_BASE} {ID_RANGE}\n");
    sys::write_file(&PathBuf::from(format!("/proc/{b}/uid_map")), &map)
        .step(16, "write uid_map")?;
    sys::write_file(&PathBuf::from(format!("/proc/{b}/gid_map")), &map)
        .step(16, "write gid_map")?;
    send(a2b_w.as_raw_fd(), b'M', &[]).step(16, "signal maps-written")?;
    let t =
        expect(b2a_r.as_raw_fd(), b'T', SYNC_TIMEOUT_MS).step(17, "wait for init credentials")?;
    if t.len() != 24 {
        bail!("S17: protocol error: bad timing payload");
    }
    // Exec success closes B's CLOEXEC end: EOF. Failure arrives as an 'E' message.
    match recv(b2a_r.as_raw_fd(), SYNC_TIMEOUT_MS) {
        Err(e) if is_io_kind(&e, std::io::ErrorKind::UnexpectedEof) => {}
        Err(e) => return Err(e.context("S18: exec init")),
        Ok((tag, _)) => bail!("S18: protocol error: unexpected '{}'", tag as char),
    }
    let ex = now_us();
    let mut p = Vec::with_capacity(84);
    p.extend_from_slice(&b.to_le_bytes());
    for v in [a0, a1, n0, n1, n2, r1] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    p.extend_from_slice(&t);
    p.extend_from_slice(&ex.to_le_bytes());
    send(a2p, b'P', &p).step(19, "report pid")?;
    Ok(())
}

/// Process B (PID 1 of the new pid namespace). Only returns on failure.
fn run_b(l: &Layout, a2b: RawFd, b2a: RawFd, exe: &OwnedFd, cfg: &OwnedFd) -> anyhow::Error {
    let r = (|| -> Result<std::io::Error> {
        let b0 = now_us();
        // Detach from the caller's terminal/session.
        unsafe { libc::setsid() };
        // Own mount namespace (still owned by the init userns): pivot_root re-roots every process
        // of a mount namespace, and A must keep the host view to write the id maps of B.
        sys::unshare(libc::CLONE_NEWNS).step(13, "unshare mount namespace")?;
        rootfs::mount_proc(&l.root).step(13, "mount /proc")?;
        rootfs::pivot(&l.root).step(14, "pivot_root")?;
        let b1 = now_us();
        // Same open-files limit Docker gives containers by default (fair comparison).
        let nofile = libc::rlimit {
            rlim_cur: 1_048_576,
            rlim_max: 1_048_576,
        };
        sys::cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &nofile) })
            .step(15, "setrlimit NOFILE")?;
        sys::unshare(libc::CLONE_NEWUSER).step(15, "unshare user namespace")?;
        send(b2a, b'U', &[]).step(15, "signal userns-ready")?;
        expect(a2b, b'M', SYNC_TIMEOUT_MS).step(16, "wait for id maps")?;
        sys::become_root_in_userns().step(17, "setresuid/setresgid 0")?;
        sys::no_new_privs().step(17, "PR_SET_NO_NEW_PRIVS")?;
        let b2 = now_us();
        let mut t = Vec::with_capacity(24);
        for v in [b0, b1, b2] {
            t.extend_from_slice(&v.to_le_bytes());
        }
        send(b2a, b'T', &t).step(17, "send timings")?;
        // fds: 0-2 -> /dev/null, 3 -> init config; everything else close-on-exec.
        let cfg_hi = sys::dup_high(cfg.as_raw_fd()).step(17, "dup config fd")?;
        let exe_hi = sys::dup_high(exe.as_raw_fd()).step(17, "dup exe fd")?;
        let null =
            sys::open_path(Path::new("/dev/null"), libc::O_RDWR).step(17, "open /dev/null")?;
        for i in 0..3 {
            sys::dup2(null.as_raw_fd(), i).step(17, "dup2 stdio")?;
        }
        sys::dup2(cfg_hi, 3).step(17, "dup2 config fd")?;
        sys::cloexec_from(4).step(17, "close_range")?;
        let env = vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin".to_string()];
        Ok(sys::execveat_empty(exe_hi, &["cell", "__init"], &env))
    })();
    match r {
        Ok(io) => anyhow::Error::new(io).context("S18: execveat cell __init"),
        Err(e) => e,
    }
}
