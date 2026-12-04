//! `cell down`, `ps`, `exec`, `logs`.

use crate::paths::{cell_dir, run_dir};
use crate::state::State;
use crate::sys;
use anyhow::{bail, Context, Result};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

fn wait_dead(s: &State, timeout: Duration) -> bool {
    let start = Instant::now();
    while s.alive() {
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

pub fn down(names: &[String]) -> Result<i32> {
    let mut failed = 0;
    for n in names {
        if let Err(e) = down_one(n) {
            eprintln!("cell: {n}: {e:#}");
            failed += 1;
        }
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

fn down_one(name: &str) -> Result<()> {
    let s = State::load(name)?.with_context(|| format!("cell {name:?} not found"))?;
    // Keep a handle on the cell netns so its link can be removed after the processes exit.
    let netns = if s.alive() {
        sys::open_path(
            Path::new(&format!("/proc/{}/ns/net", s.pid)),
            libc::O_RDONLY,
        )
        .ok()
    } else {
        None
    };
    if s.alive() {
        let _ = sys::kill(s.pid, libc::SIGTERM);
        if !wait_dead(&s, Duration::from_secs(15)) {
            eprintln!("{name}: init did not exit within 15s, sending SIGKILL");
            crate::cgroup::kill_all(&s.cgroup);
            if !wait_dead(&s, Duration::from_secs(5)) {
                bail!("pid {} did not exit", s.pid);
            }
        }
    }
    crate::cgroup::remove(&s.cgroup)?;
    if let Some(fd) = netns {
        if let Err(e) = crate::netlink::delete_cell_link(fd.as_raw_fd()) {
            eprintln!("{name}: warning: {e:#}");
        }
    }
    let dir = cell_dir(name);
    if s.ephemeral {
        for d in ["var-upper", "var-work"] {
            let p = dir.join(d);
            if p.exists() {
                std::fs::remove_dir_all(&p).with_context(|| format!("remove {}", p.display()))?;
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir.join("gen-etc"));
    std::fs::remove_file(State::path(name)).context("remove state.json")?;
    let rd = run_dir(name);
    if rd.exists() {
        std::fs::remove_dir_all(&rd).with_context(|| format!("remove {}", rd.display()))?;
    }
    if s.ephemeral {
        let _ = std::fs::remove_dir(&dir);
    }
    // Verify nothing is left behind.
    let mi = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    if mi.contains(rd.to_str().unwrap_or("/run/cell/")) {
        bail!("mount under {} still present", rd.display());
    }
    if s.cgroup.exists() {
        bail!("cgroup {} still present", s.cgroup.display());
    }
    println!("{name} stopped");
    Ok(())
}

fn fmt_uptime(secs: u64) -> String {
    match secs {
        s if s >= 86400 => format!("{}d{}h", s / 86400, s % 86400 / 3600),
        s if s >= 3600 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        s if s >= 60 => format!("{}m{}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

pub fn ps() -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    println!(
        "{:<16} {:>8} {:<8} {:<28} {:<10} IPS",
        "NAME", "PID", "STATUS", "IMAGE", "UPTIME"
    );
    for s in State::all()? {
        let (status, up) = if s.alive() {
            ("running", fmt_uptime(now.saturating_sub(s.started_unix)))
        } else {
            ("dead", "-".to_string())
        };
        println!(
            "{:<16} {:>8} {:<8} {:<28} {:<10} {}",
            s.name,
            s.pid,
            status,
            s.image,
            up,
            s.ips.join(",")
        );
    }
    Ok(())
}

pub fn exec(name: &str, cmd: &[String]) -> Result<i32> {
    let s = State::load(name)?.with_context(|| format!("cell {name:?} not found"))?;
    if !s.alive() {
        bail!("cell {name:?} is not running");
    }
    let order = [
        ("cgroup", libc::CLONE_NEWCGROUP),
        ("ipc", libc::CLONE_NEWIPC),
        ("uts", libc::CLONE_NEWUTS),
        ("net", libc::CLONE_NEWNET),
        ("pid", libc::CLONE_NEWPID),
        ("mnt", libc::CLONE_NEWNS),
        ("user", libc::CLONE_NEWUSER),
    ];
    let fds = order
        .iter()
        .map(|(ns, _)| {
            sys::open_path(
                Path::new(&format!("/proc/{}/ns/{ns}", s.pid)),
                libc::O_RDONLY,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    crate::cgroup::add_proc(&s.cgroup, std::process::id() as i32).context("join cell cgroup")?;
    // Raising the hard limit needs CAP_SYS_RESOURCE in the host user namespace: do it before setns.
    let nofile = libc::rlimit {
        rlim_cur: 1_048_576,
        rlim_max: 1_048_576,
    };
    sys::cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &nofile) })
        .context("setrlimit NOFILE")?;
    // Namespaces owned by the init user namespace first, the cell's user namespace last.
    for ((ns, flag), fd) in order.iter().zip(&fds) {
        sys::setns(fd.as_raw_fd(), *flag).with_context(|| format!("setns {ns}"))?;
    }
    std::env::set_current_dir("/").context("chdir /")?;
    let pid = sys::fork()?;
    if pid == 0 {
        let err = (|| -> Result<std::convert::Infallible> {
            sys::become_root_in_userns().context("setresuid 0")?;
            sys::no_new_privs()?;
            let mut c = std::process::Command::new(&cmd[0]);
            c.args(&cmd[1..]).env_clear();
            c.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin")
                .env("HOME", "/root");
            if let Ok(t) = std::env::var("TERM") {
                c.env("TERM", t);
            }
            use std::os::unix::process::CommandExt;
            Err(c.exec()).with_context(|| format!("exec {}", cmd[0]))
        })();
        let Err(e) = err;
        eprintln!("cell: error: {e:#}");
        unsafe { libc::_exit(127) };
    }
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let st = sys::waitpid(pid)?;
    Ok(sys::exit_code(st))
}

pub fn logs(name: &str, proc_id: Option<&str>) -> Result<()> {
    let dir = cell_dir(name).join("var-upper/log/cell");
    if !dir.is_dir() {
        bail!("no logs for cell {name:?} ({} not found)", dir.display());
    }
    let mut files: Vec<_> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| e.path())
        .collect();
    files.sort();
    if let Some(p) = proc_id {
        let f = dir.join(format!("{p}.log"));
        let data = std::fs::read(&f).with_context(|| format!("no log for proc {p:?}"))?;
        use std::io::Write;
        std::io::stdout().write_all(&data)?;
        return Ok(());
    }
    for f in files {
        println!(
            "==> {} <==",
            f.file_name().unwrap_or_default().to_string_lossy()
        );
        print!("{}", String::from_utf8_lossy(&std::fs::read(&f)?));
    }
    Ok(())
}
