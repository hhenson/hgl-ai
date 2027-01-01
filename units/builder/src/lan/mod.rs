//! The per-peer path resolver (hgl-ai#1159, docs/lan-paths.md): for a peer named by its
//! Tailscale name, a direct LAN endpoint when one answers a short probe and proves the
//! peer's identity, otherwise Tailscale.
//!
//! Candidates, in preference order: the `[[lan.peer]]` endpoints as listed (wired before
//! Wi-Fi), then Tailscale's direct endpoint (`tailscale ping` "via") when it is a LAN
//! address. A peer's DNS or mDNS name is never a candidate: on a host with two NICs it may
//! name the Wi-Fi address. Identity: for ssh the scanned host key is one pinned to the
//! Tailscale name in `known_hosts`; for TLS the certificate verifies for the Tailscale name.
//!
//! A path is chosen at connect time and cached per peer and service ([`LAN_TTL`],
//! [`FALLBACK_TTL`]). A connection keeps its path for its life: a later change of path
//! applies to the next connection only. A caller whose LAN connection fails calls
//! [`Resolver::forget`] and connects again.

pub mod proxy;
pub mod system;

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use crate::config::lan::{Lan, is_lan, name_ok};
use tokio::time::Instant;

/// How long a chosen LAN path is reused without a new probe.
pub const LAN_TTL: Duration = Duration::from_secs(600);
/// How long a Tailscale fallback is reused: short, so a LAN path that returns is found.
pub const FALLBACK_TTL: Duration = Duration::from_secs(60);

/// What the path is for, with its port; the identity check depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    Ssh(u16),
    Tls(u16),
}

impl Service {
    pub fn port(self) -> u16 {
        match self {
            Service::Ssh(p) | Service::Tls(p) => p,
        }
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Service::Ssh(p) => write!(f, "ssh port {p}"),
            Service::Tls(p) => write!(f, "tls port {p}"),
        }
    }
}

/// Where a candidate endpoint came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `[[lan.peer]] endpoints`.
    Config,
    /// Tailscale's direct endpoint for the peer.
    Via,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Config => "config",
            Source::Via => "tailscale-via",
        }
    }
}

/// The result of an identity check of one endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    /// The endpoint is the named peer.
    Verified,
    /// The endpoint proved to be something else (another host key, a certificate for
    /// another name).
    Mismatch(String),
    /// Nothing to check against, or the check could not finish.
    Unverified(String),
}

/// The network looks the resolver makes. [`system::System`] is the real one.
pub trait Probe: Sync {
    /// Tailscale's direct endpoint address for `peer`, if the path is direct.
    fn via(&self, peer: &str) -> impl Future<Output = Option<IpAddr>> + Send;
    /// Whether `addr` accepts a TCP connection within the probe deadline.
    fn answers(&self, addr: SocketAddr) -> impl Future<Output = bool> + Send;
    /// Whether `addr` is `peer` for `service`.
    fn identity(
        &self,
        peer: &str,
        addr: SocketAddr,
        service: Service,
    ) -> impl Future<Output = Identity> + Send;
}

/// What became of one candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Chosen,
    /// Passed, but an earlier candidate was chosen.
    Usable,
    /// No answer within the probe deadline.
    Silent,
    Mismatch(String),
    Unverified(String),
    /// Tailscale's endpoint is not on the LAN (a public or NAT-traversed address).
    NotLan,
    /// Not probed: a configured endpoint already passed.
    Skipped,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Chosen => f.write_str("chosen"),
            Outcome::Usable => f.write_str("usable, not preferred"),
            Outcome::Silent => f.write_str("silent"),
            Outcome::Mismatch(d) => write!(f, "identity mismatch: {d}"),
            Outcome::Unverified(d) => write!(f, "unverified: {d}"),
            Outcome::NotLan => f.write_str("not a LAN address"),
            Outcome::Skipped => f.write_str("not probed, a configured endpoint passed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub addr: SocketAddr,
    pub source: Source,
    pub outcome: Outcome,
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.addr,
            self.source.as_str(),
            self.outcome
        )
    }
}

/// The chosen path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Lan(SocketAddr),
    /// Connect to the peer's Tailscale name.
    Tailscale,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub peer: String,
    pub service: Service,
    pub path: Path,
    /// Every candidate, in preference order.
    pub candidates: Vec<Candidate>,
    /// Served from the cache, without a probe.
    pub cached: bool,
}

impl Resolution {
    pub fn source(&self) -> Option<Source> {
        self.candidates
            .iter()
            .find(|c| c.outcome == Outcome::Chosen)
            .map(|c| c.source)
    }
}

impl fmt::Display for Resolution {
    /// One line: `peer-a ssh port N: lan ADDR (config)` or `peer-a ssh port N: tailscale`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: ", self.peer, self.service)?;
        match (self.path, self.source()) {
            (Path::Lan(a), Some(s)) => write!(f, "lan {a} ({})", s.as_str())?,
            (Path::Lan(a), None) => write!(f, "lan {a}")?,
            (Path::Tailscale, _) => f.write_str("tailscale")?,
        }
        if self.cached {
            f.write_str(" (cached)")?;
        }
        Ok(())
    }
}

