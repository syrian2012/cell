//! Per-cell runtime state: /var/lib/cell/cells/<c>/state.json.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub name: String,
    /// Host PID of the cell's init (PID 1 inside the cell).
    pub pid: i32,
    /// /proc/<pid>/stat starttime, to detect PID reuse.
    pub pid_start: u64,
    pub image: String,
    pub image_dir: PathBuf,
    pub ips: Vec<String>,
    pub cgroup: PathBuf,
    pub hostname: String,
    pub ephemeral: bool,
    pub firewall: bool,
    pub started_unix: u64,
    pub timings: Vec<(String, u64)>,
}

impl State {
    pub fn path(name: &str) -> PathBuf {
        crate::paths::cell_dir(name).join("state.json")
    }

    pub fn load(name: &str) -> Result<Option<State>> {
        let p = Self::path(name);
        match std::fs::read_to_string(&p) {
            Ok(t) => Ok(Some(
                serde_json::from_str(&t).with_context(|| format!("parse {}", p.display()))?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
        }
    }

    /// Atomic write (temp file + rename).
    pub fn save(&self) -> Result<()> {
        let p = Self::path(&self.name);
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)
            .with_context(|| format!("write {}", tmp.display()))?;
        std::fs::rename(&tmp, &p).with_context(|| format!("rename {}", p.display()))?;
        Ok(())
    }

    pub fn alive(&self) -> bool {
        crate::sys::alive(self.pid, self.pid_start)
    }

    /// All cells that have a state file, sorted by name.
    pub fn all() -> Result<Vec<State>> {
        let mut out = Vec::new();
        let rd = match std::fs::read_dir(crate::paths::CELLS) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e).context("read cells directory"),
        };
        for ent in rd {
            let name = ent?.file_name().to_string_lossy().into_owned();
            if let Some(s) = State::load(&name)? {
                out.push(s);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }
}
