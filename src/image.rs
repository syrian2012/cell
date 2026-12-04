//! Image store: import / ls / rm.

use crate::manifest::Manifest;
use crate::paths::{ID_BASE, ID_RANGE, IMAGES};
use crate::state::State;
use crate::sys::{cstr, cvt};
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

pub fn sha256_file(p: &Path) -> Result<String> {
    let mut f = File::open(p).with_context(|| format!("open {}", p.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .with_context(|| format!("read {}", p.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

pub struct HostBase {
    pub id: String,
    pub version_id: String,
    pub major: u32,
}

pub fn host_base() -> Result<HostBase> {
    let text = std::fs::read_to_string("/etc/os-release").context("read /etc/os-release")?;
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim_matches('"').to_string())
            .unwrap_or_default()
    };
    let version_id = get("VERSION_ID");
    let major = version_id
        .split('.')
        .next()
        .unwrap_or("")
        .parse()
        .context("parse VERSION_ID major")?;
    Ok(HostBase {
        id: get("ID"),
        version_id,
        major,
    })
}

/// sha256 of `rpm -qa --qf '%{NEVRA}\n' | LC_ALL=C sort` (same as cell-build.sh).
pub fn host_rpm_set_sha256() -> Result<String> {
    let out = std::process::Command::new("rpm")
        .args(["-qa", "--qf", "%{NEVRA}\n"])
        .output()
        .context("run rpm -qa")?;
    if !out.status.success() {
        bail!("rpm -qa failed");
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    lines.sort_unstable();
    let mut h = Sha256::new();
    for l in lines {
        h.update(l.as_bytes());
        h.update(b"\n");
    }
    Ok(hex::encode(h.finalize()))
}

pub fn import(dir: &Path) -> Result<()> {
    let m = Manifest::load(&dir.join("manifest.json"))?;
    let layer = dir.join(&m.layer.file);

    let sum = sha256_file(&layer)?;
    if sum != m.layer.sha256 {
        bail!(
            "layer checksum mismatch for {}: manifest {}, actual {sum}",
            layer.display(),
            m.layer.sha256
        );
    }

    let host = host_base()?;
    if m.base.major != host.major {
        bail!(
            "incompatible image: built on {} {} (major {}), host is {} {} (major {})",
            m.base.os,
            m.base.version_id,
            m.base.major,
            host.id,
            host.version_id,
            host.major
        );
    }
    match host_rpm_set_sha256() {
        Ok(h) if h != m.base.rpm_set_sha256 => eprintln!(
            "warning: host package set differs from the image build base (built on {}, host {}); \
             host /usr may not match what the image was built against",
            m.base.version_id, host.version_id
        ),
        Ok(_) => {}
        Err(e) => eprintln!("warning: could not compute host rpm set: {e:#}"),
    }

    let images = Path::new(IMAGES);
    std::fs::create_dir_all(images)?;
    let final_dir = images.join(m.reference());
    if final_dir.exists() {
        bail!("image {} is already imported", m.reference());
    }
    let tmp = images.join(format!(".tmp-{}-{}", m.reference(), std::process::id()));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp)?;
    }
    let res = (|| -> Result<u64> {
        let rootfs = tmp.join("rootfs");
        std::fs::create_dir_all(&rootfs)?;
        let n = extract(&layer, &rootfs)?;
        for d in ["usr", "etc", "var"] {
            let p = rootfs.join(d);
            if !p.exists() {
                std::fs::create_dir(&p)?;
                crate::sys::chown(&p, ID_BASE, ID_BASE)?;
            }
        }
        std::fs::write(tmp.join("manifest.json"), serde_json::to_vec_pretty(&m)?)?;
        std::fs::rename(&tmp, &final_dir)
            .with_context(|| format!("rename to {}", final_dir.display()))?;
        Ok(n)
    })();
    match res {
        Ok(n) => {
            println!(
                "imported {} ({n} entries) -> {}",
                m.reference(),
                final_dir.display()
            );
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

fn safe_rel(p: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Normal(x) => out.push(x),
            Component::CurDir => {}
            _ => bail!("unsafe path in layer: {}", p.display()),
        }
    }
    Ok(out)
}

fn shift(id: u64, what: &str, p: &Path) -> Result<u32> {
    if id >= ID_RANGE as u64 {
        bail!(
            "{what} {id} of {} is outside the mapped range 0..{ID_RANGE}",
            p.display()
        );
    }
    Ok(ID_BASE + id as u32)
}

fn set_xattrs_fd(fd: i32, xattrs: &[(String, Vec<u8>)], p: &Path) -> Result<()> {
    for (k, v) in xattrs {
        let name = cstr(k);
        cvt(unsafe {
            libc::fsetxattr(
                fd,
                name.as_ptr(),
                v.as_ptr() as *const libc::c_void,
                v.len(),
                0,
            )
        })
        .with_context(|| format!("set xattr {k} on {}", p.display()))?;
    }
    Ok(())
}

fn set_xattrs_path(p: &Path, xattrs: &[(String, Vec<u8>)]) -> Result<()> {
    let c = cstr(p);
    for (k, v) in xattrs {
        let name = cstr(k);
        cvt(unsafe {
            libc::lsetxattr(
                c.as_ptr(),
                name.as_ptr(),
                v.as_ptr() as *const libc::c_void,
                v.len(),
                0,
            )
        })
        .with_context(|| format!("set xattr {k} on {}", p.display()))?;
    }
    Ok(())
}

fn set_mtime(p: &Path, mtime: u64) {
    let c = cstr(p);
    let t = libc::timespec {
        tv_sec: mtime as libc::time_t,
        tv_nsec: 0,
    };
    let times = [t, t];
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

fn chmod(p: &Path, mode: u32) -> Result<()> {
    let c = cstr(p);
    cvt(unsafe { libc::chmod(c.as_ptr(), mode as libc::mode_t) })
        .with_context(|| format!("chmod {}", p.display()))?;
    Ok(())
}

fn ensure_parent(root: &Path, dst: &Path) -> Result<()> {
    let parent = dst.parent().unwrap_or(root);
    if !parent.exists() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
        crate::sys::chown(parent, ID_BASE, ID_BASE)?;
    }
    Ok(())
}

/// Extract the zstd tar layer, shifting every uid/gid by ID_BASE. Ownership is set
/// before the mode and xattrs, so chown cannot strip setuid bits or file capabilities.
fn extract(layer: &Path, root: &Path) -> Result<u64> {
    use tar::EntryType as T;
    let f = File::open(layer).with_context(|| format!("open {}", layer.display()))?;
    let dec = zstd::stream::read::Decoder::new(BufReader::new(f)).context("zstd decoder")?;
    let mut ar = tar::Archive::new(dec);
    let mut dirs: Vec<(PathBuf, u64)> = Vec::new();
    let mut count = 0u64;
    for entry in ar.entries().context("read layer")? {
        let mut e = entry.context("read layer entry")?;
        let rel = safe_rel(&e.path()?)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let dst = root.join(&rel);
        let mut xattrs = Vec::new();
        if let Some(exts) = e.pax_extensions()? {
            for ext in exts {
                let ext = ext?;
                if let Ok(k) = ext.key() {
                    if let Some(name) = k.strip_prefix("SCHILY.xattr.") {
                        if name != "security.selinux" {
                            xattrs.push((name.to_string(), ext.value_bytes().to_vec()));
                        }
                    }
                }
            }
        }
        let h = e.header().clone();
        let uid = shift(h.uid()?, "uid", &rel)?;
        let gid = shift(h.gid()?, "gid", &rel)?;
        let mode = h.mode()? & 0o7777;
        let mtime = h.mtime().unwrap_or(0);
        ensure_parent(root, &dst)?;
        match h.entry_type() {
            T::Directory => {
                if !dst.exists() {
                    std::fs::create_dir(&dst)
                        .with_context(|| format!("mkdir {}", dst.display()))?;
                }
                crate::sys::chown(&dst, uid, gid)?;
                chmod(&dst, mode)?;
                set_xattrs_path(&dst, &xattrs)?;
                dirs.push((dst, mtime));
            }
            T::Regular | T::Continuous => {
                if dst.symlink_metadata().is_ok() {
                    std::fs::remove_file(&dst)?;
                }
                let mut out = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&dst)
                    .with_context(|| format!("create {}", dst.display()))?;
                std::io::copy(&mut e, &mut out)
                    .with_context(|| format!("write {}", dst.display()))?;
                let fd = out.as_raw_fd();
                cvt(unsafe { libc::fchown(fd, uid, gid) })
                    .with_context(|| format!("chown {}", dst.display()))?;
                cvt(unsafe { libc::fchmod(fd, mode as libc::mode_t) })
                    .with_context(|| format!("chmod {}", dst.display()))?;
                set_xattrs_fd(fd, &xattrs, &dst)?;
                drop(out);
                set_mtime(&dst, mtime);
            }
            T::Symlink => {
                let target = e
                    .link_name()?
                    .context("symlink without target")?
                    .into_owned();
                if dst.symlink_metadata().is_ok() {
                    std::fs::remove_file(&dst)?;
                }
                std::os::unix::fs::symlink(&target, &dst)
                    .with_context(|| format!("symlink {}", dst.display()))?;
                crate::sys::chown(&dst, uid, gid)?;
                set_mtime(&dst, mtime);
            }
            T::Link => {
                let target = safe_rel(&e.link_name()?.context("hardlink without target")?)?;
                if dst.symlink_metadata().is_ok() {
                    std::fs::remove_file(&dst)?;
                }
                std::fs::hard_link(root.join(&target), &dst).with_context(|| {
                    format!("hardlink {} -> {}", dst.display(), target.display())
                })?;
            }
            T::Char | T::Block | T::Fifo => {
                let kind = match h.entry_type() {
                    T::Char => libc::S_IFCHR,
                    T::Block => libc::S_IFBLK,
                    _ => libc::S_IFIFO,
                };
                let dev = libc::makedev(
                    h.device_major()?.unwrap_or(0),
                    h.device_minor()?.unwrap_or(0),
                );
                let c = cstr(&dst);
                cvt(unsafe { libc::mknod(c.as_ptr(), kind | mode as libc::mode_t, dev) })
                    .with_context(|| format!("mknod {}", dst.display()))?;
                crate::sys::chown(&dst, uid, gid)?;
                chmod(&dst, mode)?;
            }
            other => {
                eprintln!(
                    "warning: skipping unsupported entry type {other:?} for {}",
                    rel.display()
                );
                continue;
            }
        }
        count += 1;
    }
    for (d, mtime) in dirs.iter().rev() {
        set_mtime(d, *mtime);
    }
    Ok(count)
}

/// Resolve "name" (newest import) or "name@id12" to an image directory.
pub fn resolve(reference: &str) -> Result<(PathBuf, Manifest)> {
    let images = Path::new(IMAGES);
    if reference.contains('@') {
        let d = images.join(reference);
        let m = Manifest::load(&d.join("manifest.json"))
            .with_context(|| format!("image {reference} not found"))?;
        return Ok((d, m));
    }
    let mut best: Option<(PathBuf, Manifest)> = None;
    if let Ok(rd) = std::fs::read_dir(images) {
        for ent in rd.flatten() {
            let fname = ent.file_name().to_string_lossy().into_owned();
            if fname.starts_with('.') || fname.split('@').next() != Some(reference) {
                continue;
            }
            if let Ok(m) = Manifest::load(&ent.path().join("manifest.json")) {
                if best.as_ref().is_none_or(|(_, b)| m.created > b.created) {
                    best = Some((ent.path(), m));
                }
            }
        }
    }
    best.with_context(|| format!("image {reference:?} not found (run `cell image import` first)"))
}

fn disk_usage(root: &Path) -> u64 {
    fn walk(p: &Path, seen: &mut HashSet<(u64, u64)>, total: &mut u64) {
        let Ok(md) = p.symlink_metadata() else { return };
        if seen.insert((md.dev(), md.ino())) {
            *total += md.blocks() * 512;
        }
        if md.is_dir() {
            if let Ok(rd) = std::fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), seen, total);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    let mut total = 0;
    walk(root, &mut seen, &mut total);
    total
}

pub fn human(n: u64) -> String {
    let f = n as f64;
    match n {
        n if n >= 1 << 30 => format!("{:.1}G", f / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1}M", f / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.1}K", f / 1024.0),
        n => format!("{n}B"),
    }
}

pub fn list() -> Result<()> {
    println!(
        "{:<20} {:<14} {:<22} {:>8}",
        "NAME", "ID", "CREATED", "SIZE"
    );
    let mut rows = Vec::new();
    if let Ok(rd) = std::fs::read_dir(IMAGES) {
        for ent in rd.flatten() {
            if ent.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            match Manifest::load(&ent.path().join("manifest.json")) {
                Ok(m) => rows.push((
                    m.name.clone(),
                    m.id12().to_string(),
                    m.created.clone(),
                    disk_usage(&ent.path()),
                )),
                Err(e) => eprintln!("warning: {}: {e:#}", ent.path().display()),
            }
        }
    }
    rows.sort();
    for (n, id, c, s) in rows {
        println!("{n:<20} {id:<14} {c:<22} {:>8}", human(s));
    }
    Ok(())
}

pub fn remove(reference: &str) -> Result<()> {
    let (dir, m) = resolve(reference)?;
    let users: Vec<String> = State::all()?
        .into_iter()
        .filter(|s| s.alive() && s.image_dir == dir)
        .map(|s| s.name)
        .collect();
    if !users.is_empty() {
        bail!(
            "image {} is in use by running cell(s): {}",
            m.reference(),
            users.join(", ")
        );
    }
    std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    println!("removed {}", m.reference());
    Ok(())
}
