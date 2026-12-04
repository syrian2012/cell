//! Thin, synchronous wrappers over the Linux syscalls the runtime needs.
//! The runtime is single-threaded (NFR-07) because it forks between steps.

use anyhow::{bail, Context, Result};
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn cstr(s: impl AsRef<OsStr>) -> CString {
    CString::new(s.as_ref().as_bytes()).expect("string contains NUL byte")
}

fn ptr(o: &Option<CString>) -> *const libc::c_char {
    o.as_ref().map_or(std::ptr::null(), |c| c.as_ptr())
}

pub fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

fn cvt_l(r: libc::c_long) -> io::Result<libc::c_long> {
    if r == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

pub fn mount(
    src: Option<&str>,
    target: &Path,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> Result<()> {
    let s = src.map(cstr);
    let t = cstr(target);
    let f = fstype.map(cstr);
    let d = data.map(cstr);
    // SAFETY: all pointers are valid NUL-terminated strings or null.
    cvt(unsafe {
        libc::mount(
            ptr(&s),
            t.as_ptr(),
            ptr(&f),
            flags,
            ptr(&d) as *const libc::c_void,
        )
    })
    .with_context(|| {
        format!(
            "mount {} on {} (type {}, data {})",
            src.unwrap_or("none"),
            target.display(),
            fstype.unwrap_or("-"),
            data.unwrap_or("-")
        )
    })?;
    Ok(())
}

pub fn bind(src: &Path, target: &Path, readonly: bool, extra: libc::c_ulong) -> Result<()> {
    let s = src.to_str().context("non-UTF-8 path")?;
    mount(Some(s), target, None, libc::MS_BIND | libc::MS_REC, None)?;
    let mut fl = libc::MS_BIND | libc::MS_REMOUNT | extra;
    if readonly {
        fl |= libc::MS_RDONLY;
    }
    mount(None, target, None, fl, None)
}

pub fn umount_detach(target: &Path) -> Result<()> {
    let t = cstr(target);
    cvt(unsafe { libc::umount2(t.as_ptr(), libc::MNT_DETACH) })
        .with_context(|| format!("umount {}", target.display()))?;
    Ok(())
}

pub fn unshare(flags: libc::c_int) -> io::Result<()> {
    cvt(unsafe { libc::unshare(flags) }).map(|_| ())
}

pub fn setns(fd: RawFd, nstype: libc::c_int) -> io::Result<()> {
    cvt(unsafe { libc::setns(fd, nstype) }).map(|_| ())
}

/// fork(2). Caller must be single-threaded.
pub fn fork() -> Result<libc::pid_t> {
    assert_single_threaded()?;
    cvt(unsafe { libc::fork() }).context("fork")
}

#[repr(C)]
#[derive(Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

/// fork(2) that places the child directly into the cgroup `cg_fd` (clone3 + CLONE_INTO_CGROUP,
/// Linux 5.7+). Migrating a running process through cgroup.procs costs milliseconds; this does not.
/// Returns Ok(None) if the kernel does not support it, so the caller can fall back.
pub fn fork_into_cgroup(cg_fd: RawFd) -> Result<Option<libc::pid_t>> {
    const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;
    assert_single_threaded()?;
    let args = CloneArgs {
        flags: CLONE_INTO_CGROUP,
        exit_signal: libc::SIGCHLD as u64,
        cgroup: cg_fd as u64,
        ..Default::default()
    };
    let r = unsafe {
        libc::syscall(
            libc::SYS_clone3,
            &args as *const CloneArgs,
            std::mem::size_of::<CloneArgs>(),
        )
    };
    if r == -1 {
        let e = io::Error::last_os_error();
        if matches!(e.raw_os_error(), Some(libc::ENOSYS) | Some(libc::E2BIG)) {
            return Ok(None);
        }
        return Err(e).context("clone3 into cgroup");
    }
    Ok(Some(r as libc::pid_t))
}

pub fn assert_single_threaded() -> Result<()> {
    let n = std::fs::read_dir("/proc/self/task")
        .map(|d| d.count())
        .unwrap_or(1);
    if n != 1 {
        bail!("refusing to fork: process has {n} threads");
    }
    Ok(())
}

pub fn pivot_root(new_root: &Path, put_old: &Path) -> io::Result<()> {
    let n = cstr(new_root);
    let o = cstr(put_old);
    cvt_l(unsafe { libc::syscall(libc::SYS_pivot_root, n.as_ptr(), o.as_ptr()) }).map(|_| ())
}

pub fn sethostname(name: &str) -> io::Result<()> {
    cvt(unsafe { libc::sethostname(name.as_ptr() as *const libc::c_char, name.len()) }).map(|_| ())
}

pub fn become_root_in_userns() -> io::Result<()> {
    unsafe {
        cvt(libc::setresgid(0, 0, 0))?;
        cvt(libc::setgroups(0, std::ptr::null()))?;
        cvt(libc::setresuid(0, 0, 0))?;
    }
    Ok(())
}

pub fn no_new_privs() -> io::Result<()> {
    cvt(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }).map(|_| ())
}

pub fn kill(pid: libc::pid_t, sig: libc::c_int) -> io::Result<()> {
    cvt(unsafe { libc::kill(pid, sig) }).map(|_| ())
}

/// Blocking waitpid; returns the raw status.
pub fn waitpid(pid: libc::pid_t) -> io::Result<libc::c_int> {
    let mut st = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut st, 0) };
        if r == -1 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        return Ok(st);
    }
}

