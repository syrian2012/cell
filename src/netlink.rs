//! Minimal synchronous rtnetlink client and in-netns network setup.

use crate::config::NetConfig;
use crate::sys::cvt;
use anyhow::{Context, Result};
use std::io;
use std::net::{IpAddr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const RTM_NEWROUTE: u16 = 24;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLA_F_NESTED: u16 = 0x8000;

const IFLA_IFNAME: u16 = 3;
const IFLA_LINK: u16 = 5;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_PID: u16 = 19;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const IFLA_IPVLAN_MODE: u16 = 1;
const IPVLAN_MODE_L2: u16 = 0;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_FLAGS: u16 = 8;
const IFA_F_NODAD: u32 = 0x02;
const IFA_F_PERMANENT: u32 = 0x80;

const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_STATIC: u8 = 4;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;
const RTNH_F_ONLINK: u32 = 4;

struct Msg(Vec<u8>);

impl Msg {
    fn new() -> Msg {
        Msg(Vec::with_capacity(256))
    }
    fn raw(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn pad(&mut self) {
        while !self.0.len().is_multiple_of(4) {
            self.0.push(0);
        }
    }
    fn attr(&mut self, ty: u16, data: &[u8]) {
        let len = (4 + data.len()) as u16;
        self.raw(&len.to_ne_bytes());
        self.raw(&ty.to_ne_bytes());
        self.raw(data);
        self.pad();
    }
    fn nest_start(&mut self, ty: u16) -> usize {
        let pos = self.0.len();
        self.raw(&[0, 0]);
        self.raw(&(ty | NLA_F_NESTED).to_ne_bytes());
        pos
    }
    fn nest_end(&mut self, pos: usize) {
        let len = (self.0.len() - pos) as u16;
        self.0[pos..pos + 2].copy_from_slice(&len.to_ne_bytes());
    }
}

pub struct Netlink {
    fd: OwnedFd,
    seq: u32,
}

impl Netlink {
    /// Open an rtnetlink socket in the caller's current network namespace.
    pub fn open() -> Result<Netlink> {
        let fd = cvt(unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        })
        .context("netlink socket")?;
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut sa: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        sa.nl_family = libc::AF_NETLINK as u16;
        cvt(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_nl>() as u32,
            )
        })
        .context("netlink bind")?;
        Ok(Netlink { fd, seq: 0 })
    }

    fn request(&mut self, ty: u16, flags: u16, body: &[u8]) -> io::Result<()> {
        self.seq += 1;
        let seq = self.seq;
        let mut buf = Vec::with_capacity(16 + body.len());
        buf.extend_from_slice(&((16 + body.len()) as u32).to_ne_bytes());
        buf.extend_from_slice(&ty.to_ne_bytes());
        buf.extend_from_slice(&(flags | NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(body);
        let n = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                buf.as_ptr() as *const libc::c_void,
                buf.len(),
                0,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut rbuf = vec![0u8; 16384];
        loop {
            let n = unsafe {
                libc::recv(
                    self.fd.as_raw_fd(),
                    rbuf.as_mut_ptr() as *mut libc::c_void,
                    rbuf.len(),
                    0,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(e);
            }
            let mut off = 0usize;
            let n = n as usize;
            while off + 16 <= n {
                let len = u32::from_ne_bytes(rbuf[off..off + 4].try_into().unwrap()) as usize;
                let mtype = u16::from_ne_bytes(rbuf[off + 4..off + 6].try_into().unwrap());
                let mseq = u32::from_ne_bytes(rbuf[off + 8..off + 12].try_into().unwrap());
                if len < 16 || off + len > n {
                    break;
                }
                if mseq == seq && mtype == NLMSG_ERROR && len >= 20 {
                    let err = i32::from_ne_bytes(rbuf[off + 16..off + 20].try_into().unwrap());
                    return if err == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::from_raw_os_error(-err))
                    };
                }
                off += (len + 3) & !3;
            }
        }
    }

    /// Create an ipvlan L2 link on `parent` directly inside the netns of `ns_pid`.
    pub fn create_ipvlan(&mut self, name: &str, parent: u32, ns_pid: i32) -> io::Result<()> {
        let mut m = Msg::new();
        m.raw(&[0u8; 16]); // ifinfomsg
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        m.attr(IFLA_IFNAME, &n);
        m.attr(IFLA_LINK, &parent.to_ne_bytes());
        m.attr(IFLA_NET_NS_PID, &(ns_pid as u32).to_ne_bytes());
        let li = m.nest_start(IFLA_LINKINFO);
        m.attr(IFLA_INFO_KIND, b"ipvlan\0");
        let data = m.nest_start(IFLA_INFO_DATA);
        m.attr(IFLA_IPVLAN_MODE, &IPVLAN_MODE_L2.to_ne_bytes());
        m.nest_end(data);
        m.nest_end(li);
        self.request(RTM_NEWLINK, NLM_F_CREATE | NLM_F_EXCL, &m.0)
    }

    pub fn link_up(&mut self, index: u32) -> io::Result<()> {
        let mut m = Msg::new();
        m.raw(&[0, 0]); // family, pad
        m.raw(&0u16.to_ne_bytes()); // type
        m.raw(&(index as i32).to_ne_bytes());
        m.raw(&(libc::IFF_UP as u32).to_ne_bytes()); // flags
        m.raw(&(libc::IFF_UP as u32).to_ne_bytes()); // change
        self.request(RTM_NEWLINK, 0, &m.0)
    }

    pub fn del_link(&mut self, index: u32) -> io::Result<()> {
        let mut m = Msg::new();
        m.raw(&[0, 0]);
        m.raw(&0u16.to_ne_bytes());
        m.raw(&(index as i32).to_ne_bytes());
        m.raw(&0u32.to_ne_bytes());
        m.raw(&0u32.to_ne_bytes());
        self.request(RTM_DELLINK, 0, &m.0)
    }

    pub fn add_addr(&mut self, index: u32, addr: IpAddr, prefix: u8) -> io::Result<()> {
        let mut m = Msg::new();
        let (fam, bytes, flags) = match addr {
            IpAddr::V4(a) => (libc::AF_INET as u8, a.octets().to_vec(), IFA_F_PERMANENT),
            IpAddr::V6(a) => (
                libc::AF_INET6 as u8,
                a.octets().to_vec(),
                IFA_F_PERMANENT | IFA_F_NODAD,
            ),
        };
        m.raw(&[fam, prefix, flags as u8, RT_SCOPE_UNIVERSE]);
        m.raw(&index.to_ne_bytes());
        if addr.is_ipv4() {
            m.attr(IFA_LOCAL, &bytes);
        }
        m.attr(IFA_ADDRESS, &bytes);
        m.attr(IFA_FLAGS, &flags.to_ne_bytes());
        self.request(RTM_NEWADDR, NLM_F_CREATE | NLM_F_EXCL, &m.0)
    }

    pub fn add_default_route(&mut self, index: u32, gw: IpAddr, onlink: bool) -> io::Result<()> {
        let mut m = Msg::new();
        let (fam, bytes) = match gw {
            IpAddr::V4(a) => (libc::AF_INET as u8, a.octets().to_vec()),
            IpAddr::V6(a) => (libc::AF_INET6 as u8, a.octets().to_vec()),
        };
        m.raw(&[
            fam,
            0,
            0,
            0,
            RT_TABLE_MAIN,
            RTPROT_STATIC,
            RT_SCOPE_UNIVERSE,
            RTN_UNICAST,
        ]);
        m.raw(&(if onlink { RTNH_F_ONLINK } else { 0 }).to_ne_bytes());
        m.attr(RTA_GATEWAY, &bytes);
        m.attr(RTA_OIF, &index.to_ne_bytes());
        self.request(RTM_NEWROUTE, NLM_F_CREATE | NLM_F_EXCL, &m.0)
    }
}

