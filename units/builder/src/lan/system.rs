//! The real [`Probe`]: `tailscale ping`, a TCP connect, `ssh-keyscan` against
//! `known_hosts`, and a TLS handshake verified for the Tailscale name.

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;

use super::{Identity, Probe, Service};

pub struct System {
    /// Deadline of each step.
    pub step: Duration,
    pub(crate) operating: crate::operating::Live,
    /// Files holding pinned ssh host keys, as ssh reads them.
    pub known_hosts: Vec<PathBuf>,
}

impl System {
    pub fn new(step: Duration) -> Self {
        let mut known_hosts = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            let ssh = PathBuf::from(home).join(".ssh");
            known_hosts.push(ssh.join("known_hosts"));
            known_hosts.push(ssh.join("known_hosts2"));
        }
        known_hosts.push("/etc/ssh/ssh_known_hosts".into());
        known_hosts.push("/etc/ssh/ssh_known_hosts2".into());
        Self {
            step,
            known_hosts,
            operating: Default::default(),
        }
    }

    fn deadline(&self) -> Duration {
        self.operating
            .read()
            .probe_ms
            .map_or(self.step, Duration::from_millis)
    }

    async fn output(&self, cmd: &mut Command, limit: Duration) -> Option<String> {
        cmd.stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let out = timeout(limit, cmd.output()).await.ok()?.ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    async fn pinned(&self, host: &str) -> HashSet<(String, String)> {
        let mut keys = HashSet::new();
        for file in self.known_hosts.iter().filter(|f| f.is_file()) {
            let mut cmd = Command::new("ssh-keygen");
            cmd.arg("-F").arg(host).arg("-f").arg(file);
            if let Some(out) = self.output(&mut cmd, self.deadline()).await {
                keys.extend(key_set(&out));
            }
        }
        keys
    }

    async fn ssh_identity(&self, peer: &str, addr: SocketAddr) -> Identity {
        let host = match addr.port() {
            22 => peer.to_string(),
            p => format!("[{peer}]:{p}"),
        };
        let pinned = self.pinned(&host).await;
        if pinned.is_empty() {
            return Identity::Unverified(format!("no host key pinned for {host}"));
        }
        let deadline = self.deadline();
        let secs = deadline.as_secs_f64().ceil().max(1.0) as u64;
        let mut cmd = Command::new("ssh-keyscan");
        cmd.arg("-T")
            .arg(secs.to_string())
            .arg("-p")
            .arg(addr.port().to_string())
            .arg(addr.ip().to_string());
        let limit = Duration::from_secs(secs) + deadline;
        let scanned = self
            .output(&mut cmd, limit)
            .await
            .map(|o| key_set(&o))
            .unwrap_or_default();
        if scanned.is_empty() {
            Identity::Unverified("no host key from ssh-keyscan".into())
        } else if scanned.is_disjoint(&pinned) {
            Identity::Mismatch(format!("host key is not one pinned for {host}"))
        } else {
            Identity::Verified
        }
    }

    async fn tls_identity(&self, peer: &str, addr: SocketAddr) -> Identity {
        use rustls_platform_verifier::ConfigVerifierExt as _;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let Ok(name) = rustls::pki_types::ServerName::try_from(peer.to_string()) else {
            return Identity::Unverified("not a TLS server name".into());
        };
        let config = match rustls::ClientConfig::with_platform_verifier() {
            Ok(c) => c,
            Err(e) => return Identity::Unverified(format!("no TLS verifier: {e}")),
        };
        let Ok(Ok(tcp)) = timeout(self.deadline(), TcpStream::connect(addr)).await else {
            return Identity::Unverified("no answer for the TLS handshake".into());
        };
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        match timeout(self.deadline(), connector.connect(name, tcp)).await {
            Ok(Ok(_)) => Identity::Verified,
            Ok(Err(e)) => {
                let cert = e
                    .get_ref()
                    .and_then(|i| i.downcast_ref::<rustls::Error>())
                    .is_some_and(|r| matches!(r, rustls::Error::InvalidCertificate(_)));
                if cert {
                    Identity::Mismatch(format!("certificate does not verify for {peer}: {e}"))
                } else {
                    Identity::Unverified(format!("TLS handshake failed: {e}"))
                }
            }
            Err(_) => Identity::Unverified("TLS handshake timed out".into()),
        }
    }
}

impl Probe for System {
    async fn via(&self, peer: &str) -> Option<IpAddr> {
        let deadline = self.deadline();
        // `tailscale ping` stops at the first direct pong; DERP pongs come first.
        let mut cmd = Command::new("tailscale");
        cmd.arg("ping")
            .arg("--c")
            .arg("3")
            .arg("--timeout")
            .arg(format!("{}ms", deadline.as_millis()))
            .arg(peer);
        let out = self.output(&mut cmd, deadline * 4).await?;
        parse_via(&out)
    }

    async fn answers(&self, addr: SocketAddr) -> bool {
        matches!(
            timeout(self.deadline(), TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )
    }

    async fn identity(&self, peer: &str, addr: SocketAddr, service: Service) -> Identity {
        match service {
            Service::Ssh(_) => self.ssh_identity(peer, addr).await,
            Service::Tls(_) => self.tls_identity(peer, addr).await,
        }
    }
}

/// The last direct endpoint in `tailscale ping` output
/// (`pong from peer-a (100.x.y.z) via 192.0.2.4:41641 in 1ms`); none when every pong
/// came through DERP.
pub fn parse_via(out: &str) -> Option<IpAddr> {
    out.lines().rev().find_map(|l| {
        let rest = &l[l.find(" via ")? + 5..];
        let ep = rest.split_whitespace().next()?;
        ep.parse::<SocketAddr>().ok().map(|a| a.ip())
    })
}

/// `(type, key)` of each plain key line in `known_hosts` or `ssh-keyscan` form. Comments
/// and marked lines (`@cert-authority`, `@revoked`) pin nothing.
pub fn key_set(text: &str) -> HashSet<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let mut t = l.split_whitespace();
            let host = t.next()?;
            if host.starts_with('#') || host.starts_with('@') {
                return None;
            }
            Some((t.next()?.to_string(), t.next()?.to_string()))
        })
        .collect()
}
