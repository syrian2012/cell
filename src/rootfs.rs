//! Cell root filesystem. `prepare` runs in A (steps S10/S11),
//! `enter` runs in B (steps S13/S14).

use crate::config::MountSpec;
use crate::paths::{ID_BASE, SKEL_ETC};
use crate::sys::{bind, mount, pivot_root, umount_detach};
use anyhow::{Context, Result};
use libc::{MS_BIND, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_PRIVATE, MS_RDONLY, MS_REC, MS_REMOUNT};
use std::path::{Path, PathBuf};

pub struct Layout<'a> {
    /// /run/cell/<c>/root
    pub root: PathBuf,
    /// /var/lib/cell/images/<name>@<id12>/rootfs
    pub image: PathBuf,
    /// /var/lib/cell/cells/<c>
    pub cell_dir: PathBuf,
    pub mounts: &'a [MountSpec],
}

const DEVICES: [&str; 6] = ["null", "zero", "full", "random", "urandom", "tty"];

fn mkdir(p: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(mode)
        .create(p)
        .with_context(|| format!("mkdir {}", p.display()))
}

fn symlink(target: &str, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("symlink {} -> {target}", link.display()))
}

fn s(p: &Path) -> &str {
    p.to_str().expect("path is UTF-8")
}

/// S10: build the rootfs under `l.root` in A's private mount namespace.
pub fn prepare(l: &Layout) -> Result<()> {
    mount(None, Path::new("/"), None, MS_REC | MS_PRIVATE, None)?;
    let r = &l.root;
    mount(
        Some("tmpfs"),
        r,
        Some("tmpfs"),
        MS_NOSUID | MS_NODEV,
        Some("size=1m,mode=0755"),
    )?;
    for d in ["usr", "etc", "var", "tmp", "run", "dev", "proc"] {
        mkdir(&r.join(d), 0o755)?;
    }
    let root_home = r.join("root");
    mkdir(&root_home, 0o700)?;
    crate::sys::chown(&root_home, ID_BASE, ID_BASE)?;
    for (link, target) in [
        ("bin", "usr/bin"),
        ("sbin", "usr/sbin"),
        ("lib", "usr/lib"),
        ("lib64", "usr/lib64"),
    ] {
        symlink(target, &r.join(link))?;
    }

    let img = &l.image;
    let cell = &l.cell_dir;
    mount(
        Some("overlay"),
        &r.join("usr"),
        Some("overlay"),
        MS_RDONLY | MS_NODEV,
        Some(&format!("lowerdir={}:/usr", s(&img.join("usr")))),
    )?;
    mount(
        Some("overlay"),
        &r.join("etc"),
        Some("overlay"),
        MS_RDONLY | MS_NODEV | MS_NOSUID,
        Some(&format!(
            "lowerdir={}:{}:{SKEL_ETC}",
            s(&cell.join("gen-etc")),
            s(&img.join("etc"))
        )),
    )?;
    mount(
        Some("overlay"),
        &r.join("var"),
        Some("overlay"),
        MS_NODEV | MS_NOSUID,
        Some(&format!(
            "lowerdir={},upperdir={},workdir={}",
            s(&img.join("var")),
            s(&cell.join("var-upper")),
            s(&cell.join("var-work"))
        )),
    )?;
    mount(
        Some("tmpfs"),
        &r.join("tmp"),
        Some("tmpfs"),
        MS_NOSUID | MS_NODEV,
        Some("mode=1777,size=64m"),
    )?;
    mount(
        Some("tmpfs"),
        &r.join("run"),
        Some("tmpfs"),
        MS_NOSUID | MS_NODEV,
        Some(&format!("mode=0755,uid={ID_BASE},gid={ID_BASE},size=16m")),
    )?;

    let dev = r.join("dev");
    mount(
        Some("tmpfs"),
        &dev,
        Some("tmpfs"),
        MS_NOSUID | MS_NOEXEC,
        Some("mode=0755,size=64k"),
    )?;
    for d in DEVICES {
        let target = dev.join(d);
        std::fs::File::create(&target).with_context(|| format!("create {}", target.display()))?;
        mount(Some(&format!("/dev/{d}")), &target, None, MS_BIND, None)?;
    }
    let pts = dev.join("pts");
    mkdir(&pts, 0o755)?;
    mount(
        Some("devpts"),
        &pts,
        Some("devpts"),
        MS_NOSUID | MS_NOEXEC,
        Some(&format!(
            "newinstance,ptmxmode=0666,mode=0620,gid={}",
            ID_BASE + 5
        )),
    )?;
    symlink("pts/ptmx", &dev.join("ptmx"))?;
    symlink("/proc/self/fd", &dev.join("fd"))?;
    for (i, n) in ["stdin", "stdout", "stderr"].iter().enumerate() {
        symlink(&format!("/proc/self/fd/{i}"), &dev.join(n))?;
    }
    let shm = dev.join("shm");
    mkdir(&shm, 0o1777)?;
    mount(
        Some("tmpfs"),
        &shm,
        Some("tmpfs"),
        MS_NOSUID | MS_NODEV,
        Some("mode=1777,size=64m"),
    )?;
    Ok(())
}

/// S11: user bind mounts from cells.yaml (nosuid,nodev; ro unless rw).
pub fn user_mounts(l: &Layout) -> Result<()> {
    for m in l.mounts {
        let rel = m.dst.strip_prefix("/").unwrap_or(&m.dst);
        let target = l.root.join(rel);
        if target.symlink_metadata().is_err() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create mount point parent {}", parent.display()))?;
            }
            if m.src.is_dir() {
                mkdir(&target, 0o755)?;
            } else {
                std::fs::File::create(&target)
                    .with_context(|| format!("create mount point {}", target.display()))?;
            }
        }
        bind(&m.src, &target, !m.rw, MS_NOSUID | MS_NODEV)
            .with_context(|| format!("bind {} -> {}", m.src.display(), m.dst.display()))?;
    }
    Ok(())
}

/// S13: mount /proc for the new pid namespace and mask sensitive entries.
pub fn mount_proc(root: &Path) -> Result<()> {
    let proc_ = root.join("proc");
    mount(
        Some("proc"),
        &proc_,
        Some("proc"),
        MS_NOSUID | MS_NODEV | MS_NOEXEC,
        None,
    )?;
    let null = root.join("dev/null");
    for f in [
        "kcore",
        "keys",
        "timer_list",
        "sched_debug",
        "sysrq-trigger",
        "latency_stats",
        "acpi",
    ] {
        let p = proc_.join(f);
        if p.is_file() {
            mount(Some(s(&null)), &p, None, MS_BIND, None)?;
        }
    }
    for d in ["sys", "bus", "fs", "irq"] {
        let p = proc_.join(d);
        if p.is_dir() {
            bind(&p, &p, true, MS_NOSUID | MS_NODEV | MS_NOEXEC)?;
        }
    }
    Ok(())
}

/// S14: pivot into the new root, drop the old root and make / read-only.
pub fn pivot(root: &Path) -> Result<()> {
    std::env::set_current_dir(root).with_context(|| format!("chdir {}", root.display()))?;
    pivot_root(Path::new("."), Path::new(".")).context("pivot_root")?;
    umount_detach(Path::new("."))?;
    std::env::set_current_dir("/").context("chdir /")?;
    mount(
        None,
        Path::new("/"),
        None,
        MS_REMOUNT | MS_BIND | MS_RDONLY | MS_NOSUID | MS_NODEV,
        None,
    )
    .context("remount / read-only")?;
    Ok(())
}
