mod hub;
mod linux;
mod managed;
mod plan;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    io::{Read, stdin},
    net::Ipv4Addr,
    path::PathBuf,
};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    machine: String,
    account: String,
    uid: u32,
    home: PathBuf,
    host: String,
    listen: Ipv4Addr,
    loopback: Ipv4Addr,
    client: u16,
    local: u16,
    monitor: u16,
    memory_mib: u32,
    file_mib: u32,
}

impl Profile {
    fn monitor_addr(&self) -> std::net::SocketAddrV4 {
        std::net::SocketAddrV4::new(self.loopback, self.monitor)
    }
    fn memory_bytes(&self) -> u64 {
        u64::from(self.memory_mib) << 20
    }
    fn file_bytes(&self) -> u64 {
        u64::from(self.file_mib) << 20
    }
    fn ports(&self) -> [u16; 3] {
        [self.client, self.local, self.monitor]
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            self.uid != 0
                && !self.account.is_empty()
                && !self.account.starts_with('-')
                && self
                    .account
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c)),
            "invalid account"
        );
        let home = self.home.to_str().context("home")?;
        ensure!(
            self.home.is_absolute()
                && home.len() > 1
                && home
                    .split('/')
                    .skip(1)
                    .all(|part| !matches!(part, "" | "." | "..")
                        && part
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))),
            "invalid home"
        );
        let [a, b, ..] = self.listen.octets();
        ensure!(
            self.listen.is_private() || (a == 100 && (64..128).contains(&b)),
            "private client address required"
        );
        ensure!(self.loopback.is_loopback(), "loopback address required");
        let mut ports = self.ports();
        ports.sort();
        ensure!(
            ports[0] >= 1024 && ports[0] != ports[1] && ports[1] != ports[2],
            "invalid or duplicate ports"
        );
        ensure!(
            (64..=4096).contains(&self.memory_mib) && (64..=65536).contains(&self.file_mib),
            "JetStream limits outside pilot bounds"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Prepare,
    Apply,
    Verify,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mode = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [s] if s == "prepare" => Mode::Prepare,
        [s] if s == "apply" => Mode::Apply,
        [s] if s == "verify" => Mode::Verify,
        _ => anyhow::bail!("usage: hgl-v3-linux prepare|apply|verify < profile"),
    };
    let mut text = String::new();
    stdin().take(16385).read_to_string(&mut text)?;
    ensure!(text.len() <= 16384, "oversized profile");
    let profile: Profile = toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid profile"))?;
    profile.validate()?;
    let host = linux::Host::open(&profile)?;
    plan::run(&profile, &host, mode).await
}