pub fn exit_code(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

pub fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    cvt(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }).context("pipe2")?;
    // SAFETY: pipe2 returned two fresh fds we now own.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub fn open_path(p: &Path, flags: libc::c_int) -> Result<OwnedFd> {
    let c = cstr(p);
    let fd = cvt(unsafe { libc::open(c.as_ptr(), flags | libc::O_CLOEXEC) })
        .with_context(|| format!("open {}", p.display()))?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn memfd(name: &str, data: &[u8]) -> Result<OwnedFd> {
    let c = cstr(name);
    let fd = cvt(unsafe { libc::memfd_create(c.as_ptr(), libc::MFD_CLOEXEC) })
        .context("memfd_create")?;
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    write_all(fd.as_raw_fd(), data)?;
    cvt(unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) as libc::c_int })
        .context("lseek")?;
    Ok(fd)
}

pub fn write_all(fd: RawFd, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

/// Read exactly `buf.len()` bytes, waiting at most `timeout_ms` for each chunk.
fn read_exact_timeout(fd: RawFd, buf: &mut [u8], timeout_ms: i32) -> io::Result<()> {
    let mut off = 0;
    while off < buf.len() {
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let r = unsafe { libc::poll(&mut p, 1, timeout_ms) };
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if r == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for peer",
            ));
        }
        let n = unsafe {
            libc::read(
                fd,
                buf[off..].as_mut_ptr() as *mut libc::c_void,
                buf.len() - off,
            )
        };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(e);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "peer closed the channel",
            ));
        }
        off += n as usize;
    }
    Ok(())
}

/// Framed message on a sync pipe: 1-byte tag, u32 LE length, payload.
pub fn send(fd: RawFd, tag: u8, payload: &[u8]) -> io::Result<()> {
    let mut msg = Vec::with_capacity(5 + payload.len());
    msg.push(tag);
    msg.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    msg.extend_from_slice(payload);
    write_all(fd, &msg)
}

pub const SYNC_TIMEOUT_MS: i32 = 5_000;

/// Receive one framed message. A peer error message (tag b'E') is turned into Err.
pub fn recv(fd: RawFd, timeout_ms: i32) -> Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    read_exact_timeout(fd, &mut hdr, timeout_ms)?;
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > 1 << 20 {
        bail!("sync message too large ({len} bytes)");
    }
    let mut payload = vec![0u8; len];
    read_exact_timeout(fd, &mut payload, timeout_ms)?;
    if hdr[0] == b'E' {
        bail!("{}", String::from_utf8_lossy(&payload));
    }
    Ok((hdr[0], payload))
}