type Key = (String, Service);

/// Resolves and caches paths. One per process; cheap to share by reference.
pub struct Resolver<P> {
    pub(crate) probe: P,
    lan: Lan,
    cache: Mutex<HashMap<Key, (Instant, Resolution)>>,
}

impl<P: Probe> Resolver<P> {
    pub fn new(lan: Lan, probe: P) -> Self {
        Self {
            probe,
            lan,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The network looks this resolver makes.
    pub fn probe(&self) -> &P {
        &self.probe
    }

    /// The probe deadline per step.
    pub fn step(&self) -> Duration {
        Duration::from_millis(self.lan.probe_ms)
    }

    /// The path to `peer` for `service`, from the cache while it is fresh.
    pub async fn resolve(&self, peer: &str, service: Service) -> Resolution {
        let key = (peer.to_ascii_lowercase(), service);
        let now = Instant::now();
        if let Some((until, r)) = self.cache.lock().unwrap().get(&key)
            && now < *until
        {
            let mut r = r.clone();
            r.cached = true;
            tracing::debug!("path {r}");
            return r;
        }
        let r = self.probe_now(peer, service).await;
        let ttl = match r.path {
            Path::Lan(_) => LAN_TTL,
            Path::Tailscale => FALLBACK_TTL,
        };
        self.cache
            .lock()
            .unwrap()
            .insert(key, (Instant::now() + ttl, r.clone()));
        r
    }

    /// Drops every cached path to `peer`: its connection failed, so the next resolve
    /// probes again.
    pub fn forget(&self, peer: &str) {
        let peer = peer.to_ascii_lowercase();
        self.cache.lock().unwrap().retain(|(p, _), _| *p != peer);
    }

    async fn probe_now(&self, peer: &str, service: Service) -> Resolution {
        let mut r = Resolution {
            peer: peer.to_string(),
            service,
            path: Path::Tailscale,
            candidates: Vec::new(),
            cached: false,
        };
        if !name_ok(peer) {
            tracing::debug!(peer, "not a DNS name; no LAN candidates");
            return r;
        }
        let port = service.port();
        let row = self.lan.peer(peer);
        let configured: Vec<SocketAddr> = row
            .map(|p| {
                p.endpoints
                    .iter()
                    .map(|ip| SocketAddr::new(*ip, port))
                    .collect()
            })
            .unwrap_or_default();
        let use_via = row.is_none_or(|p| p.via);
        let via = async {
            if use_via {
                self.probe.via(peer).await
            } else {
                None
            }
        };
        let checks =
            futures::future::join_all(configured.iter().map(|a| self.check(peer, *a, service)));
        let (via, outcomes) = futures::join!(via, checks);
        r.candidates = configured
            .into_iter()
            .zip(outcomes)
            .map(|(addr, outcome)| Candidate {
                addr,
                source: Source::Config,
                outcome,
            })
            .collect();
        if let Some(ip) = via {
            let addr = SocketAddr::new(ip, port);
            let passed = r.candidates.iter().any(|c| c.outcome == Outcome::Usable);
            if r.candidates.iter().all(|c| c.addr != addr) {
                let outcome = if !is_lan(ip) {
                    Outcome::NotLan
                } else if passed {
                    Outcome::Skipped
                } else {
                    self.check(peer, addr, service).await
                };
                r.candidates.push(Candidate {
                    addr,
                    source: Source::Via,
                    outcome,
                });
            }
        }
        if let Some(c) = r
            .candidates
            .iter_mut()
            .find(|c| c.outcome == Outcome::Usable)
        {
            c.outcome = Outcome::Chosen;
            r.path = Path::Lan(c.addr);
        }
        for c in &r.candidates {
            match &c.outcome {
                Outcome::Mismatch(d) => tracing::warn!(
                    peer,
                    endpoint = %c.addr,
                    source = c.source.as_str(),
                    "LAN endpoint is not {peer}: {d}; not used"
                ),
                Outcome::Unverified(d) => tracing::info!(
                    peer,
                    endpoint = %c.addr,
                    source = c.source.as_str(),
                    "LAN endpoint unverified: {d}; not used"
                ),
                _ => {}
            }
        }
        tracing::info!("path {r}");
        r
    }

    async fn check(&self, peer: &str, addr: SocketAddr, service: Service) -> Outcome {
        if !self.probe.answers(addr).await {
            return Outcome::Silent;
        }
        match self.probe.identity(peer, addr, service).await {
            Identity::Verified => Outcome::Usable,
            Identity::Mismatch(d) => Outcome::Mismatch(d),
            Identity::Unverified(d) => Outcome::Unverified(d),
        }
    }
}

#[cfg(test)]
mod tests;
