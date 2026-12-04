//! cgroup v2 handling: each cell lives in /sys/fs/cgroup/cell/<name>.

use crate::config::CellConfig;
use crate::paths::{cgroup_dir, CGROUP_PARENT};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];

fn enable_controllers(dir: &Path) -> Result<()> {
    let ctl = dir.join("cgroup.subtree_control");
    let cur = std::fs::read_to_string(&ctl).with_context(|| format!("read {}", ctl.display()))?;
    let have: Vec<&str> = cur.split_whitespace().collect();
    let missing: Vec<String> = CONTROLLERS
        .iter()
        .filter(|c| !have.contains(c))
        .map(|c| format!("+{c}"))
        .collect();
    if !missing.is_empty() {
        crate::sys::write_file(&ctl, &missing.join(" "))?;
    }
    Ok(())
}

/// Create /sys/fs/cgroup/cell with cpu, memory and pids delegated to children.
pub fn ensure_parent() -> Result<()> {
    enable_controllers(Path::new("/sys/fs/cgroup"))?;
    let parent = Path::new(CGROUP_PARENT);
    if !parent.exists() {
        std::fs::create_dir(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    enable_controllers(parent)
}

pub fn create(cell: &CellConfig) -> Result<PathBuf> {
    ensure_parent()?;
    let d = cgroup_dir(&cell.name);
    if d.exists() && std::fs::remove_dir(&d).is_err() {
        bail!("cgroup {} already exists and is in use", d.display());
    }
    std::fs::create_dir(&d).with_context(|| format!("mkdir {}", d.display()))?;
    if let Some(c) = &cell.cpu_max {
        crate::sys::write_file(&d.join("cpu.max"), c)?;
    }
    if let Some(m) = cell.memory_max {
        crate::sys::write_file(&d.join("memory.max"), &m.to_string())?;
        // Only present when swap accounting is enabled.
        let swap = d.join("memory.swap.max");
        if swap.exists() {
            crate::sys::write_file(&swap, "0")?;
        }
    }
    if let Some(p) = cell.pids_max {
        crate::sys::write_file(&d.join("pids.max"), &p.to_string())?;
    }
    Ok(d)
}

pub fn add_proc(dir: &Path, pid: i32) -> Result<()> {
    crate::sys::write_file(&dir.join("cgroup.procs"), &pid.to_string())
}

fn populated(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("cgroup.events"))
        .map(|s| s.lines().any(|l| l == "populated 1"))
        .unwrap_or(false)
}

/// Kill every process in the cgroup (cgroup.kill, Linux 5.14+).
pub fn kill_all(dir: &Path) {
    let _ = std::fs::write(dir.join("cgroup.kill"), "1");
}

/// Wait until the cgroup has no processes left.
pub fn wait_empty(dir: &Path, timeout: Duration) -> bool {
    let start = Instant::now();
    while populated(dir) {
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Kill remaining processes and remove the cgroup. Idempotent.
pub fn remove(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    if populated(dir) {
        kill_all(dir);
        if !wait_empty(dir, Duration::from_secs(5)) {
            bail!("processes in {} did not exit", dir.display());
        }
    }
    let start = Instant::now();
    loop {
        match std::fs::remove_dir(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e)
                if start.elapsed() < Duration::from_secs(2)
                    && e.raw_os_error() == Some(libc::EBUSY) =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(e).with_context(|| format!("rmdir {}", dir.display())),
        }
    }
}
