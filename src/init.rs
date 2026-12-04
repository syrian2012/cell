//! `cell __init`: PID 1 inside a cell.
//! Single-threaded; signals via signalfd; per-proc restart with exponential backoff.

use crate::manifest::Proc;
use crate::sys::cstr;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;

#[derive(Debug, Serialize, Deserialize)]
pub struct InitConfig {
    pub procs: Vec<Proc>,
    pub env: Vec<String>,
    pub hostname: String,
}

const LOG_DIR: &str = "/var/log/cell";
const BACKOFF_MIN_MS: u64 = 100;
const BACKOFF_MAX_MS: u64 = 5_000;
const STABLE_MS: u64 = 30_000;
const SHUTDOWN_GRACE_MS: u64 = 10_000;

struct Slot {
    id: String,
    argv: Vec<CString>,
    log: CString,
    pid: libc::pid_t,
    started_ms: u64,
    backoff_ms: u64,
    restart_at: Option<u64>,
}

fn now_ms() -> u64 {
    crate::timing::now_us() / 1000
}

fn log(msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{LOG_DIR}/init.log"))
    {
        let _ = writeln!(f, "[{:.3}] {msg}", crate::timing::now_us() as f64 / 1e6);
    }
}

pub fn main() -> i32 {
    match run() {
        Ok(code) => code,
        Err(e) => {
            log(&format!("fatal: {e:#}"));
            1
        }
    }
}

fn run() -> anyhow::Result<i32> {
    use anyhow::Context;
    // The config arrives on fd 3. Reject a missing or non-JSON fd 3.
    if unsafe { libc::fcntl(3, libc::F_GETFD) } == -1 {
        anyhow::bail!("no configuration on fd 3");
    }
    let mut text = String::new();
    let mut f = unsafe { std::fs::File::from_raw_fd(3) };
    f.read_to_string(&mut text)
        .context("read config from fd 3")?;
    drop(f);
    let cfg: InitConfig = serde_json::from_str(&text).context("parse init config")?;
    if cfg.procs.is_empty() {
        anyhow::bail!("no procs to run");
    }
    std::fs::create_dir_all(LOG_DIR).ok();

    // Signals: blocked and consumed through a signalfd.
    let sfd = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK)
    };
    if sfd < 0 {
        anyhow::bail!("signalfd: {}", std::io::Error::last_os_error());
    }

    let mut env: Vec<String> = vec![
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin".into(),
        "HOME=/root".into(),
        format!("HOSTNAME={}", cfg.hostname),
    ];
    for e in &cfg.env {
        let key = e.split('=').next().unwrap_or("");
        env.retain(|x| x.split('=').next() != Some(key));
        env.push(e.clone());
    }
    let env_c: Vec<CString> = env.iter().map(cstr).collect();
    let mut envp: Vec<*const libc::c_char> = env_c.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());

    let mut slots: Vec<Slot> = cfg
        .procs
        .iter()
        .map(|p| Slot {
            id: p.id.clone(),
            argv: p.argv.iter().map(cstr).collect(),
            log: cstr(format!("{LOG_DIR}/{}.log", p.id)),
            pid: 0,
            started_ms: 0,
            backoff_ms: BACKOFF_MIN_MS,
            restart_at: None,
        })
        .collect();
    let null = cstr("/dev/null");

    for s in slots.iter_mut() {
        spawn(s, &envp, &null);
    }
    let _ = std::fs::write("/run/cell-ready", b"");
    log(&format!("started {} proc(s)", slots.len()));

    let mut shutdown_deadline: Option<u64> = None;
    loop {
        let now = now_ms();
        let next = match shutdown_deadline {
            Some(d) => Some(d),
            None => slots.iter().filter_map(|s| s.restart_at).min(),
        };
        let timeout = next
            .map(|t| t.saturating_sub(now).min(i32::MAX as u64) as i32)
            .unwrap_or(-1);
        let mut pfd = libc::pollfd {
            fd: sfd,
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut pfd, 1, timeout) };

        let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
        let sz = std::mem::size_of::<libc::signalfd_siginfo>();
        while unsafe { libc::read(sfd, &mut info as *mut _ as *mut libc::c_void, sz) }
            == sz as isize
        {
            match info.ssi_signo as i32 {
                libc::SIGCHLD => reap(&mut slots, shutdown_deadline.is_some()),
                libc::SIGTERM | libc::SIGINT if shutdown_deadline.is_none() => {
                    log("shutdown requested");
                    for s in slots.iter_mut() {
                        s.restart_at = None;
                        if s.pid > 0 {
                            unsafe {
                                libc::kill(-s.pid, libc::SIGTERM);
                                libc::kill(s.pid, libc::SIGTERM);
                            }
                        }
                    }
                    shutdown_deadline = Some(now_ms() + SHUTDOWN_GRACE_MS);
                }
                _ => {}
            }
        }
        // Signals may coalesce; reap anything pending regardless.
        reap(&mut slots, shutdown_deadline.is_some());

        let now = now_ms();
        if let Some(deadline) = shutdown_deadline {
            let none_left = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } == -1;
            if none_left {
                log("all processes exited");
                return Ok(0);
            }
            if now >= deadline {
                log("grace period over, sending SIGKILL");
                unsafe { libc::kill(-1, libc::SIGKILL) };
                while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 {}
                return Ok(0);
            }
        } else {
            for s in slots.iter_mut() {
                if s.restart_at.is_some_and(|t| t <= now) {
                    s.restart_at = None;
                    spawn(s, &envp, &null);
                }
            }
        }
    }
}

