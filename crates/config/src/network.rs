//! Defaults shared by installation and the host-side network probes.
use serde::{Deserialize, Serialize};
use std::{num::NonZeroU16, sync::LazyLock};

#[derive(Deserialize)]
pub struct InstallNetwork {
    pub server: ServerNetwork,
    pub console: ConsoleNetwork,
    pub egress: Egress,
}

#[derive(Deserialize)]
pub struct ServerNetwork {
    pub listen: String,
    pub port: u16,
    pub websocket_port: u16,
}

#[derive(Deserialize)]
pub struct ConsoleNetwork {
    pub listen: String,
    pub url: String,
    pub websocket_path: String,
}

pub static DEFAULTS: LazyLock<InstallNetwork> = LazyLock::new(|| {
    toml::from_str(include_str!("../examples/install-network.toml"))
        .expect("install network profile")
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Egress {
    #[serde(default = "proxy_port")]
    pub proxy_port: NonZeroU16,
    /// DNS name for the fetch reachability check. The profile fixes the transport port.
    #[serde(default = "registry_probe_host")]
    pub registry_probe_host: String,
}

fn proxy_port() -> NonZeroU16 {
    DEFAULTS.egress.proxy_port
}
fn registry_probe_host() -> String {
    DEFAULTS.egress.registry_probe_host.clone()
}

impl Default for Egress {
    fn default() -> Self {
        DEFAULTS.egress.clone()
    }
}

impl Egress {
    pub fn is_default(&self) -> bool {
        self == &DEFAULTS.egress
    }
    pub fn validate(&self) -> Result<(), String> {
        let host = &self.registry_probe_host;
        if host.is_empty()
            || host.len() > 253
            || !host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return Err("egress.registry_probe_host must be a DNS name without a port".into());
        }
        Ok(())
    }
}
