//! `manifest.json` (schema 1), produced by cell-build.sh.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub name: String,
    pub id: String,
    pub created: String,
    pub base: Base,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub procs: Vec<Proc>,
    pub layer: Layer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Base {
    pub os: String,
    pub version_id: String,
    pub major: u32,
    pub kernel_built_on: String,
    pub rpm_set_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proc {
    pub id: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layer {
    pub file: String,
    pub sha256: String,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Manifest> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let m: Manifest =
            serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        m.validate()
            .with_context(|| format!("invalid manifest {}", path.display()))?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            bail!("unsupported manifest schema {}", self.schema);
        }
        if !crate::config::valid_name(&self.name) {
            bail!("invalid image name {:?}", self.name);
        }
        match self.id.strip_prefix("sha256:") {
            Some(h) if is_hex64(h) => {}
            _ => bail!("id must be sha256:<64 lowercase hex>"),
        }
        if !is_hex64(&self.layer.sha256) {
            bail!("layer.sha256 must be 64 lowercase hex chars");
        }
        if self.layer.file.is_empty() || self.layer.file.contains('/') {
            bail!("layer.file must be a plain file name");
        }
        if self.procs.is_empty() {
            bail!("at least one proc is required");
        }
        let mut ids = HashSet::new();
        for p in &self.procs {
            if !crate::config::valid_name(&p.id) {
                bail!("invalid proc id {:?}", p.id);
            }
            if !ids.insert(&p.id) {
                bail!("duplicate proc id {:?}", p.id);
            }
            match p.argv.first() {
                Some(a) if a.starts_with('/') => {}
                _ => bail!("proc {:?}: argv[0] must be an absolute path", p.id),
            }
        }
        for e in &self.env {
            if !e.contains('=') || e.starts_with('=') {
                bail!("invalid env entry {e:?}");
            }
        }
        Ok(())
    }

    /// First 12 hex chars of the image id.
    pub fn id12(&self) -> &str {
        &self.id["sha256:".len().."sha256:".len() + 12]
    }

    pub fn reference(&self) -> String {
        format!("{}@{}", self.name, self.id12())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample() -> Manifest {
        serde_json::from_str(&format!(
            r#"{{"schema":1,"name":"nginx-node","id":"sha256:{h}","created":"2026-12-02T18:00:00Z",
            "base":{{"os":"almalinux","version_id":"9.9","major":9,"kernel_built_on":"5.14.0","rpm_set_sha256":"{h}"}},
            "packages":["nginx-1.20.1"],"env":["NODE_ENV=production"],
            "procs":[{{"id":"node","argv":["/usr/bin/node","/app/app.js"]}},{{"id":"nginx","argv":["/usr/sbin/nginx","-g","daemon off;"]}}],
            "layer":{{"file":"image.tar.zst","sha256":"{h}"}}}}"#,
            h = "3f9c".repeat(16)
        ))
        .unwrap()
    }

    #[test]
    fn valid_sample() {
        let m = sample();
        m.validate().unwrap();
        assert_eq!(m.id12(), "3f9c3f9c3f9c");
        assert_eq!(m.reference(), "nginx-node@3f9c3f9c3f9c");
        assert_eq!(m.procs[1].argv[2], "daemon off;");
    }

    #[test]
    fn rejects_bad_fields() {
        let mut m = sample();
        m.schema = 2;
        assert!(m.validate().is_err());
        let mut m = sample();
        m.procs.clear();
        assert!(m.validate().is_err());
        let mut m = sample();
        m.procs[1].id = "node".into();
        assert!(m.validate().is_err());
        let mut m = sample();
        m.layer.sha256 = "xyz".into();
        assert!(m.validate().is_err());
        let mut m = sample();
        m.procs[0].argv[0] = "node".into();
        assert!(m.validate().is_err());
    }
}
