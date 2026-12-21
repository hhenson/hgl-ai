//! `[lan]`: direct LAN paths to fleet peers (hgl-ai#1159, docs/lan-paths.md). Host-local:
//! an address here never goes to the hub or a repository.

use std::net::IpAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Default per-step probe deadline: the connect, then the identity check, each.
pub const DEFAULT_PROBE_MS: u64 = 800;
const PROBE_MS: std::ops::RangeInclusive<u64> = 50..=10_000;
/// Most `[[lan.peer]]` rows and most endpoints per row.
pub const MAX_PEERS: usize = 64;
pub const MAX_ENDPOINTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lan {
    /// Deadline of each probe step (connect, identity check), in milliseconds.
    #[serde(skip_serializing_if = "is_default_probe")]
    pub probe_ms: u64,
    /// Peers with LAN endpoints of their own or Tailscale discovery turned off.
    #[serde(rename = "peer", skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<Peer>,
}

impl Default for Lan {
    fn default() -> Self {
        Self {
            probe_ms: DEFAULT_PROBE_MS,
            peers: Vec::new(),
        }
    }
}

/// One `[[lan.peer]]` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Peer {
    /// The peer's Tailscale name (short or full); identity is checked against it.
    pub name: String,
    /// LAN addresses, preferred first: list a wired address before a Wi-Fi one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<IpAddr>,
    /// Also try Tailscale's direct endpoint (`tailscale ping` "via"), after `endpoints`.
    /// Turn it off on a peer whose Tailscale endpoint may be its Wi-Fi address.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub via: bool,
}

fn yes() -> bool {
    true
}
fn is_yes(b: &bool) -> bool {
    *b
}
fn is_default_probe(n: &u64) -> bool {
    *n == DEFAULT_PROBE_MS
}

/// An address on the local network: RFC 1918, IPv4 link-local, IPv6 unique-local or
/// link-local. Tailscale's own ranges (CGNAT 100.64/10, fd7a:115c:a1e0::/48) are not.
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let tailscale = s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0;
            !tailscale && ((s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

impl Lan {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The row for `peer` (case-insensitive); a row without a dot also names the full
    /// name whose first label it is.
    pub fn peer(&self, peer: &str) -> Option<&Peer> {
        let first = peer.split('.').next().unwrap_or(peer);
        self.peers.iter().find(|p| {
            p.name.eq_ignore_ascii_case(peer)
                || (!p.name.contains('.') && p.name.eq_ignore_ascii_case(first))
        })
    }

    pub fn validate(&self) -> Result<(), String> {
        if !PROBE_MS.contains(&self.probe_ms) {
            return Err(format!(
                "lan.probe_ms must be {}..={}",
                PROBE_MS.start(),
                PROBE_MS.end()
            ));
        }
        if self.peers.len() > MAX_PEERS {
            return Err(format!("lan.peer: at most {MAX_PEERS} rows"));
        }
        let mut names = std::collections::BTreeSet::new();
        for p in &self.peers {
            if !name_ok(&p.name) {
                return Err(format!("lan.peer: bad name {:?}", p.name));
            }
            if !names.insert(p.name.to_ascii_lowercase()) {
                return Err(format!("lan.peer: {} listed twice", p.name));
            }
            if p.endpoints.len() > MAX_ENDPOINTS {
                return Err(format!(
                    "lan.peer {}: at most {MAX_ENDPOINTS} endpoints",
                    p.name
                ));
            }
            if let Some(ip) = p.endpoints.iter().find(|ip| !is_lan(**ip)) {
                return Err(format!(
                    "lan.peer {}: {ip} is not a LAN address (private or link-local)",
                    p.name
                ));
            }
        }
        Ok(())
    }

    /// The `[lan]` table of the configuration file at `path`, alone: an ssh ProxyCommand
    /// needs no hub or seats. No file, or no table: the default.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Self::from_toml(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn from_toml(text: &str) -> Result<Self, String> {
        let mut doc: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        let lan = match doc.remove("lan") {
            None => Self::default(),
            Some(v) => v.try_into().map_err(|e: toml::de::Error| e.to_string())?,
        };
        lan.validate()?;
        Ok(lan)
    }
}

/// A DNS name: labels of ASCII letters, digits and `-`, none leading with `-`.
pub fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn lan_ranges() {
        assert!(is_lan(v4(10, 1, 2, 3)));
        assert!(is_lan(v4(172, 16, 0, 9)));
        assert!(is_lan(v4(192, 168, 7, 1)));
        assert!(is_lan(v4(169, 254, 1, 1)));
        assert!(!is_lan(v4(100, 70, 1, 2)), "tailscale CGNAT");
        assert!(!is_lan(v4(203, 0, 113, 5)), "public");
        assert!(is_lan(IpAddr::V6(Ipv6Addr::new(
            0xfe80, 0, 0, 0, 0, 0, 0, 1
        ))));
        assert!(is_lan(IpAddr::V6(Ipv6Addr::new(
            0xfd00, 1, 0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_lan(IpAddr::V6(Ipv6Addr::new(
            0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_lan(IpAddr::V6(Ipv6Addr::new(
            0x2001, 0xdb8, 0, 0, 0, 0, 0, 1
        ))));
    }

    #[test]
    fn table_alone_and_defaults() {
        let wired = v4(10, 0, 0, 5);
        let text = format!(
            "host = 1\n[hub]\nbogus = true\n[lan]\nprobe_ms = 300\n\
             [[lan.peer]]\nname = \"peer-a\"\nendpoints = [\"{wired}\"]\nvia = false\n"
        );
        let lan = Lan::from_toml(&text).unwrap();
        assert_eq!(lan.probe_ms, 300);
        let p = lan.peer("PEER-A.tail0.example").unwrap();
        assert_eq!(p.endpoints, vec![wired]);
        assert!(!p.via);
        assert!(lan.peer("peer-b").is_none());
        assert_eq!(Lan::from_toml("host = \"x\"\n").unwrap(), Lan::default());
    }

    #[test]
    fn rejects() {
        let bad = |t: &str| Lan::from_toml(t).unwrap_err();
        assert!(bad("[lan]\nprobe_ms = 5\n").contains("probe_ms"));
        assert!(bad("[lan]\n[[lan.peer]]\nname = \"a b\"\n").contains("bad name"));
        assert!(
            bad("[lan]\n[[lan.peer]]\nname = \"a\"\n[[lan.peer]]\nname = \"A\"\n")
                .contains("twice")
        );
        let public = v4(203, 0, 113, 5);
        assert!(
            bad(&format!(
                "[lan]\n[[lan.peer]]\nname = \"a\"\nendpoints = [\"{public}\"]\n"
            ))
            .contains("not a LAN address")
        );
        assert!(bad("[lan]\nnope = 1\n").contains("nope"));
    }

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            Lan::load(&dir.path().join("absent.toml")).unwrap(),
            Lan::default()
        );
    }
}
