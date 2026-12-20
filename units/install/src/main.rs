mod client;
mod conf;
mod doctor;
mod files;
pub mod forge;
mod hub;
mod isolation;
mod linux;
mod login;
mod managed;
mod plan;
mod requests;
pub mod sys;
mod tty;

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
    #[serde(default)]
    other_hosts: Vec<String>,
    #[serde(default)]
    remove_hosts: Vec<String>,
}

impl Profile {
    fn hosts(&self) -> Vec<String> {
        std::iter::once(self.host.clone())
            .chain(self.other_hosts.iter().cloned())
            .collect()
    }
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
        let mut names = std::collections::BTreeSet::new();
        for host in self.hosts().into_iter().chain(self.remove_hosts.clone()) {
            ensure!(
                hgl_ai_kit::hub::is_host(&host) && names.insert(host),
                "invalid or repeated host"
            );
        }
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
    Switch,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let args = args.iter().map(String::as_str).collect::<Vec<_>>();
    let mode = match args.as_slice() {
        ["install", "check-rights"] => return forge::check(input()?),
        ["install", "backup", src, dst] => return forge::backup(src.as_ref(), dst.as_ref(), None),
        ["install", "restore", src, dst, sha] => {
            return forge::backup(src.as_ref(), dst.as_ref(), Some(sha));
        }
        ["install"] | ["install", "prepare"] => Mode::Prepare,
        ["install", "apply"] => Mode::Apply,
        ["install", "verify"] => Mode::Verify,
        ["install", "switch", "--quiesced", "--effects-settled"] => Mode::Switch,
        ["install", "stage"] => return client::Host::open()?.stage(input()?),
        ["install", "root", bridge, user] => return login::root_script(bridge, user),
        [
            "install",
            "login",
            account,
            "--runtime",
            runtime,
            "--user",
            user,
            rest @ ..,
        ] if matches!(rest, [] | ["--pasted"]) => {
            let mut host = client::Host::open()?;
            return login::install(
                &mut host,
                account,
                runtime,
                user,
                !rest.is_empty() || *runtime == "claude",
            );
        }
        ["doctor"] | ["doctor", "--json"] | ["--json", "doctor"] => {
            let host = client::Host::open()?;
            let checks = doctor::run(&host).await?;
            if args.contains(&"--json") {
                println!("{}", serde_json::to_string(&checks)?);
            } else {
                for c in &checks {
                    println!("{}", c.line().replace(char::is_control, " "));
                }
            }
            ensure!(
                !hgl_ai_kit::way::any_fail(&checks),
                "one or more checks failed"
            );
            return Ok(());
        }
        ["help", "install"] | ["install", "--help"] | ["help", "doctor"] => {
            println!(
                "install prepare|apply|verify|stage < profile\ninstall login ACCOUNT --runtime RUNTIME --user USER [--pasted]\ninstall root BRIDGE USER\ninstall switch --quiesced --effects-settled < profile\ninstall check-rights < report\ninstall backup SRC DEST\ninstall restore SRC DEST MANIFEST_SHA256\ndoctor [--json]"
            );
            return Ok(());
        }
        _ => anyhow::bail!("expected install or doctor, see help install"),
    };
    let profile: Profile = input()?;
    profile.validate()?;
    let host = linux::Host::open(&profile)?;
    plan::run(&profile, &host, mode).await
}

fn input<T: serde::de::DeserializeOwned>() -> Result<T> {
    let mut text = String::new();
    stdin().take(65537).read_to_string(&mut text)?;
    ensure!(text.len() <= 65536, "oversized profile");
    toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid profile"))
}