/// Create the cell's ipvlan as `eth0` inside the netns of `ns_pid` (step S7, run by P).
pub fn create_cell_link(parent: &str, ns_pid: i32) -> Result<()> {
    let idx = crate::sys::if_index(parent)
        .with_context(|| format!("parent interface {parent:?} not found"))?;
    let mut nl = Netlink::open()?;
    nl.create_ipvlan("eth0", idx, ns_pid)
        .with_context(|| format!("create ipvlan (mode l2) on {parent}"))
}

fn sysctl(path: &str, value: &str) -> Result<()> {
    crate::sys::write_file(Path::new(path), value)
}

/// Sysctls applied in the new netns before eth0 exists, so the link inherits them
/// from conf/default and never generates a MAC-based link-local address.
pub fn pre_link_sysctls() -> Result<()> {
    sysctl("/proc/sys/net/ipv4/ip_unprivileged_port_start", "0")?;
    if Path::new("/proc/sys/net/ipv6/conf/default").exists() {
        for (k, v) in [
            ("addr_gen_mode", "1"),
            ("accept_dad", "0"),
            ("accept_ra", "0"),
            ("autoconf", "0"),
        ] {
            sysctl(&format!("/proc/sys/net/ipv6/conf/default/{k}"), v)?;
        }
    }
    Ok(())
}

