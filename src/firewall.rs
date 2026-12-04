//! In-cell nftables firewall, loaded with `nft -f -` inside the cell netns.

use crate::config::{Allow, Proto};
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

pub fn ruleset(allow: &[Allow]) -> String {
    let ports = |p: Proto| -> Vec<String> {
        allow
            .iter()
            .filter(|a| a.proto == p)
            .map(|a| a.port.to_string())
            .collect()
    };
    let mut rules = String::new();
    for (p, name) in [(Proto::Tcp, "tcp"), (Proto::Udp, "udp")] {
        let ps = ports(p);
        if !ps.is_empty() {
            rules.push_str(&format!(
                "    {name} dport {{ {} }} accept\n",
                ps.join(", ")
            ));
        }
    }
    format!(
        "table inet cell {{\n  chain input {{\n    type filter hook input priority 0; policy drop;\n    \
         ct state established,related accept\n    ct state invalid drop\n    iif \"lo\" accept\n    \
         meta l4proto icmp accept\n    meta l4proto ipv6-icmp accept\n{rules}  }}\n  \
         chain forward {{ type filter hook forward priority 0; policy drop; }}\n  \
         chain output {{ type filter hook output priority 0; policy accept; }}\n}}\n"
    )
}

pub fn load(allow: &[Allow]) -> Result<()> {
    let rs = ruleset(allow);
    let mut child = Command::new("/usr/sbin/nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawn /usr/sbin/nft")?;
    child
        .stdin
        .take()
        .context("nft stdin")?
        .write_all(rs.as_bytes())
        .context("write ruleset to nft")?;
    let out = child.wait_with_output().context("wait for nft")?;
    if !out.status.success() {
        bail!(
            "nft failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_allow;

    #[test]
    fn ruleset_has_ports_and_drop_policy() {
        let a = vec![
            parse_allow("tcp/80").unwrap(),
            parse_allow("tcp/443").unwrap(),
            parse_allow("udp/53").unwrap(),
        ];
        let r = ruleset(&a);
        assert!(r.contains("tcp dport { 80, 443 } accept"));
        assert!(r.contains("udp dport { 53 } accept"));
        assert!(r.contains("policy drop;"));
        assert!(r.contains("ipv6-icmp accept"));
    }

    #[test]
    fn ruleset_without_allow() {
        let r = ruleset(&[]);
        assert!(!r.contains("dport"));
    }
}
