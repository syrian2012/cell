//! `cells.yaml` parsing and validation.
//! Pure parsing lives here; checks against the live host are in `up::validate_env`.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    version: u32,
    cells: BTreeMap<String, RawCell>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCell {
    image: String,
    hostname: Option<String>,
    #[serde(default)]
    resources: RawResources,
    #[serde(default)]
    mounts: Vec<String>,
    net: RawNet,
    #[serde(default)]
    ephemeral: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawResources {
    cpus: Option<f64>,
    memory: Option<SizeVal>,
    pids: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SizeVal {
    Num(u64),
    Str(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNet {
    parent: String,
    ipv4: Option<RawAddr>,
    ipv6: Option<RawAddr>,
    #[serde(default)]
    dns: Vec<String>,
    #[serde(default)]
    allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAddr {
    address: String,
    gateway: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CellConfig {
    pub name: String,
    pub image: String,
    pub hostname: String,
    pub cpu_max: Option<String>,
    pub memory_max: Option<u64>,
    pub pids_max: Option<u64>,
    pub mounts: Vec<MountSpec>,
    pub net: NetConfig,
    pub ephemeral: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MountSpec {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub rw: bool,
}

#[derive(Debug, Clone)]
pub struct NetConfig {
    pub parent: String,
    pub v4: Option<V4>,
    pub v6: Option<V6>,
    pub dns: Vec<IpAddr>,
    pub allow: Vec<Allow>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct V4 {
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Option<Ipv4Addr>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct V6 {
    pub addr: Ipv6Addr,
    pub prefix: u8,
    pub gateway: Option<Ipv6Addr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Proto {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Allow {
    pub proto: Proto,
    pub port: u16,
}

impl NetConfig {
    pub fn addrs(&self) -> Vec<IpAddr> {
        let mut v = Vec::new();
        if let Some(a) = self.v4 {
            v.push(IpAddr::V4(a.addr));
        }
        if let Some(a) = self.v6 {
            v.push(IpAddr::V6(a.addr));
        }
        v
    }
}

pub fn load(path: &Path) -> Result<Vec<CellConfig>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let abs = std::path::absolute(path).with_context(|| format!("resolve {}", path.display()))?;
    let base = abs.parent().unwrap_or(Path::new("/"));
    parse_str(&text, base).with_context(|| format!("invalid {}", path.display()))
}

pub fn parse_str(text: &str, base: &Path) -> Result<Vec<CellConfig>> {
    let raw: RawFile = serde_yaml_ng::from_str(text).context("parse YAML")?;
    if raw.version != 1 {
        bail!(
            "unsupported cells.yaml version {} (only 1 is supported)",
            raw.version
        );
    }
    if raw.cells.is_empty() {
        bail!("no cells defined");
    }
    let mut out = Vec::new();
    let mut seen_ips = HashSet::new();
    for (name, rc) in raw.cells {
        let c = parse_cell(&name, rc, base).with_context(|| format!("cell {name:?}"))?;
        for ip in c.net.addrs() {
            if !seen_ips.insert(ip) {
                bail!("cell {name:?}: address {ip} is used by another cell in this file");
            }
        }
        out.push(c);
    }
    Ok(out)
}

pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

fn valid_hostname(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 64
        && h.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && l.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
}

fn parse_cell(name: &str, rc: RawCell, base: &Path) -> Result<CellConfig> {
    if !valid_name(name) {
        bail!("invalid cell name (use [a-z0-9][a-z0-9_-], max 32 chars)");
    }
    if rc.image.trim().is_empty() {
        bail!("image must not be empty");
    }
    let hostname = rc.hostname.unwrap_or_else(|| name.to_string());
    if !valid_hostname(&hostname) {
        bail!("invalid hostname {hostname:?}");
    }
    let cpu_max = match rc.resources.cpus {
        None => None,
        Some(c) if c > 0.0 && c <= 1024.0 => {
            Some(format!("{} 100000", (c * 100_000.0).round() as u64))
        }
        Some(c) => bail!("resources.cpus must be > 0 (got {c})"),
    };
    let memory_max = match rc.resources.memory {
        None => None,
        Some(SizeVal::Num(n)) => Some(n),
        Some(SizeVal::Str(s)) => Some(parse_size(&s)?),
    };
    if memory_max == Some(0) || rc.resources.pids == Some(0) {
        bail!("resources.memory and resources.pids must be > 0");
    }
    let mounts = rc
        .mounts
        .iter()
        .map(|m| parse_mount(m, base))
        .collect::<Result<Vec<_>>>()?;
    let net = parse_net(rc.net)?;
    Ok(CellConfig {
        name: name.to_string(),
        image: rc.image,
        hostname,
        cpu_max,
        memory_max,
        pids_max: rc.resources.pids,
        mounts,
        net,
        ephemeral: rc.ephemeral,
    })
}

/// "512M" -> 536870912. Binary multiples; accepts K/M/G/T with optional "i"/"B".
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim();
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        bail!("invalid size {s:?}");
    }
    let n: u64 = digits
        .parse()
        .with_context(|| format!("invalid size {s:?}"))?;
    let unit = t[digits.len()..].trim().to_ascii_uppercase();
    let mult: u64 = match unit.trim_end_matches('B').trim_end_matches('I') {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        "T" => 1 << 40,
        _ => bail!("invalid size unit in {s:?}"),
    };
    n.checked_mul(mult)
        .with_context(|| format!("size {s:?} overflows"))
}

fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

fn parse_mount(s: &str, base: &Path) -> Result<MountSpec> {
    let parts: Vec<&str> = s.split(':').collect();
    let (src, dst, opt) = match parts.as_slice() {
        [a, b] => (*a, *b, "ro"),
        [a, b, o] => (*a, *b, *o),
        _ => bail!("mount {s:?}: expected src:dst[:ro|rw]"),
    };
    let rw = match opt {
        "ro" => false,
        "rw" => true,
        _ => bail!("mount {s:?}: option must be ro or rw"),
    };
    if src.is_empty() || dst.is_empty() {
        bail!("mount {s:?}: empty source or target");
    }
    let dstp = Path::new(dst);
    if !dstp.is_absolute() || dstp.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("mount {s:?}: target must be an absolute path without '..'");
    }
    let dst = normalize(dstp);
    let first = dst
        .components()
        .nth(1)
        .map(|c| c.as_os_str().to_string_lossy().into_owned());
    match first.as_deref() {
        None => bail!("mount {s:?}: cannot mount over /"),
        Some("proc" | "dev" | "sys" | "bin" | "sbin" | "lib" | "lib64")
            if dst.components().count() == 2 =>
        {
            bail!("mount {s:?}: target {} is reserved", dst.display())
        }
        Some("proc" | "sys") => bail!(
            "mount {s:?}: target under /{} is not allowed",
            first.unwrap()
        ),
        _ => {}
    }
    let srcp = Path::new(src);
    let src = if srcp.is_absolute() {
        normalize(srcp)
    } else {
        normalize(&base.join(srcp))
    };
    Ok(MountSpec { src, dst, rw })
}

fn split_prefix(s: &str, max: u8) -> Result<(&str, u8)> {
    match s.split_once('/') {
        None => Ok((s, max)),
        Some((a, p)) => {
            let p: u8 = p
                .parse()
                .with_context(|| format!("invalid prefix in {s:?}"))?;
            if p > max {
                bail!("prefix /{p} out of range in {s:?}");
            }
            Ok((a, p))
        }
    }
}

fn parse_net(rn: RawNet) -> Result<NetConfig> {
    if rn.parent.is_empty() {
        bail!("net.parent must be set");
    }
    let v4 = match rn.ipv4 {
        None => None,
        Some(a) => {
            let (ip, prefix) = split_prefix(&a.address, 32)?;
            let addr: Ipv4Addr = ip
                .parse()
                .with_context(|| format!("invalid IPv4 address {:?}", a.address))?;
            let gateway = a
                .gateway
                .map(|g| {
                    g.parse::<Ipv4Addr>()
                        .with_context(|| format!("invalid IPv4 gateway {g:?}"))
                })
                .transpose()?;
            Some(V4 {
                addr,
                prefix,
                gateway,
            })
        }
    };
    let v6 = match rn.ipv6 {
        None => None,
        Some(a) => {
            let (ip, prefix) = split_prefix(&a.address, 128)?;
            let addr: Ipv6Addr = ip
                .parse()
                .with_context(|| format!("invalid IPv6 address {:?}", a.address))?;
            let gateway = a
                .gateway
                .map(|g| {
                    g.parse::<Ipv6Addr>()
                        .with_context(|| format!("invalid IPv6 gateway {g:?}"))
                })
                .transpose()?;
            Some(V6 {
                addr,
                prefix,
                gateway,
            })
        }
    };
    if v4.is_none() && v6.is_none() {
        bail!("net: at least one of ipv4 or ipv6 is required");
    }
    let dns = rn
        .dns
        .iter()
        .map(|d| {
            d.parse::<IpAddr>()
                .with_context(|| format!("invalid dns server {d:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut allow = Vec::new();
    for a in &rn.allow {
        allow.push(parse_allow(a)?);
    }
    allow.sort();
    allow.dedup();
    Ok(NetConfig {
        parent: rn.parent,
        v4,
        v6,
        dns,
        allow,
    })
}

pub fn parse_allow(s: &str) -> Result<Allow> {
    let (p, port) = s
        .split_once('/')
        .with_context(|| format!("allow {s:?}: expected tcp/<port> or udp/<port>"))?;
    let proto = match p {
        "tcp" => Proto::Tcp,
        "udp" => Proto::Udp,
        _ => bail!("allow {s:?}: protocol must be tcp or udp"),
    };
    let port: u16 = port
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .with_context(|| format!("allow {s:?}: port must be 1-65535"))?;
    Ok(Allow { proto, port })
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
version: 1
cells:
  web1:
    image: nginx-node
    hostname: web1
    resources:
      cpus: 2
      memory: 512M
      pids: 512
    mounts:
      - ./app:/app:ro
      - ./nginx.conf:/etc/nginx/nginx.conf
    net:
      parent: eth0
      ipv4: { address: 203.0.113.10/32, gateway: 203.0.113.1 }
      ipv6: { address: "2001:db8:10:20::10/64", gateway: "fe80::1" }
      dns: ["1.1.1.1", "2606:4700:4700::1111"]
      allow: ["tcp/80", "tcp/443"]
    ephemeral: true
"#;

    #[test]
    fn example_parses() {
        let c = parse_str(EXAMPLE, Path::new("/srv/bench")).unwrap();
        assert_eq!(c.len(), 1);
        let w = &c[0];
        assert_eq!(w.cpu_max.as_deref(), Some("200000 100000"));
        assert_eq!(w.memory_max, Some(536_870_912));
        assert_eq!(w.pids_max, Some(512));
        assert_eq!(
            w.mounts[0],
            MountSpec {
                src: "/srv/bench/app".into(),
                dst: "/app".into(),
                rw: false
            }
        );
        assert!(!w.mounts[1].rw, "mount defaults to ro");
        assert_eq!(w.net.v4.unwrap().prefix, 32);
        assert_eq!(w.net.v6.unwrap().gateway, Some("fe80::1".parse().unwrap()));
        assert_eq!(w.net.allow.len(), 2);
        assert!(w.ephemeral);
    }

    #[test]
    fn unknown_version() {
        let e =
            parse_str(&EXAMPLE.replace("version: 1", "version: 2"), Path::new("/")).unwrap_err();
        assert!(format!("{e:#}").contains("unsupported"));
    }

    #[test]
    fn no_address_family() {
        let y = "version: 1\ncells:\n  a:\n    image: x\n    net: { parent: eth0 }\n";
        assert!(parse_str(y, Path::new("/")).is_err());
    }

    #[test]
    fn bad_allow() {
        assert!(parse_allow("http/80").is_err());
        assert!(parse_allow("tcp/0").is_err());
        assert!(parse_allow("tcp/65536").is_err());
        assert_eq!(
            parse_allow("udp/53").unwrap(),
            Allow {
                proto: Proto::Udp,
                port: 53
            }
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("1GiB").unwrap(), 1 << 30);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert!(parse_size("12X").is_err());
    }

    #[test]
    fn duplicate_ip_in_file() {
        let y = "version: 1\ncells:\n  a:\n    image: x\n    net: { parent: eth0, ipv4: { address: 10.0.0.1 } }\n  b:\n    image: x\n    net: { parent: eth0, ipv4: { address: 10.0.0.1 } }\n";
        assert!(parse_str(y, Path::new("/")).is_err());
    }

    #[test]
    fn mount_rules() {
        assert!(parse_mount("./a:relative", Path::new("/")).is_err());
        assert!(parse_mount("./a:/", Path::new("/")).is_err());
        assert!(parse_mount("./a:/proc", Path::new("/")).is_err());
        assert!(parse_mount("./a:/app:rx", Path::new("/")).is_err());
        assert!(parse_mount("./a:/var/data:rw", Path::new("/x")).unwrap().rw);
    }
}