/// Random link-local address (fe80::/64 with a random interface id).
fn random_link_local() -> Ipv6Addr {
    let r = crate::sys::random_u64() & !0x0200_0000_0000_0000; // clear the universal/local bit
    let mut o = [0u8; 16];
    o[0] = 0xfe;
    o[1] = 0x80;
    o[8..].copy_from_slice(&r.to_be_bytes());
    Ipv6Addr::from(o)
}

fn retry_in_use(mut f: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    // After a fast down/up, the old netns may still hold the address on the ipvlan port
    // for a moment while the kernel tears it down asynchronously.
    let start = Instant::now();
    loop {
        match f() {
            Err(e)
                if e.raw_os_error() == Some(libc::EADDRINUSE)
                    && start.elapsed() < Duration::from_secs(3) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            r => return r,
        }
    }
}

/// Configure lo and eth0 inside the cell's netns (step S8, run by A).
pub fn configure(net: &NetConfig) -> Result<()> {
    let mut nl = Netlink::open()?;
    let lo = crate::sys::if_index("lo").context("lo not found")?;
    let eth0 = crate::sys::if_index("eth0").context("eth0 not found in cell netns")?;
    let v6_enabled = Path::new("/proc/sys/net/ipv6/conf/eth0").exists();
    if v6_enabled {
        for (k, v) in [
            ("addr_gen_mode", "1"),
            ("accept_dad", "0"),
            ("accept_ra", "0"),
            ("autoconf", "0"),
        ] {
            sysctl(&format!("/proc/sys/net/ipv6/conf/eth0/{k}"), v)?;
        }
    }
    nl.link_up(lo).context("set lo up")?;
    if v6_enabled {
        let ll = random_link_local();
        nl.add_addr(eth0, IpAddr::V6(ll), 64)
            .with_context(|| format!("add link-local {ll}"))?;
    }
    if let Some(v6) = net.v6 {
        retry_in_use(|| nl.add_addr(eth0, IpAddr::V6(v6.addr), v6.prefix))
            .with_context(|| format!("add address {}/{}", v6.addr, v6.prefix))?;
    }
    if let Some(v4) = net.v4 {
        retry_in_use(|| nl.add_addr(eth0, IpAddr::V4(v4.addr), v4.prefix))
            .with_context(|| format!("add address {}/{}", v4.addr, v4.prefix))?;
    }
    nl.link_up(eth0).context("set eth0 up")?;
    if let Some(gw) = net.v4.and_then(|a| a.gateway) {
        nl.add_default_route(eth0, IpAddr::V4(gw), true)
            .with_context(|| format!("add default route via {gw} onlink"))?;
    }
    if let Some(gw) = net.v6.and_then(|a| a.gateway) {
        nl.add_default_route(eth0, IpAddr::V6(gw), false)
            .with_context(|| format!("add default route via {gw}"))?;
    }
    Ok(())
}

/// Delete the cell's eth0 inside the network namespace `netns_fd`, then return to the
/// caller's namespace. Removing the ipvlan synchronously frees its addresses immediately;
/// otherwise they stay claimed until the kernel finishes tearing the namespace down.
pub fn delete_cell_link(netns_fd: std::os::fd::RawFd) -> Result<()> {
    let own = crate::sys::open_path(Path::new("/proc/self/ns/net"), libc::O_RDONLY)?;
    crate::sys::setns(netns_fd, libc::CLONE_NEWNET).context("enter cell netns")?;
    let res = (|| -> Result<()> {
        if let Some(idx) = crate::sys::if_index("eth0") {
            Netlink::open()?.del_link(idx).context("delete eth0")?;
        }
        Ok(())
    })();
    crate::sys::setns(own.as_raw_fd(), libc::CLONE_NEWNET).context("return to host netns")?;
    res
}