/// Receive a message and require a specific tag.
pub fn expect(fd: RawFd, tag: u8, timeout_ms: i32) -> Result<Vec<u8>> {
    let (t, p) = recv(fd, timeout_ms)?;
    if t != tag {
        bail!(
            "protocol error: expected '{}', got '{}'",
            tag as char,
            t as char
        );
    }
    Ok(p)
}

/// Mark every fd >= `first` close-on-exec (close_range with CLOSE_RANGE_CLOEXEC, Linux 5.11+).
pub fn cloexec_from(first: u32) -> io::Result<()> {
    const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
    cvt_l(unsafe { libc::syscall(libc::SYS_close_range, first, u32::MAX, CLOSE_RANGE_CLOEXEC) })
        .map(|_| ())
}

/// dup2 that leaves the new fd without O_CLOEXEC.
pub fn dup2(old: RawFd, new: RawFd) -> io::Result<()> {
    if old == new {
        let fl = cvt(unsafe { libc::fcntl(old, libc::F_GETFD) })?;
        cvt(unsafe { libc::fcntl(old, libc::F_SETFD, fl & !libc::FD_CLOEXEC) })?;
        return Ok(());
    }
    cvt(unsafe { libc::dup2(old, new) }).map(|_| ())
}

pub fn dup_high(fd: RawFd) -> io::Result<RawFd> {
    cvt(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 100) })
}

pub fn execveat_empty(fd: RawFd, argv: &[&str], envp: &[String]) -> io::Error {
    let a: Vec<CString> = argv.iter().map(cstr).collect();
    let mut ap: Vec<*const libc::c_char> = a.iter().map(|c| c.as_ptr()).collect();
    ap.push(std::ptr::null());
    let e: Vec<CString> = envp.iter().map(cstr).collect();
    let mut ep: Vec<*const libc::c_char> = e.iter().map(|c| c.as_ptr()).collect();
    ep.push(std::ptr::null());
    let empty = cstr("");
    unsafe {
        libc::syscall(
            libc::SYS_execveat,
            fd,
            empty.as_ptr(),
            ap.as_ptr(),
            ep.as_ptr(),
            libc::AT_EMPTY_PATH,
        );
    }
    io::Error::last_os_error()
}

pub fn write_file(p: &Path, data: &str) -> Result<()> {
    std::fs::write(p, data)
        .with_context(|| format!("write {} = {:?}", p.display(), data.trim_end()))
}

pub fn chown(p: &Path, uid: u32, gid: u32) -> Result<()> {
    std::os::unix::fs::lchown(p, Some(uid), Some(gid))
        .with_context(|| format!("chown {}", p.display()))
}

/// Process start time (clock ticks since boot), field 22 of /proc/<pid>/stat.
/// Used together with the PID to detect PID reuse.
pub fn proc_start_time(pid: i32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

pub fn alive(pid: i32, start_time: u64) -> bool {
    pid > 0 && proc_start_time(pid) == Some(start_time)
}

pub fn if_index(name: &str) -> Option<u32> {
    let c = cstr(name);
    let i = unsafe { libc::if_nametoindex(c.as_ptr()) };
    (i != 0).then_some(i)
}

/// All IP addresses configured on host interfaces (current netns).
pub fn host_addresses() -> Result<Vec<std::net::IpAddr>> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    cvt(unsafe { libc::getifaddrs(&mut ifap) }).context("getifaddrs")?;
    let mut cur = ifap;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() {
            let fam = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if fam == libc::AF_INET {
                let sa = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                out.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(sa.sin_addr.s_addr))));
            } else if fam == libc::AF_INET6 {
                let sa = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                out.push(IpAddr::V6(Ipv6Addr::from(sa.sin6_addr.s6_addr)));
            }
        }
        cur = ifa.ifa_next;
    }
    unsafe { libc::freeifaddrs(ifap) };
    Ok(out)
}

pub fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    let r = unsafe { libc::getrandom(b.as_mut_ptr() as *mut libc::c_void, 8, 0) };
    if r != 8 {
        return crate::timing::now_us() ^ (std::process::id() as u64) << 32;
    }
    u64::from_le_bytes(b)
}