fn reap(slots: &mut [Slot], shutting_down: bool) {
    loop {
        let mut st = 0;
        let pid = unsafe { libc::waitpid(-1, &mut st, libc::WNOHANG) };
        if pid <= 0 {
            return;
        }
        if let Some(s) = slots.iter_mut().find(|s| s.pid == pid) {
            // Each proc leads its own process group (setsid). Kill what is left of the group
            // (e.g. nginx workers of a dead master) so the restarted proc can bind its ports.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            s.pid = 0;
            let now = now_ms();
            if shutting_down {
                log(&format!("{} exited (status {st:#x})", s.id));
                continue;
            }
            if now.saturating_sub(s.started_ms) >= STABLE_MS {
                s.backoff_ms = BACKOFF_MIN_MS;
            }
            let delay = s.backoff_ms;
            s.backoff_ms = (s.backoff_ms * 2).min(BACKOFF_MAX_MS);
            s.restart_at = Some(now + delay);
            log(&format!(
                "{} exited (status {st:#x}), restarting in {delay}ms",
                s.id
            ));
        }
    }
}

fn spawn(s: &mut Slot, envp: &[*const libc::c_char], null: &CString) {
    let mut argv: Vec<*const libc::c_char> = s.argv.iter().map(|c| c.as_ptr()).collect();
    argv.push(std::ptr::null());
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            libc::setsid();
            let fd = libc::open(
                s.log.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC,
                0o640,
            );
            if fd >= 0 {
                libc::dup2(fd, 1);
                libc::dup2(fd, 2);
            }
            let n = libc::open(null.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if n >= 0 {
                libc::dup2(n, 0);
            }
            libc::execve(argv[0], argv.as_ptr(), envp.as_ptr());
            let msg = b"cell init: execve failed\n";
            libc::write(2, msg.as_ptr() as *const libc::c_void, msg.len());
            libc::_exit(127);
        }
    }
    if pid < 0 {
        log(&format!(
            "fork for {} failed: {}",
            s.id,
            std::io::Error::last_os_error()
        ));
        s.restart_at = Some(now_ms() + s.backoff_ms);
        return;
    }
    s.pid = pid;
    s.started_ms = now_ms();
}
