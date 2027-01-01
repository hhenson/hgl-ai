//! The path of a proxy builder's master connection to a remote (hgl-ai#1159 slice 2,
//! docs/lan-paths.md). The master carries ordinary commands and bulk transfers. Windows
//! PowerShell stdin sessions use fresh connections to the same selected endpoint.
//!
//! Before it starts a master, the supervisor asks [`connect`] for the path. The remote's
//! Tailscale name is its `HostName` in the user's ssh configuration (`ssh -G ALIAS`). A
//! LAN path dials the endpoint with `HostKeyAlias` set to that name, so ssh still checks
//! the host key pinned to the name. A LAN master that does not come up is forgotten and
//! the alias is dialled as configured (Tailscale). An ssh configuration that picks its own
//! route (`ProxyCommand`, `ProxyJump`, `HostKeyAlias`, an address as `HostName`) is used
//! as it is.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::lan::{Path, Probe, Resolver, Service, system::System};

/// What a master dials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dial {
    /// The ssh alias, as the user's ssh configuration resolves it.
    Alias,
    /// A LAN endpoint; the host key is checked against `key_alias`.
    Lan { addr: SocketAddr, key_alias: String },
}

impl Dial {
    /// The ssh options this dial adds to the master's command.
    pub fn opts(&self) -> Vec<String> {
        match self {
            Dial::Alias => Vec::new(),
            Dial::Lan { addr, key_alias } => vec![
                format!("HostName={}", addr.ip()),
                format!("Port={}", addr.port()),
                format!("HostKeyAlias={key_alias}"),
                "CheckHostIP=no".into(),
            ],
        }
    }
}

/// The remote as the user's ssh configuration names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// `HostName`: the remote's Tailscale name.
    pub name: String,
    pub port: u16,
    /// The configuration picks its own route; why. The alias is dialled as it is.
    pub own: Option<String>,
}

impl Target {
    /// The name ssh looks the host key up under: `name`, or `[name]:port` off port 22.
    pub fn key_alias(&self) -> String {
        match self.port {
            22 => self.name.clone(),
            p => format!("[{}]:{p}", self.name),
        }
    }
}

/// The target in `ssh -G` output (`keyword value` lines, keywords in lower case; `ssh -G`
/// always prints `hostname` and `port`).
pub fn target(config: &str) -> Option<Target> {
    let mut name = None;
    let mut port = None;
    let mut own = None;
    for line in config.lines() {
        let Some((k, v)) = line.trim().split_once(' ') else {
            continue;
        };
        let v = v.trim();
        match k {
            "hostname" => name = Some(v.to_string()),
            "port" => port = Some(v.parse().ok()?),
            "proxycommand" | "proxyjump" | "hostkeyalias"
                if !v.eq_ignore_ascii_case("none") && own.is_none() =>
            {
                own = Some(format!("{k} is set"));
            }
            _ => {}
        }
    }
    let name = name.filter(|n| !n.is_empty())?;
    if own.is_none() && name.parse::<std::net::IpAddr>().is_ok() {
        own = Some("hostname is an address, not a Tailscale name".into());
    }
    Some(Target {
        name,
        port: port?,
        own,
    })
}

/// Connects through `dial` on the path the resolver chooses for `target`, falling back to
/// the alias when a LAN master does not come up. Returns the path taken, for the log.
pub async fn connect<P, F, Fut>(
    resolver: &Resolver<P>,
    label: &str,
    target: Option<&Target>,
    mut dial: F,
) -> Result<String, String>
where
    P: Probe,
    F: FnMut(Dial) -> Fut,
    Fut: Future<Output = Result<(), String>>,
{
    let Some(t) = target else {
        dial(Dial::Alias).await?;
        return Ok("ssh alias (no HostName in the ssh configuration)".into());
    };
    if let Some(why) = &t.own {
        dial(Dial::Alias).await?;
        return Ok(format!("ssh alias ({why})"));
    }
    let r = resolver.resolve(&t.name, Service::Ssh(t.port)).await;
    let Path::Lan(addr) = r.path else {
        dial(Dial::Alias).await?;
        return Ok(r.to_string());
    };
    let lan = Dial::Lan {
        addr,
        key_alias: t.key_alias(),
    };
    match dial(lan).await {
        Ok(()) => Ok(r.to_string()),
        Err(e) => {
            tracing::warn!(
                remote = label,
                endpoint = %addr,
                "master over the LAN did not come up: {e}; using tailscale"
            );
            resolver.forget(&t.name);
            dial(Dial::Alias).await?;
            Ok(format!(
                "{} {}: tailscale (lan {addr} failed)",
                t.name,
                Service::Ssh(t.port)
            ))
        }
    }
}

/// The real router of a builder's remotes: the resolver of `[lan]` and the ssh program.
pub struct Router {
    resolver: Resolver<System>,
    program: PathBuf,
}

impl Router {
    pub fn new(lan: crate::config::lan::Lan, program: PathBuf) -> Self {
        let step = Duration::from_millis(lan.probe_ms);
        Self {
            resolver: Resolver::new(lan, System::new(step)),
            program,
        }
    }

    pub(crate) fn with_operating(mut self, operating: crate::operating::Live) -> Self {
        self.resolver.probe.operating = operating;
        self
    }

    /// `ssh -G ALIAS`, parsed; `None` when it fails.
    pub async fn target(&self, alias: &str) -> Option<Target> {
        let mut c = tokio::process::Command::new(&self.program);
        c.args(["-G", "--", alias])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(10), c.output())
            .await
            .ok()?
            .ok()?;
        if !out.status.success() {
            return None;
        }
        target(&String::from_utf8_lossy(&out.stdout))
    }

    /// Starts `conn`'s master on the chosen path; see [`connect`].
    pub async fn connect(&self, conn: &std::sync::Arc<super::ssh::Conn>) -> Result<String, String> {
        let t = self.target(conn.alias()).await;
        connect(&self.resolver, &conn.label, t.as_ref(), |d| {
            let c = conn.clone();
            async move {
                tokio::task::spawn_blocking(move || c.connect_via(&d))
                    .await
                    .map_err(|e| e.to_string())?
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests;
