//! Adopt the account and paths prepared by the platform bootstrap. A
//! reviewed entry point is an input, never a command line from the profile.
pub(crate) mod build_home;
pub(crate) mod deploy_setup;
pub(crate) mod launch;
mod load;
pub(crate) mod mac;
pub(crate) mod mac_budget;
pub(crate) mod mac_host;
mod pins;
mod program;
pub(crate) mod programs;
pub(crate) mod single_user;
mod tuning;
use crate::{
    files,
    managed::Managed,
    refusal::{Cause, Found, Root, Told, look, parsed, real_home, told, typed},
    sys::{Cmd, RealSystem, System, Within, shell_quote},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    hub::{cred::Credential, is_head, is_host, new_id},
    testing::player::UnitToml,
};
crate::integration_items! {
#[cfg(all(test, feature = "integration"))]
pub(crate) use launch::{
    INTERRUPT,
    fixtures::{install_workers, stage_workers},
};
}
pub(crate) use mac::Role;
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

/// Keep a secret that `install landing` made. An existing file stays, and this
/// refuses it, unless `replace` is set.
pub fn keep_secret(home: &Path, path: &Path, secret: &str, replace: bool) -> Result<()> {
    ensure!(!secret.trim().is_empty(), "no secret");
    let managed = Managed::new(home, unsafe { libc::geteuid() });
    let dir = path.parent().context("no directory")?;
    ensure!(dir.starts_with(home), "a secret belongs under this home");
    let missing: Vec<_> = dir.ancestors().take_while(|d| !d.exists()).collect();
    for dir in missing.into_iter().rev() {
        managed.mkdir(dir)?;
    }
    let old = if replace { managed.read(path)? } else { None };
    managed.write(path, secret, old.as_deref())
}

/// A secret file of this home, read as strictly as it is written.
pub fn secret(home: &Path, path: &Path) -> Result<String> {
    ensure!(path.starts_with(home), "a secret belongs under this home");
    let managed = Managed::new(home, unsafe { libc::geteuid() });
    let text = managed.read(path)?;
    text.with_context(|| format!("{} is gone", path.display()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    host: String,
    machine: String,
    user: String,
    endpoint: String,
    #[serde(default)]
    program: BTreeMap<String, Program>,
    /// Landing commit, then `<unit>/unit.toml` or `release/release.toml`.
    #[serde(default)]
    manifests: BTreeMap<String, BTreeMap<String, Policy>>,
    landing: Option<Policy>,
    tree: Option<Tree>,
    #[serde(default)]
    skills: BTreeMap<String, Policy>,
    limits: Option<Figures>,
    /// Remote hosts whose expired worker heartbeats doctor reports as away.
    intermittent_hosts: Option<Vec<String>>,
    /// The workers' forge user, from `install landing` alone.
    worker: Option<crate::worker::Worker>,
    /// The contract tree of the workers' build, in a Mac's build home.
    contracts: Option<Policy>,
    /// What doctor looks for in a Mac's build home.
    build_home: Option<build_home::BuildHome>,
    /// The volumes that the bridge reports.
    load: Option<load::Load>,
    /// The figures of the bridge.
    bridge: Option<tuning::Bridge>,
}
/// The tables of the host file that a stage gives anew.
struct Tables {
    load: Option<toml::Value>,
    tuning: Option<toml::Value>,
}
/// Figures of the host that the owner can stage. Each command reads those in force. All but
/// the first are written only where staged, so that an installer from before them reads the
/// rest.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// How long an adaptor's `describe` or `usage` may run. The adaptor must end its CLI itself:
    /// a CLI outlives an adaptor that is killed first, and keeps the account's login.
    pub adaptor_seconds: u32,
    /// How long any other command may run.
    #[serde(skip_serializing_if = "is_command")]
    pub command_seconds: u32,
    /// How long doctor waits for a service's health report.
    #[serde(skip_serializing_if = "is_health")]
    pub health_seconds: u32,
    /// How long `install start` waits for a started service's health report.
    #[serde(skip_serializing_if = "is_start_health")]
    pub start_health_seconds: u32,
    /// The oldest reading of a login's usage that doctor accepts.
    #[serde(skip_serializing_if = "is_usage_age")]
    pub usage_age_seconds: u32,
    /// The largest program or manifest that stage takes.
    #[serde(skip_serializing_if = "is_program")]
    pub program_mib: u32,
    /// From how full the hub's store is doctor warns, and from where it fails.
    #[serde(skip_serializing_if = "is_store_warn")]
    pub store_warn_percent: u32,
    #[serde(skip_serializing_if = "is_store_fail")]
    pub store_fail_percent: u32,
    /// Of the services that `install pair` writes.
    #[serde(skip_serializing_if = "crate::pair::Limits::is_default")]
    pub pair: crate::pair::Limits,
}
const LIMITS: Limits = Limits {
    adaptor_seconds: 300,
    command_seconds: crate::sys::TIME_LIMIT.as_secs() as u32,
    health_seconds: 20,
    start_health_seconds: 90,
    usage_age_seconds: 300,
    program_mib: 512,
    store_warn_percent: 60,
    store_fail_percent: 85,
    pair: crate::pair::Limits::DEFAULT,
};
fn is_command(seconds: &u32) -> bool {
    *seconds == LIMITS.command_seconds
}
fn is_health(seconds: &u32) -> bool {
    *seconds == LIMITS.health_seconds
}
fn is_start_health(seconds: &u32) -> bool {
    *seconds == LIMITS.start_health_seconds
}
fn is_usage_age(seconds: &u32) -> bool {
    *seconds == LIMITS.usage_age_seconds
}
fn is_program(mib: &u32) -> bool {
    *mib == LIMITS.program_mib
}
fn is_store_warn(percent: &u32) -> bool {
    *percent == LIMITS.store_warn_percent
}
fn is_store_fail(percent: &u32) -> bool {
    *percent == LIMITS.store_fail_percent
}
/// `[limits]` of a stage. A figure that it does not name stays as it is.
#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Figures {
    adaptor_seconds: Option<u32>,
    command_seconds: Option<u32>,
    health_seconds: Option<u32>,
    start_health_seconds: Option<u32>,
    usage_age_seconds: Option<u32>,
    program_mib: Option<u32>,
    store_warn_percent: Option<u32>,
    store_fail_percent: Option<u32>,
    pair: Option<crate::pair::Figures>,
}
impl Figures {
    fn any(self) -> bool {
        let figures = [
            self.adaptor_seconds,
            self.command_seconds,
            self.health_seconds,
            self.start_health_seconds,
            self.usage_age_seconds,
            self.program_mib,
            self.store_warn_percent,
            self.store_fail_percent,
        ];
        figures.iter().any(Option::is_some) || self.pair.is_some()
    }

    fn over(self, now: Limits, role: Role) -> Result<Limits> {
        let hubs = [
            self.health_seconds,
            self.start_health_seconds,
            self.store_warn_percent,
            self.store_fail_percent,
        ];
        ensure!(
            role == Role::Hub || (hubs.iter().all(Option::is_none) && self.pair.is_none()),
            "limits.health_seconds, limits.start_health_seconds, limits.store_warn_percent, limits.store_fail_percent and limits.pair act on the hub's host alone"
        );
        let limits = Limits {
            adaptor_seconds: self.adaptor_seconds.unwrap_or(now.adaptor_seconds),
            command_seconds: self.command_seconds.unwrap_or(now.command_seconds),
            health_seconds: self.health_seconds.unwrap_or(now.health_seconds),
            start_health_seconds: self
                .start_health_seconds
                .unwrap_or(now.start_health_seconds),
            usage_age_seconds: self.usage_age_seconds.unwrap_or(now.usage_age_seconds),
            program_mib: self.program_mib.unwrap_or(now.program_mib),
            store_warn_percent: self.store_warn_percent.unwrap_or(now.store_warn_percent),
            store_fail_percent: self.store_fail_percent.unwrap_or(now.store_fail_percent),
            pair: self.pair.map_or(now.pair, |pair| pair.over(now.pair)),
        };
        limits.validate()?;
        Ok(limits)
    }
}
/// What a seat adaptor allows itself at most, by its own defaults: two probes of its CLI, each of
/// 120 s, then the kit's grace for the CLI to go and 2 s for its output. A staged adaptor has no
/// other settings, so a lower limit could only cut one short.
fn adaptor_seconds_least() -> u32 {
    let grace = hgl_ai_kit::adaptor::proc::Limits::default().kill_grace;
    2 * (120 + grace.as_secs() as u32 + 2)
}
/// Less would leave the probes of cap no time to start.
const COMMAND_SECONDS_LEAST: u32 = 10;
/// Bounds for `install start`'s health-report wait.
const START_HEALTH_SECONDS: std::ops::RangeInclusive<u32> = 1..=3600;
impl Default for Limits {
    fn default() -> Self {
        LIMITS
    }
}
async fn client_rules(
    hub: &dyn hgl_ai_kit::Hub,
    host: &str,
) -> Result<serde_json::Map<String, serde_json::Value>> {
    let Some(doc) = hub.doc_get("doc.rules.rules").await? else {
        return Ok(Default::default());
    };
    let mut row = doc.value;
    for key in ["install", "client", host] {
        let Some(value) = row
            .as_object_mut()
            .context("expected a rules object")?
            .remove(key)
        else {
            return Ok(Default::default());
        };
        row = value;
    }
    match row {
        serde_json::Value::Object(row) => Ok(row),
        _ => anyhow::bail!("expected an install.client host object"),
    }
}

fn rule_figure(
    row: &serde_json::Map<String, serde_json::Value>,
    host: &str,
    key: &str,
    fallback: u32,
) -> Result<u32> {
    match row.get(key) {
        Some(value) => serde_json::from_value(value.clone())
            .with_context(|| format!("invalid install.client.{host}.{key}")),
        None => Ok(fallback),
    }
}

impl Limits {
    pub async fn connected_start_health(
        self,
        hub: &dyn hgl_ai_kit::Hub,
        host: &str,
    ) -> Result<u32> {
        let row = client_rules(hub, host).await?;
        let seconds = rule_figure(
            &row,
            host,
            "start_health_seconds",
            self.start_health_seconds,
        )?;
        ensure!(
            START_HEALTH_SECONDS.contains(&seconds),
            "install.client.{host}.start_health_seconds must be 1 to 3600"
        );
        Ok(seconds)
    }

    pub async fn connected_health(self, hub: &dyn hgl_ai_kit::Hub, host: &str) -> Result<u32> {
        let row = client_rules(hub, host).await?;
        let seconds = rule_figure(&row, host, "health_seconds", self.health_seconds)?;
        ensure!(
            seconds > 0,
            "install.client.{host}.health_seconds must be at least 1"
        );
        Ok(seconds)
    }

    /// Effective figures for doctor, with the host file as the fallback.
    pub async fn connected(self, hub: &dyn hgl_ai_kit::Hub, host: &str) -> Result<Self> {
        let row = client_rules(hub, host).await?;
        let figure = |key, fallback| rule_figure(&row, host, key, fallback);
        let limits = Self {
            adaptor_seconds: figure("adaptor_seconds", self.adaptor_seconds)?,
            command_seconds: figure("command_seconds", self.command_seconds)?,
            health_seconds: figure("health_seconds", self.health_seconds)?,
            start_health_seconds: figure("start_health_seconds", self.start_health_seconds)?,
            usage_age_seconds: figure("usage_age_seconds", self.usage_age_seconds)?,
            store_warn_percent: figure("store_warn_percent", self.store_warn_percent)?,
            store_fail_percent: figure("store_fail_percent", self.store_fail_percent)?,
            ..self
        };
        limits.validate()?;
        Ok(limits)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    fn validate(&self) -> Result<()> {
        let least = adaptor_seconds_least();
        ensure!(
            self.adaptor_seconds >= least,
            "limits.adaptor_seconds must be at least {least}, the adaptors' own limits together"
        );
        ensure!(
            self.command_seconds >= COMMAND_SECONDS_LEAST,
            "limits.command_seconds must be at least {COMMAND_SECONDS_LEAST}"
        );
        ensure!(
            START_HEALTH_SECONDS.contains(&self.start_health_seconds),
            "limits.start_health_seconds must be {} to {}",
            START_HEALTH_SECONDS.start(),
            START_HEALTH_SECONDS.end()
        );
        for (name, figure) in [
            ("health_seconds", self.health_seconds),
            ("usage_age_seconds", self.usage_age_seconds),
            ("program_mib", self.program_mib),
        ] {
            ensure!(figure > 0, "limits.{name} must be at least 1");
        }
        let (warn, fail) = (self.store_warn_percent, self.store_fail_percent);
        ensure!(
            1 <= warn && warn < fail && fail <= 100,
            "limits.store_warn_percent ({warn}) must be at least 1 and below limits.store_fail_percent ({fail}), which is at most 100"
        );
        self.pair.validate()
    }

    /// The time that a probe gives cap. The rest is cap's own, to end the step.
    pub fn cap_time(&self) -> String {
        format!("{}s", u64::from(self.command_seconds) * 3 / 4)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tree {
    clone_url: String,
    branch_prefix: Option<String>,
    #[serde(default)]
    shared_places: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Program {
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    settings: toml::Table,
    /// Changes that the reviewed build holds, where a first start needs them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    includes: Vec<String>,
    /// Replace the staged program and its settings with these.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    replace: bool,
    manifest: PathBuf,
    path: PathBuf,
    sha256: String,
}
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub path: PathBuf,
    pub sha256: String,
}
/// The host's half of `install landing --policy`. Root has put the file there:
/// this login can only follow it.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Repin {
    pub path: PathBuf,
    /// The digest of the file that is there now.
    pub now: String,
    /// The digests that may be pinned until then.
    pub known: Vec<String>,
    /// Without it nothing changes.
    pub write: bool,
}
#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub host: String,
    pub user: String,
    pub endpoint: String,
    pub program: BTreeMap<String, String>,
    pub landing: Option<Policy>,
    #[serde(default)]
    pub logins: BTreeMap<String, Login>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub includes: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Limits::is_default")]
    pub limits: Limits,
    /// The public registration key each intermittent host was staged against.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub intermittent_hosts: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<crate::worker::Worker>,
    /// By worker, the digest of the contract tree that its settings name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    contracts: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "build_home::BuildHome::is_default")]
    build_home: build_home::BuildHome,
    files: BTreeMap<String, launch::Pin>,
}

impl Settings {
    // Only pinned manifests define installed groups. Directory discovery
    // is the CLI's job and can also see unstaged files.
    pub fn command_groups(&self, host: &Host) -> Result<BTreeMap<String, String>> {
        let root = host.commands().join("units");
        let mut owners = BTreeMap::new();
        for key in self.files.keys() {
            let path = host.home.join(key);
            if !path.starts_with(&root) || !path.ends_with("unit.toml") {
                continue;
            }
            let manifest = host
                .managed
                .read(&path)?
                .context("missing staged manifest")?;
            let unit: UnitToml = toml::from_str(&manifest)?;
            ensure!(
                path == root.join(&unit.name).join("unit.toml"),
                "wrong command owner"
            );
            for group in unit.commands {
                if let Some(old) = owners.insert(group, unit.name.clone()) {
                    ensure!(old == unit.name, "conflicting staged groups");
                }
            }
        }
        Ok(owners)
    }

    /// The program of the command `name`, if stage put it here.
    pub fn staged_command(&self, host: &Host, name: &str) -> Option<PathBuf> {
        let unit = host.commands().join("units").join(name);
        let path = unit.join(format!("bin/hgl-ai-{name}"));
        let key = path.strip_prefix(&host.home).ok()?.to_str()?;
        self.files.contains_key(key).then_some(path)
    }

    /// The program of `name` that stage put here and that runs outside a pair: that of its
    /// service, else that of its command, behind any launcher.
    fn program_of(&self, host: &Host, name: &str) -> Option<PathBuf> {
        let commands = host.commands();
        let unit = commands.join("units").join(name).join("bin");
        let front = if name == "cli" { "hgl-ai" } else { name };
        let mut places = vec![
            host.base.join("services/bin").join(name),
            unit.join(name),
            unit.join(format!("hgl-ai-{name}")),
            commands.join("bin").join(front),
            host.base.join("bin").join(name),
        ];
        if name == "cli" {
            places.rotate_left(3);
        }
        places.into_iter().find(|path| {
            let key = path.strip_prefix(&host.home).ok().and_then(Path::to_str);
            key.is_some_and(|key| self.files.contains_key(key))
        })
    }

    pub fn skill_paths(&self, home: &Path) -> Vec<String> {
        self.files
            .keys()
            .filter(|k| k.starts_with(".local/bin/v3/skills/"))
            .map(|k| home.join(k).display().to_string())
            .collect()
    }

    pub(crate) fn bootstrap(host: &str, user: &str, endpoint: &str) -> Self {
        Self {
            host: host.into(),
            user: user.into(),
            endpoint: endpoint.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Login {
    pub user: String,
    pub runtime: String,
    pub login_dir: bool,
}

pub struct Host {
    pub base: PathBuf,
    pub home: PathBuf,
    pub file: PathBuf,
    pub role: Role,
    pub managed: Managed,
    /// Whose files count as root's.
    pub root: Root,
    _lock: files::DirectoryLock,
    previous: Option<String>,
    pub tables: toml::Table,
    /// Each open reads the host file whole.
    record_limit: usize,
    /// The commands of this run that `limits.command_seconds` ended.
    pub expired: RefCell<Vec<String>>,
    /// Asks for the login that runs this. A unit test, which starts no process, has its own.
    pub(crate) user: fn() -> Result<String>,
}

pub(crate) fn identity(tool: &str, arg: &str) -> Result<String> {
    let o = RealSystem.run(&Cmd::new(tool).arg(arg).bounded_output(1024))?;
    ensure!(o.ok() && !o.stdout_invalid, "cannot verify local identity");
    Ok(o.stdout.trim().to_owned())
}

pub(crate) fn login() -> Result<String> {
    identity("id", "-un")
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A program or a file beside it. Stage takes one of at most `limit` MiB. An installed one
/// has none, for stage took it.
fn image(path: &Path, limit: Option<u32>) -> Result<Vec<u8>> {
    image_of(path, limit, unsafe { libc::geteuid() })
}

/// The same, with the login `uid` that an installed one belongs to.
fn image_of(path: &Path, limit: Option<u32>, uid: u32) -> Result<Vec<u8>> {
    let installed = limit.is_none();
    if !installed {
        ensure!(
            path.is_absolute(),
            "absolute path required: {}",
            path.display()
        );
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open the program {}", path.display()))?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().filled();
    let found = if installed {
        // No other bit is set, so nobody else can write it either.
        found.owner(uid).exactly(0o700).one_link()
    } else {
        let most = limit.unwrap_or_default();
        let fits = m.len() <= u64::from(most) << 20;
        let large = format!("it is larger than {most} MiB (limits.program_mib)");
        found.closed().also(fits, large)
    };
    let what = if installed {
        "unsafe installed program"
    } else {
        "unsafe program"
    };
    found.accept(what, path)?;
    let mut bytes = vec![];
    file.take(m.len() + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == m.len(),
        "program changed while it was read: {}",
        path.display()
    );
    Ok(bytes)
}

/// A program that stage put into this home.
pub fn installed_program(path: &Path) -> Result<Vec<u8>> {
    image(path, None)
}

// single_user/files.rs put_file, with the bootstrap's rename-no-replace
// and a unique staging name. Only a reviewed replacement takes a binary's place.
fn put_file(dir: &File, dest: &str, bytes: &[u8], replace: bool) -> Result<()> {
    let stage = format!(".stage-{}", new_id());
    let mut file = File::from(openat(
        dir,
        &stage,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let r = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
        file.sync_all()?;
        let flags = if replace {
            RenameFlags::empty()
        } else {
            RenameFlags::NOREPLACE
        };
        #[cfg(test)]
        crate::managed::cut()?;
        renameat_with(dir, &stage, dir, dest, flags)?;
        dir.sync_all()?;
        Ok(())
    })();
    if r.is_err() {
        let _ = unlinkat(dir, &stage, AtFlags::empty());
    }
    r
}

pub(crate) const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

pub(crate) fn service_path(home: &Path) -> String {
    let h = home.display();
    format!("{h}/.local/bin/v3/bin:{SYSTEM_PATH}:{h}/.local/bin:{h}/.cargo/bin")
}

fn host_digest(text: Option<&str>) -> String {
    text.map(|s| digest(s.as_bytes()))
        .unwrap_or_else(|| "absent".into())
}

fn host_file(base: &Path, home: &Path) -> PathBuf {
    base.join(if base == home {
        "host.toml"
    } else {
        "bridge/host.toml"
    })
}

const HOST_GENERATION: &str = ".host-generation";
const HOST_RECORDED: &str = ".host-recorded";

pub(crate) enum HostRepair {
    Accept,
    Restore,
}

// Accept either side of an interrupted host file rename. Before the first
// stage the Linux host file must be exactly the reviewed bootstrap stub.
pub fn verify_host(managed: &Managed, base: &Path, home: &Path, text: Option<&str>) -> Result<()> {
    let journal = managed.read(&base.join(HOST_GENERATION))?;
    verify_host_record(managed, base, home, text, journal.as_deref())
}

fn verify_host_record(
    managed: &Managed,
    base: &Path,
    home: &Path,
    text: Option<&str>,
    journal: Option<&str>,
) -> Result<()> {
    let current = host_digest(text);
    if let Some(record) = journal {
        ensure!(
            record.lines().count() <= 2 && record.lines().any(|v| v == current),
            "unexplained host file drift"
        );
    }
    let Some(text) = text else { return Ok(()) };
    let file = host_file(base, home);
    let tables: toml::Table = parsed(text, "invalid host file", &file)?;
    if let Some(meta) = tables.get("install") {
        ensure!(journal.is_some(), "missing host generation");
        let settings: Settings = typed(meta.clone(), "invalid install record in", &file)?;
        launch::verify(managed, base, home, &settings)?;
        mac::verify_contracts(base, &settings)?;
    } else {
        let host = tables
            .get("bridge")
            .and_then(|v| v.get("host"))
            .and_then(|v| v.as_str())
            .context("missing bootstrap identity")?;
        ensure!(
            text == crate::plan::stub(base, host),
            "unrecognized bootstrap settings"
        );
    }
    Ok(())
}

pub(crate) fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos-arm64"
    } else if cfg!(target_arch = "aarch64") {
        "linux-arm64"
    } else {
        "linux-x86_64"
    }
}

fn unit_manifest(text: &str) -> Result<UnitToml> {
    let value: toml::Table =
        toml::from_str(text).map_err(|e| anyhow::anyhow!("invalid manifest: {}", e.message()))?;
    ensure!(
        crate::reader::accepts("file.unit.v1", &serde_json::to_value(&value)?),
        "invalid unit contract"
    );
    value
        .try_into()
        .map_err(|e| anyhow::anyhow!("invalid manifest: {}", e.message()))
}

/// The manifest beside the program that `install console` or `install release` is given.
pub fn own_manifest(name: &str, text: &str) -> Result<()> {
    let unit = unit_manifest(text)?;
    ensure!(
        unit.name == name && unit.platforms.iter().any(|p| p == platform()),
        "program.manifest is not the one of {name} for this host"
    );
    Ok(())
}

/// Its manifests from before they declared settings say nothing of its account.
const AGY: &str = "seat-agy";

/// Whether a unit is the adaptor of a runtime, `seat-<runtime>`. It has no identity on the
/// hub, so no layout names it: a new one needs no change here.
fn is_seat(name: &str) -> bool {
    name.strip_prefix("seat-")
        .is_some_and(hgl_ai_kit::adaptor::binding::account_ok)
}

/// The settings of its own table of the host file that the manifest of a seat declares:
/// `settings = ["account", "usage"]`.
fn declared(name: &str, manifest: &str) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct Declared {
        settings: Option<Vec<String>>,
    }
    let given: Declared = toml::from_str(manifest)
        .map_err(|e| anyhow::anyhow!("invalid settings in manifest: {}", e.message()))?;
    Ok(given.settings.unwrap_or_else(|| {
        let before = (name == AGY).then(|| "account".to_owned());
        before.into_iter().collect()
    }))
}

/// What a stage puts into the table of a seat: each setting that its manifest declares. An
/// `account` is the one of this user that the seat serves, for a CLI that keeps one login
/// for each user. It is selected before its sign-in, registers nothing and stays.
fn seat_settings(
    name: &str,
    manifest: &str,
    given: &toml::Table,
    now: Option<&toml::Value>,
) -> Result<toml::Table> {
    if given.is_empty() {
        return Ok(toml::Table::new());
    }
    let declared = declared(name, manifest)?;
    ensure!(!declared.is_empty(), "unexpected program settings");
    for key in given.keys() {
        ensure!(
            declared.contains(key),
            "{name} declares no setting {key:?}. Its manifest has: {}",
            declared.join(", ")
        );
        // Also where a manifest declares them: a stage writes both itself.
        ensure!(
            !matches!(key.as_str(), "logins" | "host"),
            "{name}: stage sets {key} itself"
        );
    }
    if let Some(value) = given.get("account") {
        let account = value
            .as_str()
            .filter(|name| hgl_ai_kit::adaptor::binding::account_ok(name))
            .with_context(|| format!("{name}: account is no name of an account"))?;
        let old = now.and_then(|t| t.get("account")).and_then(|v| v.as_str());
        ensure!(
            old.is_none_or(|old| old == account),
            "{name} has the account {}, and this user can have no second one",
            old.unwrap_or_default()
        );
    }
    Ok(given.clone())
}

fn local_service<'a>(unit: &'a str, role: &'a str) -> &'a str {
    if role == "deploy-agent" { role } else { unit }
}

/// The command group of a unit that a seat has without its service.
fn seat_group(unit: &str) -> Option<&'static str> {
    match unit {
        "builder" => Some("build"),
        "tester" => Some("test"),
        "forge" => Some("issues"),
        _ => None,
    }
}

impl Program {
    // A seat runs the build and test commands through the turn relay, and has
    // the issues client. The services and their credentials are in other homes.
    fn seat_command(&self, home: Role, role: &str, unit: &str) -> Result<Option<&'static str>> {
        let group = seat_group(unit).filter(|_| home == Role::Seat && role == unit);
        ensure!(
            group.is_none() || self.settings.is_empty() && self.includes.is_empty(),
            "stage takes the seat's {unit} command without service settings or changes"
        );
        Ok(group)
    }
}

impl Stage {
    // The plan applies these inputs to a fresh home. Stage keeps any existing
    // figures that the new table does not name. `tables` is what the host file `file` has.
    fn configure(
        &self,
        role: Role,
        settings: &mut Settings,
        (tables, file): (&toml::Table, &Path),
    ) -> Result<Tables> {
        if let Some(limits) = self.limits {
            settings.limits = limits.over(settings.limits, role)?;
        }
        if let Some(given) = self.build_home.clone() {
            settings.build_home = given.over(settings.build_home.clone())?;
        }
        if let Some(hosts) = &self.intermittent_hosts {
            ensure!(role == Role::Hub, "intermittent_hosts belongs on the hub");
            let mut seen = std::collections::BTreeSet::new();
            for host in hosts {
                ensure!(
                    is_host(host) && host != &self.host && seen.insert(host),
                    "intermittent_hosts must name distinct remote hosts"
                );
            }
        }
        let bridge = tables.get("bridge");
        let new = self.bridge.as_ref().map(|b| b.over(bridge)).transpose()?;
        let (tuning, set) = new.unzip();
        // The volumes go by the figures that this stage leaves.
        let most = || -> Result<u32> {
            let set = set.map_or_else(|| tuning::of(bridge), Ok)?;
            Ok(set.load_volumes)
        };
        let load = self.load.as_ref();
        let load = load.map(|l| l.table(most()?)).transpose()?;
        if load.is_none()
            && self.bridge.as_ref().is_some_and(|b| b.sets_volumes())
            // The bridge takes an empty table for no volumes, and refuses any other without them.
            && let Some(now) = tables.get("load")
            && !now.as_table().is_some_and(toml::Table::is_empty)
        {
            let now: load::Load = typed(now.clone(), "invalid [load] in", file)?;
            now.table(most()?).context(
                "this stage would leave the host with too long a [load]: give a shorter one too",
            )?;
        }
        Ok(Tables { load, tuning })
    }

    fn fresh_inputs(&self, role: Role) -> Result<()> {
        role.inputs(self)?;
        self.check_endpoint()?;
        let none = (&toml::Table::new(), Path::new("host.toml"));
        self.configure(role, &mut Settings::default(), none)?;
        launch::manifest_inputs(&self.manifests)
    }

    fn check_endpoint(&self) -> Result<()> {
        ensure!(
            self.endpoint
                .split_once("://")
                .is_some_and(|(scheme, addr)| matches!(scheme, "nats" | "tls")
                    && !addr.is_empty()
                    && addr
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))),
            "invalid hub endpoint"
        );
        Ok(())
    }
}

impl Host {
    pub fn commands(&self) -> PathBuf {
        self.home.join(".local/bin/v3")
    }

    pub fn open() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        Self::open_at(home, cfg!(target_os = "macos"))
    }

    /// For a command that never saves the host file. Others of its kind run beside it.
    pub fn open_to_read() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        Self::open_with(
            home,
            cfg!(target_os = "macos"),
            files::DirectoryLock::shared,
            mac::Queues::Checked,
            false,
        )
    }

    /// For doctor alone, which shows a refused queue of a Mac in a row. Every other command is
    /// refused by it.
    pub fn open_to_diagnose() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        Self::to_diagnose(home, cfg!(target_os = "macos"))
    }

    pub(crate) fn to_diagnose(home: PathBuf, mac: bool) -> Result<Self> {
        let lock = files::DirectoryLock::after_shared;
        Self::open_with(home, mac, lock, mac::Queues::Shown, false)
    }

    pub(crate) fn open_at(home: PathBuf, mac: bool) -> Result<Self> {
        let lock = files::DirectoryLock::after_shared;
        Self::open_with(home, mac, lock, mac::Queues::Checked, false)
    }

    pub fn open_to_repair() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        Self::repair_at(home, cfg!(target_os = "macos"))
    }

    pub(crate) fn repair_at(home: PathBuf, mac: bool) -> Result<Self> {
        let lock = files::DirectoryLock::after_shared;
        Self::open_with(home, mac, lock, mac::Queues::Checked, true)
    }

    fn open_with(
        home: PathBuf,
        mac: bool,
        lock_as: fn(File) -> Result<files::DirectoryLock>,
        queues: mac::Queues,
        repair: bool,
    ) -> Result<Self> {
        real_home(&home, "invalid service home")?;
        let uid = unsafe { libc::geteuid() };
        let managed = Managed::new(&home, uid);
        let base = if mac {
            home.clone()
        } else {
            home.join(".local/share/hgl-v3")
        };
        let root = managed.dir(&base)?;
        files::child_dir(&root, &base.join("bin"), false)?;
        let role = if mac {
            files::directory(&home, false)?;
            mac::adopt(&root, &home, queues)?
        } else {
            files::child_dir(&root, &base.join("logins"), false)?;
            Role::Hub
        };
        let file = host_file(&base, &home);
        let lock = if mac {
            root
        } else {
            files::child_dir(&root, &base.join("bridge"), false)?;
            files::child_dir(&root, &base.join("nats"), false)?
        };
        let lock = lock_as(lock).context("installation in progress")?;
        let previous = managed.read(&file)?;
        let tables = if repair {
            toml::Table::new()
        } else {
            verify_host(&managed, &base, &home, previous.as_deref())?;
            let text = previous.as_deref().unwrap_or_default();
            let tables: toml::Table = parsed(text, "invalid host file", &file)?;
            if let Some(settings) = tables.get("install") {
                role.holds(&settings.clone().try_into()?)?;
            }
            tables
        };
        Ok(Self {
            root: crate::root_of(&home),
            base,
            home,
            file,
            role,
            managed,
            _lock: lock,
            previous,
            tables,
            record_limit: crate::managed::READ_LIMIT,
            expired: RefCell::default(),
            user: login,
        })
    }

    /// Let other commands of install go on, such as while a person signs in. What was read
    /// stays as it was, and nothing may be saved after this.
    pub fn unlock(&self) -> Result<()> {
        Ok(self._lock.unlock()?)
    }

    pub fn show_host_file(&self) -> Result<()> {
        let current = host_digest(self.previous.as_deref());
        let journal = self.managed.read(&self.base.join(HOST_GENERATION))?;
        let drift = match journal.as_deref() {
            Some(record) => {
                record.lines().count() > 2 || !record.lines().any(|line| line == current)
            }
            None => {
                self.previous.is_some()
                    && verify_host_record(
                        &self.managed,
                        &self.base,
                        &self.home,
                        self.previous.as_deref(),
                        None,
                    )
                    .is_err()
            }
        };
        report!("host file: {}", self.file.display());
        report!("current digest: {current}");
        match &journal {
            Some(record) => {
                for line in record.lines() {
                    report!("recorded digest: {line}");
                }
            }
            None => report!("recorded digest: none"),
        }
        if let Some(saved) = self.managed.read(&self.base.join(HOST_RECORDED))? {
            report!("saved digest: {}", host_digest(Some(&saved)));
        } else {
            report!("saved digest: none");
        }
        report!(
            "{}",
            if drift {
                "host file drift: use --accept REASON or --restore REASON"
            } else {
                "host file matches its generation"
            }
        );
        Ok(())
    }

    fn validate_repair(&self, text: &str) -> Result<()> {
        let record = host_digest(Some(text));
        verify_host_record(
            &self.managed,
            &self.base,
            &self.home,
            Some(text),
            Some(&record),
        )?;
        let tables: toml::Table = parsed(text, "invalid host file", &self.file)?;
        if let Some(settings) = tables.get("install") {
            let settings: Settings = settings.clone().try_into()?;
            self.role.holds(&settings)?;
            ensure!(
                settings.user == (self.user)()? && is_host(&settings.host),
                "wrong service login"
            );
        }
        Ok(())
    }

    pub fn repair_host_file(&mut self, repair: HostRepair, reason: &str) -> Result<()> {
        ensure!(
            !reason.trim().is_empty() && !reason.chars().any(char::is_control),
            "give a non-empty, single-line reason"
        );
        let journal = self.base.join(HOST_GENERATION);
        let before = self.managed.read(&journal)?;
        let current = host_digest(self.previous.as_deref());
        match repair {
            HostRepair::Accept => {
                let text = self.previous.clone().context("no host file to accept")?;
                self.validate_repair(&text)?;
                let saved = self.base.join(HOST_RECORDED);
                let old = self.managed.read(&saved)?;
                self.managed.write(&saved, &text, old.as_deref())?;
                self.managed.write(&journal, &current, before.as_deref())?;
                report!("accepted host file {current}: {reason}");
            }
            HostRepair::Restore => {
                let restored = self
                    .managed
                    .read(&self.base.join(HOST_RECORDED))?
                    .context("no saved host file to restore")?;
                self.validate_repair(&restored)?;
                let next = host_digest(Some(&restored));
                ensure!(
                    before.as_ref().is_some_and(|record| {
                        record.lines().count() <= 2 && record.lines().any(|line| line == next)
                    }),
                    "saved host file does not match a recorded generation"
                );
                if next == current {
                    self.managed.write(&journal, &next, before.as_deref())?;
                } else {
                    let intent = format!("{current}\n{next}");
                    self.managed.write(&journal, &intent, before.as_deref())?;
                    self.managed
                        .write(&self.file, &restored, self.previous.as_deref())?;
                    self.previous = Some(restored);
                    self.managed.write(&journal, &next, Some(&intent))?;
                }
                report!("restored host file {next}: {reason}");
            }
        }
        Ok(())
    }

    /// The figures in force: the defaults before the first stage.
    pub fn limits(&self) -> Limits {
        let staged = self.tables.get("install").and_then(|v| v.get("limits"));
        let staged = staged.and_then(|v| v.clone().try_into().ok());
        staged.unwrap_or_default()
    }

    /// Runs the commands of this host, each within the limit in force.
    pub fn system(&self) -> Within<'_> {
        self.system_with(self.limits())
    }

    pub fn system_with(&self, limits: Limits) -> Within<'_> {
        Within {
            system: RealSystem,
            limit: Duration::from_secs(limits.command_seconds.into()),
            setting: "limits.command_seconds",
            expired: Some(&self.expired),
        }
    }

    pub fn settings(&self) -> Result<Settings> {
        let record = self.tables.get("install");
        let record = record.context("stage the host first")?.clone();
        let settings: Settings = typed(record, "invalid install settings in", &self.file)?;
        ensure!(
            settings.user == (self.user)()? && is_host(&settings.host),
            "wrong service login"
        );
        Ok(settings)
    }

    /// What doctor reads. Before the first stage the hub host has the verified
    /// bootstrap stub alone: no program, and the endpoint of its own hub.
    pub fn checked(&self) -> Result<Settings> {
        if self.tables.contains_key("install") || self.base == self.home {
            return self.settings();
        }
        let host = self
            .tables
            .get("bridge")
            .and_then(|v| v.get("host"))
            .and_then(|v| v.as_str())
            .context("apply the hub first")?;
        let conf = self
            .managed
            .read(&self.base.join("nats/nats.conf"))?
            .context("apply the hub first")?;
        Ok(Settings::bootstrap(
            host,
            &(self.user)()?,
            &crate::hub::endpoint(&conf)?,
        ))
    }

    /// A first admission rests on what the hub holds, so `stage` asks it
    /// before it changes anything. Every other profile needs no hub.
    pub async fn check_first(&self, s: &Stage) -> Result<()> {
        if self.role != Role::Hub {
            return Ok(());
        }
        let settings = self.checked()?;
        self.check_first_at(s, &settings, &settings.endpoint).await
    }

    pub(crate) async fn check_first_at(
        &self,
        s: &Stage,
        settings: &Settings,
        url: &str,
    ) -> Result<()> {
        let programs = s
            .program
            .iter()
            .map(|(role, p)| (role.as_str(), p.includes.as_slice()));
        let units = crate::components::first_time(settings, programs);
        if units.is_empty() {
            return Ok(());
        }
        let (keys, _, name) = self.audit(settings)?;
        let (running, js) = keys.admin(url).await?;
        ensure!(running == name, "hub generation drift");
        crate::components::unwritten(&js, &units).await
    }

    /// The same question before `install landing` changes anything. The hub may
    /// still lack a key that its upgrade makes, so only its administrator's
    /// is used, and no key is audited.
    pub async fn check_admission(&self, stated: &BTreeMap<String, Vec<String>>) -> Result<()> {
        let hub = async || crate::plan::admin(&crate::plan::profile(&self.home)?.1).await;
        self.check_admission_on(stated, hub).await
    }

    pub(crate) async fn check_admission_on(
        &self,
        stated: &BTreeMap<String, Vec<String>>,
        hub: impl AsyncFnOnce() -> Result<async_nats::jetstream::Context>,
    ) -> Result<()> {
        let programs = stated.iter().map(|(u, s)| (u.as_str(), s.as_slice()));
        let units = crate::components::first_time(&self.checked()?, programs);
        if units.is_empty() {
            return Ok(());
        }
        crate::components::unwritten(&hub().await?, &units).await
    }

    // Kit readers see only their own table. Rebuild the bridge view on
    // every save, with the logins from before each had a file (`logins`).
    fn record(&self, tables: &mut toml::Table, settings: &Settings) -> Result<String> {
        if self.role != Role::Build {
            let bridge = tables
                .entry("bridge".to_owned())
                .or_insert_with(|| toml::Table::new().into())
                .as_table_mut()
                .context("invalid bridge settings")?;
            bridge.insert("logins".into(), toml::Value::try_from(&settings.logins)?);
        }
        // Not under `[bridge]`, which refuses a key that an older bridge does not know.
        if self.role == Role::Hub {
            let store = crate::store::table(self, &settings.limits)?;
            tables.insert("hub_store".into(), store.into());
        }
        tables.insert("install".into(), toml::Value::try_from(settings)?);
        let text = toml::to_string(tables)?;
        ensure!(
            text.len() <= self.record_limit,
            "the host file would exceed {} bytes",
            self.record_limit
        );
        Ok(text)
    }

    // Before publication: a saved record that no open can read would leave
    // the published files without their pins.
    fn preflight(&self, settings: &Settings) -> Result<()> {
        self.record(&mut self.tables.clone(), settings).map(drop)
    }

    pub fn save(&mut self, settings: &Settings) -> Result<()> {
        let mut tables = std::mem::take(&mut self.tables);
        let text = self.record(&mut tables, settings);
        self.tables = tables;
        let text = text?;
        let journal = self.base.join(HOST_GENERATION);
        let before = self.managed.read(&journal)?;
        if Some(&text) != self.previous.as_ref() {
            let current = host_digest(self.previous.as_deref());
            let next = host_digest(Some(&text));
            let saved = self.base.join(HOST_RECORDED);
            let old = self.managed.read(&saved)?;
            let intent = format!("{current}\n{next}");
            self.managed.write(&journal, &intent, before.as_deref())?;
            self.managed.write(&saved, &text, old.as_deref())?;
            self.managed
                .write(&self.file, &text, self.previous.as_deref())?;
            // Before the journal, as the caller can save again after an error.
            self.previous = Some(text);
            self.managed.write(&journal, &next, Some(&intent))?;
        } else if before.as_ref().is_some_and(|v| v.contains('\n')) {
            self.managed
                .write(&journal, &host_digest(Some(&text)), before.as_deref())?;
        }
        Ok(())
    }

    pub fn command(&self, settings: &Settings, unit: &str) -> Result<Cmd> {
        ensure!(
            is_host(unit)
                || unit
                    .split_once('.')
                    .is_some_and(|(u, h)| is_host(u) && is_host(h)),
            "invalid program name"
        );
        let path = self.base.join("bin").join(unit);
        let wanted = settings
            .program
            .get(unit)
            .context("missing reviewed program")?;
        ensure!(
            &digest(&image(&path, None)?) == wanted,
            "program digest mismatch"
        );
        let mut cmd = Cmd::new(path.to_str().context("bad program path")?)
            .cwd(&self.home)
            .env("PATH", self.seat_path())
            .env("HOME", self.home.display().to_string())
            .env("HGL_AI_HOST_FILE", self.file.display().to_string())
            .bounded_output(1 << 20);
        if self.role == Role::Build {
            cmd = cmd.env("CARGO_HOME", self.home.join("cargo").display().to_string());
        }
        Ok(cmd)
    }

    /// Where a staged command finds its tools: a vendor CLI is found here just when the
    /// bridge's launcher finds it.
    fn seat_path(&self) -> String {
        match self.role {
            Role::Seat | Role::Single => mac::seat_path(&self.home),
            _ => self.service_path(),
        }
    }

    /// Where the services of this home find their tools. On a person's own Mac these are
    /// the workers: the bridge and its roles have [`mac::seat_path`].
    pub fn service_path(&self) -> String {
        if self.role.builds() {
            mac::service_path(&self.home)
        } else {
            service_path(&self.home)
        }
    }

    pub fn credentials(&self) -> PathBuf {
        self.base.join(if self.base == self.home {
            "credentials"
        } else {
            "nats/credentials"
        })
    }

    pub fn credential(&self, role: &str, identity: &str) -> Result<Credential> {
        let dir = self.credentials();
        self.managed.dir(&dir)?;
        let at = dir.join(format!("{role}.cred"));
        let data = files::read_at(&files::directory(&dir, false)?, &at, 16384)?;
        let text = std::str::from_utf8(&data);
        let text = text.with_context(|| format!("{} is not UTF-8", at.display()))?;
        let c = crate::hub::credential(text, "invalid credential", &at)?;
        ensure!(
            c.identity == identity,
            "wrong credential {}: it is not of {identity}",
            at.display()
        );
        Ok(c)
    }

    /// The key of `role` as the hub's installer gave it out. All keys of deploy have one
    /// identity, so only that line tells an agent's from the service's.
    fn issued_for(&self, role: &str) -> Result<()> {
        let file = self.credentials().join(format!("{role}.cred"));
        let text = self.managed.read(&file)?.context("missing credential")?;
        let origin = text.lines().next().unwrap_or_default();
        ensure!(
            origin.starts_with("# issued by ") && origin.ends_with(&format!(" for {role}")),
            "credentials/{role}.cred is not the file that the hub's install issued for {role}"
        );
        Ok(())
    }

    /// Refuse while a stage that replaces files is cut off: its programs and settings can be
    /// of two builds.
    pub(crate) fn whole(&self, settings: &Settings) -> Result<()> {
        launch::interrupted(self, settings, &[]).map(drop)
    }

    /// Root's guard watches the lock of these settings, and its helpers and rights are for the
    /// units that they name. Once they are there, a change of the settings leaves both.
    fn keeps_places(&self, settings: &toml::Table) -> Result<()> {
        let deploy = crate::hub::DEPLOY;
        if !mac::handed_over(self, deploy)? {
            return Ok(());
        }
        let new = toml::Table::from_iter([(deploy.to_owned(), settings.clone().into())]);
        let old = launch::reader_settings(self, deploy)?;
        let (lock, services) = crate::mac_pairs::places(self, &new)?;
        let (had, rolled) = crate::mac_pairs::places(self, &old)?;
        ensure!(
            lock == had,
            "agent.lock stays as it is: the guard that root installed watches it"
        );
        ensure!(
            services == rolled,
            "agent.units stays as it is ({rolled:?} and deploy, not {services:?}): root installed \
             the helpers and rights of just these. Go back first (install mac-pairs, back)"
        );
        Ok(())
    }

    /// Refuse while deploy's agent runs since before its settings changed: it can still roll a
    /// unit that they no longer have, and nothing here says which.
    fn agent_knows_its_units(
        &self,
        control: impl Fn(&[&str]) -> Result<String>,
        times: impl Fn(&Path) -> Result<[std::time::SystemTime; 2]>,
    ) -> Result<()> {
        if let Some(service) = crate::pair::stale_agent(self, control, times)? {
            anyhow::bail!(
                "{service} runs since before its settings changed, so it can still roll a unit \
                 that they no longer have. Before a program is replaced restart it: systemctl \
                 --user restart {service}"
            );
        }
        Ok(())
    }

    /// The public key of a service that runs under a login of its own.
    pub fn apart(&self, role: &str) -> Result<Option<String>> {
        crate::hub::apart(&self.root, &self.home, role)
    }

    // v2 users/audit: the exact layout now comes from the contract renderer.
    // Compare the whole account block including imports, exports, placement,
    // identity marks and both directions of every user's permissions.
    pub fn audit(&self, s: &Settings) -> Result<(crate::hub::Keys, Vec<String>, String)> {
        self.audit_on(&crate::hub::contracts()?, s)
    }

    fn audit_on(
        &self,
        layout: &hgl_ai_kit::testing::layout::Layout,
        s: &Settings,
    ) -> Result<(crate::hub::Keys, Vec<String>, String)> {
        for &role in crate::hub::APPLICATIONS {
            if s.program.contains_key(role) {
                crate::plan::check_app(&self.home, &self.managed, role, true)?;
            }
        }
        let root = self.base.join("nats");
        let read = |file: &str| {
            self.managed
                .read(&root.join(file))?
                .context("missing bootstrap file")
        };
        let conf = read("nats.conf")?;
        let name = crate::hub::checked_name(&conf)?;
        ensure!(
            read("generation")? == name && crate::hub::endpoint(&conf)? == s.endpoint,
            "pending or foreign hub generation"
        );
        let admin = root.join("admin.cred");
        let admin = crate::hub::credential(&read("admin.cred")?, "invalid administrator", &admin)?;
        ensure!(admin.identity == "admin", "wrong admin");
        let layout = &crate::rights::in_force(&self.managed, &root, &admin.public_key(), layout)?;
        let hosts: Vec<_> = conf
            .lines()
            .filter_map(|line| line.split_once("  # bridge.").map(|(_, h)| h.to_owned()))
            .collect();
        ensure!(
            hosts.first() == Some(&s.host),
            "wrong local bridge identity"
        );
        let mut principals = crate::hub::principals(layout, &hosts)?;
        let agents = crate::plan::agents(&self.managed, &root, &conf)?;
        principals.extend(crate::hub::remote_agents(layout, &agents)?);
        let (mut users, mut apart) = (vec![], vec![]);
        for (role, id) in principals {
            match self.apart(&role)? {
                Some(key) => apart.push((id, key)),
                None => users.push(self.credential(&role, &id)?),
            }
        }
        apart.extend(crate::hub::never_here(layout, &self.root, &self.home)?);
        let keys = crate::hub::Keys {
            admin,
            users,
            apart,
        };
        keys.audit(layout, &conf)?;
        Ok((keys, hosts, name))
    }

    // Name the replacement of a pinned file in the prior record first. A
    // restart then accepts the file on either side of its rename.
    fn announce(
        &mut self,
        (tables, mut settings): (toml::Table, Settings),
        ready: &launch::Ready,
    ) -> Result<()> {
        if !ready.expect(&mut settings) {
            return Ok(());
        }
        let incoming = std::mem::replace(&mut self.tables, tables);
        self.save(&settings)?;
        self.tables = incoming;
        Ok(())
    }

    /// Deploy reads any version it finds, so each file needs a pin, and each
    /// staged reader has to look there.
    pub fn has_archive(&self, settings: &Settings) -> bool {
        launch::Bundle::default().has_manifests(self, settings)
            || self.base.join("manifests").symlink_metadata().is_ok()
    }

    pub fn check_manifests(&self, settings: &Settings) -> Result<()> {
        let staged = launch::Bundle::default();
        staged.reconcile(self, settings)?;
        for app in launch::READERS {
            if !settings.program.contains_key(app) {
                continue;
            }
            ensure!(
                launch::located(self, app)?,
                "{app} reads its manifests elsewhere"
            );
            // It may be empty, but deploy's own health wants it.
            let archive = self.base.join("manifests");
            ensure!(
                self.managed.optional_dir(&archive)?.is_some(),
                "the archive directory of {app} is missing: {}. A repeated stage of {app} makes it",
                archive.display()
            );
        }
        Ok(())
    }

    /// Pin the landing policy that root installed in the place of a known one.
    pub fn repin(&mut self, r: &Repin) -> Result<()> {
        let mut settings = self.settings()?;
        let pin = settings.landing.as_ref();
        let pin = pin.context("no landing policy is staged here yet")?;
        ensure!(
            pin.path == r.path && (pin.sha256 == r.now || r.known.contains(&pin.sha256)),
            "the staged landing policy is neither the old nor the new one: {} with SHA-256 {}",
            pin.path.display(),
            pin.sha256
        );
        let policy = Policy {
            path: r.path.clone(),
            sha256: r.now.clone(),
        };
        crate::doctor::landing(&policy, &self.home, &self.root)?;
        // One that reads another file, or none, would go on by other rules than the rest.
        crate::doctor::readers_agree(self, &settings, &policy).map_err(|e| {
            anyhow::anyhow!(
                "a staged reader does not name this landing policy: {e:#}. Stage it again with \
                 replace = true"
            )
        })?;
        if r.write && *pin != policy {
            settings.landing = Some(policy);
            self.save(&settings)?;
        }
        Ok(())
    }

    pub fn stage(&mut self, s: Stage) -> Result<()> {
        self.stage_with(s, |host, app| {
            if host.role == Role::Hub {
                crate::components::stopped(&crate::components::read(host, &[app]), app)
            } else {
                mac::stopped(&host.system(), host, app)
            }
        })
    }

    /// `stopped` says whether a service of this host is known to be stopped.
    pub(crate) fn stage_with(
        &mut self,
        s: Stage,
        stopped: impl Fn(&Host, &str) -> bool,
    ) -> Result<()> {
        self.stage_on(&crate::hub::contracts()?, s, stopped)
    }

    /// `layout` says which services have an identity on each host.
    pub(crate) fn stage_on(
        &mut self,
        layout: &hgl_ai_kit::testing::layout::Layout,
        s: Stage,
        stopped: impl Fn(&Host, &str) -> bool,
    ) -> Result<()> {
        self.role.inputs(&s)?;
        ensure!(
            is_host(&s.host) && s.machine == identity("uname", "-n")? && s.user == (self.user)()?,
            "host or user mismatch"
        );
        s.check_endpoint()?;
        ensure!(
            !s.program.is_empty()
                || !s.manifests.is_empty()
                || s.limits.is_some_and(Figures::any)
                || s.build_home.as_ref().is_some_and(|b| !b.is_default())
                || s.load.is_some()
                || s.bridge.is_some()
                || s.intermittent_hosts.is_some(),
            "no reviewed programs, manifests or install settings"
        );
        let mut settings = if self.tables.contains_key("install") {
            let old = self.settings()?;
            ensure!(
                old.host == s.host && old.endpoint == s.endpoint,
                "another installation"
            );
            old
        } else {
            Settings::bootstrap(&s.host, &s.user, &s.endpoint)
        };
        let open = launch::settle(self, &mut settings)?;
        let prior = (self.tables.clone(), settings.clone());
        let rolled = launch::rolled_here(self, &settings)?;
        if self.role == Role::Hub {
            ensure!(
                self.tables
                    .get("bridge")
                    .and_then(|v| v.get("host"))
                    .and_then(|v| v.as_str())
                    == Some(&s.host),
                "bootstrap host mismatch"
            );
            let (keys, _, _) = self.audit_on(layout, &settings)?;
            if let Some(intermittent) = &s.intermittent_hosts {
                settings.intermittent_hosts = intermittent
                    .iter()
                    .map(|host| {
                        let key = keys
                            .host_registration(host)
                            .context("intermittent_hosts must name hosts registered on this hub")?;
                        Ok((host.clone(), key))
                    })
                    .collect::<Result<_>>()?;
            }
        }
        if let Some(policy) = s.landing.clone() {
            ensure!(
                settings.landing.as_ref().is_none_or(|old| old == &policy),
                "landing policy already pinned. Only the owner replaces it: install landing FILE --policy"
            );
            crate::doctor::policy_schema(self)?;
            crate::doctor::landing(&policy, &self.home, &self.root)?;
            settings.landing = Some(policy);
        }
        let new = s.configure(self.role, &mut settings, (&self.tables, &self.file))?;
        if let Some(load) = new.load {
            self.tables.insert("load".into(), load);
        }
        if let Some(tuning) = new.tuning {
            let bridge = self
                .tables
                .entry("bridge".to_owned())
                .or_insert_with(|| toml::Table::new().into())
                .as_table_mut()
                .context("invalid bridge settings")?;
            bridge.insert("tuning".into(), tuning);
        }
        if let Some(worker) = s.worker.clone() {
            ensure!(
                worker.file.starts_with(&self.home),
                "the workers' login file belongs under this home"
            );
            settings.worker = Some(worker);
        }
        self.managed.destination(&self.base.join("bin"))?;
        let mut bundle = launch::Bundle::default();
        if let Some(tree) = &s.tree {
            if tree.shared_places {
                ensure!(
                    crate::places::shared(self) || !settings.program.contains_key("tree"),
                    "choose shared places before staging tree"
                );
                crate::places::verify(true)?;
            }
            let table = tree.settings(self, &s.host)?;
            ensure!(
                self.tables.get("tree").is_none_or(|old| old == &table),
                "tree settings changed"
            );
            self.tables.insert("tree".into(), table);
        }
        if s.program.contains_key("roles") {
            ensure!(
                self.tables.contains_key("tree"),
                "missing role tree settings"
            );
        }
        let mut contracts = None;
        // A person's own Mac can do without the workers, and then without a toolchain.
        let workers = {
            let staged = settings.program.keys().chain(s.program.keys());
            let mut units = staged.filter_map(|role| role.split('.').next());
            units.any(|unit| crate::requests::WORKERS.contains(&unit))
        };
        let builds = self.role == Role::Build || self.role == Role::Single && workers;
        if builds {
            mac::toolchain(self, &["cargo", "rustc"])?;
            if let Some(given) = &s.contracts {
                contracts = Some(mac::Contracts::check(self, given)?);
            }
        }
        for (name, policy) in &s.skills {
            bundle.skill(self, name, policy)?;
        }
        bundle.manifests(self, &s.manifests)?;
        bundle.reconcile(self, &settings)?;
        let mut alone = vec![];
        for (role, input) in &s.program {
            bundle.replacing(input.replace);
            let manifest = fs::read_to_string(&input.manifest)?;
            let unit = unit_manifest(&manifest)?;
            let name = unit.name.as_str();
            ensure!(
                is_host(name) && !name.starts_with(|c: char| c.is_ascii_digit()),
                "bad unit name"
            );
            let account = layout.units.iter().find(|u| u.unit == name);
            ensure!(
                account.is_some() || name == "install" || is_seat(name),
                "unknown unit"
            );
            ensure!(
                !unit.job.is_empty() && unit.platforms.iter().any(|p| p == platform()),
                "unsupported program"
            );
            if matches!(self.role, Role::Hub | Role::Seat) {
                program::keeps_place(self, &settings, name, &input.sha256)?;
            }
            if let Some(group) = input.seat_command(self.role, role, name)? {
                ensure!(
                    unit.commands.iter().any(|c| c == group),
                    "missing command group"
                );
                bundle.command(self, name, manifest, input)?;
                continue;
            }
            let service = account.is_some_and(|u| u.identity.is_some());
            let per_host = account.is_some_and(|u| u.per_host);
            self.role.takes(name, service, per_host)?;
            // A Mac has the agent of deploy alone, with the key of its own host. Its entry
            // point is that of the bootstrap's job, `bin/deploy`.
            let agent = self.role == Role::Seat && name == crate::hub::DEPLOY;
            let principal = if agent {
                crate::hub::agent_on(&s.host)
            } else if per_host {
                format!("{name}.{}", s.host)
            } else {
                name.into()
            };
            ensure!(
                !agent || *role == principal,
                "a Mac runs the agent of deploy and not its service: name it program.\"{principal}\""
            );
            ensure!(
                *role == principal || (!agent && name == "deploy" && role == "deploy-agent"),
                "role does not match manifest"
            );
            if crate::doctor::POLICY_READERS.contains(&name) {
                // The lander owns this contract and provides it.
                let reads = if name == "lander" {
                    &unit.provides
                } else {
                    &unit.consumes
                };
                ensure!(
                    reads.iter().any(|id| id == "file.lander.landing.v1"),
                    "{name} does not support the shared landing policy"
                );
                crate::doctor::landing(
                    settings
                        .landing
                        .as_ref()
                        .context("missing reviewed landing policy")?,
                    &self.home,
                    &self.root,
                )?;
            }
            crate::components::admit(&mut settings, name, &input.includes)?;
            // Its service and keys stay in a login of its own. Here is the command alone,
            // for the operator (hgl-ai#4444).
            let command_alone = service && crate::hub::NEVER_HERE.contains(&name);
            let service = service && !command_alone;
            if command_alone {
                ensure!(
                    input.settings.is_empty(),
                    "stage takes the command {name} alone, without settings. Those of its service go with install {name} FILE"
                );
                ensure!(
                    unit.commands.iter().any(|c| c == name),
                    "missing command group"
                );
                alone.push(name.to_owned());
            }
            if service {
                ensure!(
                    crate::hub::APPLICATIONS.contains(&name),
                    "no staged launch definition"
                );
                if crate::hub::APART.contains(&name) {
                    ensure!(
                        self.apart(name)?.is_none(),
                        "{name} has a login of its own here: install {name} FILE"
                    );
                    // An agent of this login could read the sign-in's keys.
                    ensure!(
                        !input.settings.contains_key("sign_in"),
                        "a sign-in needs a login under which no agent runs: install {name} FILE"
                    );
                }
                if self.role == Role::Hub {
                    let app = local_service(name, role);
                    crate::plan::check_app(
                        &self.home,
                        &self.managed,
                        app,
                        settings.program.contains_key(app),
                    )?;
                }
                let identity = account.unwrap().identity.as_ref().unwrap();
                let identity = if per_host {
                    format!("{identity}.{}", s.host)
                } else {
                    identity.clone()
                };
                self.credential(role, &identity)?;
                if agent {
                    self.issued_for(role)?;
                    self.keeps_places(&input.settings)?;
                }
                if self.role.builds() && crate::requests::WORKERS.contains(&name) {
                    let tree = contracts.as_ref().context("missing contract tree")?;
                    settings.contracts.insert(name.into(), tree.sha.clone());
                    let work = self.base.join(launch::work_root(name));
                    if !work.try_exists()? {
                        self.managed.mkdir(&work)?;
                    }
                }
                if name != "bridge" {
                    bundle.service(self, &s, role, name, input, &mut settings)?;
                } else {
                    let cred_path = self.credentials().join(format!("{role}.cred"));
                    let bridge = self
                        .tables
                        .entry("bridge".to_owned())
                        .or_insert_with(|| toml::Table::new().into())
                        .as_table_mut()
                        .context("invalid bridge")?;
                    let mut hub = toml::Table::new();
                    hub.insert("url".into(), s.endpoint.clone().into());
                    hub.insert("credential".into(), cred_path.display().to_string().into());
                    bridge.insert("hub".into(), hub.into());
                }
            }
            if is_seat(name) {
                let own = seat_settings(name, &manifest, &input.settings, self.tables.get(name))?;
                bundle.program(self.commands().join("bin").join(name), input)?;
                let t = self
                    .tables
                    .entry(name.to_owned())
                    .or_insert_with(|| toml::Table::new().into())
                    .as_table_mut()
                    .context("invalid adaptor table")?;
                t.insert(
                    "logins".into(),
                    self.base.join("logins").display().to_string().into(),
                );
                t.insert("host".into(), s.host.clone().into());
                t.extend(own);
            } else {
                ensure!(
                    service && name != "bridge" || input.settings.is_empty(),
                    "unexpected program settings"
                );
            }
            if matches!(name, "tree" | "cap" | "checks") {
                ensure!(
                    unit.commands.iter().any(|c| c == name),
                    "missing command group"
                );
            }
            if !unit.commands.is_empty() && role == &principal && !agent {
                bundle.command(self, name, manifest, input)?;
            }
            if matches!(name, "roles" | "bridge") {
                let sha = bundle.role(self, name, role, input)?;
                settings.program.insert(role.clone(), sha.clone());
                settings.program.insert(name.into(), sha);
                continue;
            }
            if service || command_alone {
                continue;
            }
            if name == "cli" {
                let sha = bundle.cli(self, input)?;
                settings.program.insert("hgl-ai".into(), sha);
                continue;
            }
            bundle.program(self.base.join("bin").join(role), input)?;
            settings.program.insert(role.clone(), input.sha256.clone());
        }
        if matches!(self.role, Role::Seat | Role::Single) && settings.program.contains_key("bridge")
        {
            let bridge = self
                .tables
                .entry("bridge".to_string())
                .or_insert_with(|| toml::Table::new().into())
                .as_table_mut()
                .context("bridge table")?;
            bridge.insert("host".into(), s.host.into());
            for (key, path) in [
                ("roles", "bin/roles"),
                ("data_dir", "bridge"),
                ("contracts", "contracts"),
            ] {
                bridge.insert(
                    key.into(),
                    self.base.join(path).display().to_string().into(),
                );
            }
        }
        for worker in crate::requests::WORKERS {
            if settings.program.contains_key(worker) {
                for tool in ["cap", "tree", "checks"] {
                    if worker == "tester" && tool == "checks" {
                        continue;
                    }
                    ensure!(
                        settings.program.contains_key(tool),
                        "missing worker command {tool}"
                    );
                }
            }
        }
        bundle.replacing(false);
        if !s.manifests.is_empty() {
            bundle.locate_readers(self, &settings)?;
        }
        if self.role == Role::Hub {
            bundle.operator(self, &settings)?;
        }
        ensure!(
            open.iter().all(|path| bundle.holds(path)),
            "a replacement was interrupted. Repeat its stage first"
        );
        let ready = bundle.check(self, &mut settings)?;
        // A restart half way would join the old program to the new settings.
        let [programs, tables] = ready.replaced(self);
        // Before the looks below, so that no start comes between them and the end.
        let mut hold = mac::Hold::take(self, |app| {
            programs.contains(&app) || ready.launches(self, app)
        })?;
        for app in &programs {
            ensure!(
                matches!(self.role, Role::Hub | Role::Single) || !mac::handed_over(self, app)?,
                "{app} runs from its protected directory, and deploy rolls its program. Leave it out of this stage. For other settings alone name the program that is staged: {}. {}",
                self.base.join("services/bin").join(app).display(),
                launch::way_to_roll(crate::pair::unit_of(app))
            );
            ensure!(
                self.role != Role::Hub || !crate::pair::in_use(&self.home, app),
                "{app} runs as a pair, and deploy rolls its program. Leave it out of this stage. For other settings alone name the program that is staged: {}. {}",
                self.base.join("services/bin").join(app).display(),
                launch::way_to_roll(crate::pair::unit_of(app))
            );
            let how = match self.role {
                Role::Hub => format!("systemctl --user stop hgl-v3-{app}.service"),
                Role::Single => format!("install stop {app} --single-user"),
                Role::Seat | Role::Build => {
                    format!("empty queue-{app} and stop the launchd job org.hgl-ai.v3.{app}")
                }
            };
            ensure!(
                stopped(self, app),
                "{app} is not seen stopped. Before its program is replaced: {how}"
            );
        }
        // Also a command, or a service that runs outside its pair. The helper would find another
        // program than its journal has: the unit is `broken` then, and holds every roll.
        for (unit, binary) in &rolled {
            // A Mac's agent is staged with its units before root makes their places. Until then
            // it can roll none of them. A command is the login's own until its launchers are
            // there, and `keeps_place` has looked at those.
            if self.role == Role::Seat
                && (!mac::handed_over(self, unit)?
                    || crate::pair::COMMANDS.contains(&unit.as_str()))
            {
                continue;
            }
            ensure!(
                !programs.iter().any(|app| crate::pair::unit_of(app) == unit)
                    && !ready.replaces_command(self, unit)
                    && !ready.replaces(self, binary),
                "deploy's agent rolls {unit} on this host. Leave its program out of this stage. {}",
                launch::way_to_roll(unit)
            );
        }
        // A Mac's agent keeps the units that root's step gave it (`keeps_places`).
        if self.role == Role::Hub && ready.exchanges(self) {
            let io = crate::pair::Real(&self.home);
            self.agent_knows_its_units(
                |args| crate::pair::Io::control(&io, args, None),
                crate::pair::times,
            )?;
        }
        // One that is pending has asked the old adaptor what it can do.
        let mut adaptors = vec![];
        for name in settings.program.keys() {
            if let Some(runtime) = name.strip_prefix("seat-")
                && ready.replaces_command(self, name)
            {
                adaptors.push(crate::logins::no_sign_in_by(self, runtime)?);
            }
        }
        // cap alone holds what these services run, and only apply looks whether it does.
        if self.role == Role::Single && ready.replaces_command(self, "cap") {
            for app in single_user::CAP_USERS {
                ensure!(
                    stopped(self, app),
                    "{app} is not seen stopped. Before cap is replaced: install stop --single-user"
                );
            }
        }
        // launchd starts a job that was asked for once its program is there.
        for app in self.role.queues() {
            ensure!(
                !ready.launches(self, app) || !mac::waits(self, app)?,
                "queue-{app} holds a request, so staging {app} would start it. Empty the queue first"
            );
        }
        // Before anything is written, the redirects of Git too.
        hold.complete()?;
        self.preflight(&settings)?;
        if self.role != Role::Hub {
            crate::worker::stage_redirects(&self.system(), self)?;
        }
        hold.keep();
        self.announce(prior, &ready)?;
        if let Some(contracts) = contracts {
            contracts.publish(self)?;
        }
        ready.publish(self)?;
        self.save(&settings)?;
        hold.release()?;
        drop(adaptors);
        for app in programs {
            report!("{app}: program replaced, start it again");
        }
        for app in tables {
            report!(
                "{app}: settings replaced. Those that it reads only at its start need a restart"
            );
        }
        for name in alone {
            report!("{name}: the command alone is staged. Its service is install {name} FILE");
        }
        if let Some(load) = &s.load {
            let shown = load.shown();
            report!("load.volumes: {shown}. The bridge takes them at its next sample");
        }
        if let Some(bridge) = &s.bridge {
            let shown = bridge.shown();
            report!("bridge.tuning: {shown}. The bridge takes them at its next beat");
        }
        // The operator can add a tool later, so a missing one refuses nothing.
        if builds {
            let tools = build_home::tools(&self.system(), self, &settings.build_home);
            if let Some(fix) = tools.fix {
                report!("WARNING: {}: {}. To do: {fix}", tools.name, tools.detail);
            }
        }
        report!("staged reviewed inputs, activation remains separate");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_program_is_named_with_what_is_wrong() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, root, uid) = place();
        let path = root.join("program");
        let at = path.display();
        let gone = why(installed_program(&path));
        assert!(
            gone.starts_with(&format!("cannot open the program {at}: "))
                && gone.contains("os error 2"),
            "{gone}"
        );
        file(&path, "", 0o722);
        assert_eq!(
            why(image(&path, Some(1))),
            format!("unsafe program {at}: it is empty, and its mode 0722 lets others write it")
        );
        file(&path, "x", 0o755);
        image(&path, Some(1)).unwrap();
        assert_eq!(
            why(installed_program(&path)),
            format!("unsafe installed program {at}: its mode is 0755, not 0700")
        );
        // All at once.
        chmod(&path, 0o722);
        std::fs::hard_link(&path, root.join("second")).unwrap();
        assert_eq!(
            why(image_of(&path, None, uid + 1)),
            format!(
                "unsafe installed program {at}: UID {uid} owns it, not {}, and its mode is 0722, \
                 not 0700, and it has 2 hard links, not 1",
                uid + 1
            )
        );
        assert_eq!(
            why(image(&path, Some(0))),
            format!(
                "unsafe program {at}: its mode 0722 lets others write it, and it is larger than 0 \
                 MiB (limits.program_mib)"
            )
        );
        std::fs::remove_file(root.join("second")).unwrap();
        chmod(&path, 0o700);
        installed_program(&path).unwrap();
        assert_eq!(
            why(image(Path::new("bin/program"), Some(1))),
            "absolute path required: bin/program"
        );
    }

    #[test]
    fn a_host_save_keeps_a_copy_of_the_recorded_file() {
        use crate::client::mac::home::{Home, SEAT_DIRS};

        let home = Home::new(SEAT_DIRS).unwrap();
        let file = home.path.join("host.toml");
        let saved = home.path.join(".host-recorded");
        let mut host = home.open().unwrap();
        let first = Settings::bootstrap("one", "svc", "nats://127.0.0.1:0");
        host.save(&first).unwrap();
        assert_eq!(
            fs::read_to_string(&saved).unwrap(),
            fs::read_to_string(&file).unwrap()
        );
        let mut second = first.clone();
        second.endpoint = "nats://127.0.0.1:1".into();
        host.save(&second).unwrap();
        assert_eq!(
            fs::read_to_string(&saved).unwrap(),
            fs::read_to_string(&file).unwrap()
        );
        drop(host);

        crate::MESSAGES.set(Some(vec![]));
        Host::repair_at(home.path.clone(), true)
            .unwrap()
            .show_host_file()
            .unwrap();
        let said = crate::MESSAGES.take().unwrap();
        assert_eq!(said.last().unwrap(), "host file matches its generation");
    }

    #[test]
    fn host_file_status_accepts_an_unstaged_home_and_a_bootstrap_stub() {
        use crate::client::mac::home::{Home, SEAT_DIRS, put};

        let home = Home::new(SEAT_DIRS).unwrap();
        let file = home.path.join("host.toml");
        let status = || {
            crate::MESSAGES.set(Some(vec![]));
            Host::repair_at(home.path.clone(), true)
                .unwrap()
                .show_host_file()
                .unwrap();
            crate::MESSAGES.take().unwrap().pop().unwrap()
        };
        assert_eq!(status(), "host file matches its generation");
        put(&file, &crate::plan::stub(&home.path, "one"), 0o600).unwrap();
        assert_eq!(status(), "host file matches its generation");
        put(
            &home.path.join(".host-generation"),
            &format!(
                "one\ntwo\n{}",
                host_digest(Some(&fs::read_to_string(&file).unwrap()))
            ),
            0o600,
        )
        .unwrap();
        assert_eq!(
            status(),
            "host file drift: use --accept REASON or --restore REASON"
        );
    }

    /// The cause is there, and the text of the file is not.
    #[test]
    fn a_malformed_file_of_a_host_is_named_with_the_cause() {
        use crate::{
            client::mac::home::{Home, SEAT_DIRS, put},
            refusal::tests::why,
        };
        let says = |said: String, start: &str, cause: &str| {
            assert!(!said.contains("s3cret"));
            assert_eq!(said, format!("{start}{cause}"));
        };
        let wrong_type = "a value of the wrong type, in `program`";
        let home = Home::new(SEAT_DIRS).unwrap();
        let file = home.path.join("host.toml");
        let journal = home.path.join(".host-generation");
        let write = |text: &str| {
            put(&file, text, 0o600).unwrap();
            put(&journal, &host_digest(Some(text)), 0o600).unwrap();
        };
        let at = file.display();
        write("key = 1\nkey = 's3cret'\n");
        says(
            why(home.open()),
            &format!("invalid host file {at}: "),
            "duplicate key at line 2, column 1",
        );
        let settings = "host = 'one'\nuser = 'svc'\nendpoint = 'e'\nprogram = 's3cret'\n";
        write(&format!("[install]\n{settings}"));
        says(
            why(home.open()),
            &format!("invalid install record in {at}: "),
            wrong_type,
        );
        fs::remove_file(&file).unwrap();
        fs::remove_file(&journal).unwrap();

        let mut host = home.open().unwrap();
        let wrong = toml::Value::Table(toml::from_str(settings).unwrap());
        host.tables.insert("install".into(), wrong);
        says(
            why(host.settings()),
            &format!("invalid install settings in {at}: "),
            wrong_type,
        );

        // So is a stage that keeps a [load] of this file.
        let stage = "host='one'\nmachine='box'\nuser='svc'\nendpoint='nats://h:1'\n";
        let stage = format!("{stage}[bridge.tuning]\nload_volumes = 1\n");
        let stage: Stage = toml::from_str(&stage).unwrap();
        let tables = toml::from_str("[load]\nvolumes = 's3cret'").unwrap();
        let kept = stage.configure(Role::Seat, &mut Settings::default(), (&tables, &file));
        says(
            why(kept),
            &format!("invalid [load] in {at}: "),
            "a value of the wrong type, in `volumes`",
        );

        let key = host.credentials().join("builder.cred");
        let read = || why(host.credential("builder", "builder"));
        let at = key.display();
        put(&key, "seed = s3cret\n", 0o600).unwrap();
        says(
            read(),
            &format!("invalid credential {at}: "),
            "a hub credential without a `user` line",
        );
        let other = Credential::generate("tester").unwrap();
        put(&key, &other.render(), 0o600).unwrap();
        assert_eq!(
            read(),
            format!("wrong credential {at}: it is not of builder")
        );
        put(&key, "s3cret", 0o640).unwrap();
        assert_eq!(
            read(),
            format!("unsafe private file {at}: its mode is 0640, not 0600")
        );
    }

    #[test]
    fn a_service_home_is_refused_with_the_check_that_failed() {
        use crate::refusal::tests::{place, why};
        let (_dir, root, _) = place();
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        assert_eq!(
            why(Host::open_at(link.clone(), true)),
            format!(
                "invalid service home {}: its real path is {}",
                link.display(),
                root.display()
            )
        );
        let gone = root.join("gone");
        let said = why(Host::open_at(gone.clone(), true));
        assert!(
            said.starts_with(&format!("invalid service home {}: ", gone.display()))
                && said.contains("os error 2"),
            "{said}"
        );
    }

    #[test]
    fn a_manifest_that_cannot_be_read_says_why() {
        use crate::refusal::tests::why;
        for said in [
            why(unit_manifest("name = 'x'\nname = 'y'\n")),
            why(declared("x", "name = 'x'\nname = 'y'\n")),
        ] {
            assert!(
                said.starts_with("invalid ") && said.contains("duplicate key"),
                "{said}"
            );
        }
    }

    #[test]
    fn a_staged_path_stays_below_the_home() {
        use crate::refusal::tests::{place, why};
        let (_dir, home, uid) = place();
        let mut settings = Settings::default();
        settings.files.insert(
            "../x".into(),
            toml::from_str("sha=''\nexecutable=false").unwrap(),
        );
        let managed = Managed::new(&home, uid);
        assert_eq!(
            why(launch::verify(&managed, &home, &home, &settings)),
            "unsafe staged path \"../x\": it must be plain names below the home"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn connected_limits_follow_the_current_host_row() {
        use hgl_ai_kit::{Hub, hub::memory::MemoryHub};
        use serde_json::json;

        let (memory, _) = MemoryHub::scripted();
        memory.unit("rules", "rules", false);
        let writer = memory.connect("rules");
        let operator = memory.connect("operator");
        let key = "doc.rules.rules";
        let staged = Limits {
            health_seconds: 25,
            store_fail_percent: 90,
            ..Limits::default()
        };
        assert_eq!(staged.connected(&operator, "here").await.unwrap(), staged);

        let rule =
            |row| json!({"install": {"client": {"here": row, "elsewhere": {"health_seconds": 1}}}});
        let mut rev = writer
            .doc_create(
                key,
                rule(json!({
                    "adaptor_seconds": 400, "command_seconds": 80, "usage_age_seconds": 600,
                    "health_seconds": 40, "start_health_seconds": 120, "store_warn_percent": 70
                })),
            )
            .await
            .unwrap();
        let effective = staged.connected(&operator, "here").await.unwrap();
        assert_eq!(effective.adaptor_seconds, 400);
        assert_eq!(effective.command_seconds, 80);
        assert_eq!(effective.usage_age_seconds, 600);
        assert_eq!(effective.health_seconds, 40);
        assert_eq!(effective.start_health_seconds, 120);
        assert_eq!(effective.store_warn_percent, 70);
        assert_eq!(effective.store_fail_percent, 90);
        assert_eq!(staged.connected(&operator, "other").await.unwrap(), staged);
        assert_eq!(
            staged
                .connected_start_health(&operator, "here")
                .await
                .unwrap(),
            120
        );
        assert_eq!(
            staged.connected_health(&operator, "here").await.unwrap(),
            40
        );

        rev = writer
            .doc_update(key, rule(json!({"store_fail_percent": 95})), rev)
            .await
            .unwrap();
        let effective = staged.connected(&operator, "here").await.unwrap();
        assert_eq!(
            effective,
            Limits {
                store_fail_percent: 95,
                ..staged
            }
        );
        for bad in [
            json!({"adaptor_seconds": 253}),
            json!({"command_seconds": 9}),
            json!({"usage_age_seconds": -1}),
            json!({"health_seconds": 0}),
            json!({"start_health_seconds": 3601}),
            json!({"store_fail_percent": null}),
            json!({"store_warn_percent": 90}),
        ] {
            rev = writer.doc_update(key, rule(bad), rev).await.unwrap();
            assert!(staged.connected(&operator, "here").await.is_err());
        }
        // A sparse store override can conflict with the staged threshold.
        assert_eq!(
            staged
                .connected_start_health(&operator, "here")
                .await
                .unwrap(),
            90
        );
        assert_eq!(
            staged.connected_health(&operator, "here").await.unwrap(),
            25
        );
        rev = writer
            .doc_update(
                key,
                rule(json!({"start_health_seconds": 3601, "health_seconds": 0})),
                rev,
            )
            .await
            .unwrap();
        assert!(
            staged
                .connected_start_health(&operator, "here")
                .await
                .is_err()
        );
        assert!(staged.connected_health(&operator, "here").await.is_err());
        writer.doc_update(key, json!({}), rev).await.unwrap();
        assert_eq!(staged.connected(&operator, "here").await.unwrap(), staged);
    }

    #[test]
    fn a_stage_changes_the_limits_that_it_names_and_no_others() {
        let stage = |text: &str, now, role| {
            toml::from_str::<Figures>(text)
                .map_err(anyhow::Error::from)
                .and_then(|f| f.over(now, role))
        };
        let first = Limits::default();
        assert_eq!(first.start_health_seconds, 90);
        assert_eq!(
            (first.store_warn_percent, first.store_fail_percent),
            (60, 85)
        );
        let own = stage("adaptor_seconds=600", first, Role::Seat).unwrap();
        let own = stage("store_warn_percent=70", own, Role::Hub).unwrap();
        let own = stage("store_fail_percent=90", own, Role::Hub).unwrap();
        let own = stage(
            "command_seconds=90\nhealth_seconds=30\nstart_health_seconds=120\nusage_age_seconds=600\nprogram_mib=64",
            own,
            Role::Hub,
        )
        .unwrap();
        let wanted = Limits {
            adaptor_seconds: 600,
            command_seconds: 90,
            health_seconds: 30,
            start_health_seconds: 120,
            usage_age_seconds: 600,
            program_mib: 64,
            store_warn_percent: 70,
            store_fail_percent: 90,
            ..first
        };
        assert_eq!(own, wanted);
        for valid in [1, 3600] {
            let text = format!("start_health_seconds={valid}");
            let set = stage(&text, own, Role::Hub).unwrap();
            assert_eq!(set.start_health_seconds, valid);
        }
        assert_eq!(
            (own.cap_time(), first.cap_time()),
            ("67s".into(), "45s".into())
        );
        for bad in [
            "store_warn_percent=0",
            "store_warn_percent=90",
            "store_fail_percent=70",
            "store_fail_percent=101",
            "store_fail_percent=-1",
            "store_warn_percent='60%'",
            "store_warn_percent=60.5",
            "store_percent=60",
            "command_seconds=9",
            "health_seconds=0",
            "start_health_seconds=0",
            "start_health_seconds=3601",
            "start_health_seconds=-1",
            "start_health_seconds='90s'",
            "usage_age_seconds=0",
            "usage_age_seconds='5m'",
            "program_mib=0",
        ] {
            assert!(stage(bad, own, Role::Hub).is_err(), "{bad}");
        }
        for hubs in [
            "store_warn_percent=50",
            "health_seconds=30",
            "start_health_seconds=120",
        ] {
            assert!(stage(hubs, own, Role::Seat).is_err(), "{hubs}");
        }
        // What is kept, by this installer and by one from before the store's figures.
        let kept = toml::to_string(&own).unwrap();
        assert_eq!(toml::from_str::<Limits>(&kept).unwrap(), own);
        let before = Limits {
            adaptor_seconds: 600,
            ..first
        };
        let old = "adaptor_seconds = 600\n";
        assert_eq!(toml::to_string(&before).unwrap(), old);
        assert_eq!(toml::from_str::<Limits>(old).unwrap(), before);
    }

    // The store's figures for the bridge (hgl-ai#4021).
    #[test]
    fn each_save_on_the_hubs_host_alone_states_the_store_and_the_figures_in_force() {
        let home = mac::home::Home::new(mac::home::SEAT_DIRS).unwrap();
        let mut host = home.open().unwrap();
        let mut settings = Settings::bootstrap("one", "svc", "nats://127.0.0.1:4322");
        for role in [Role::Seat, Role::Build] {
            host.role = role;
            let text = host.record(&mut toml::Table::new(), &settings).unwrap();
            assert!(!text.contains("hub_store"), "{text}");
        }
        host.role = Role::Hub;
        let mut tables = toml::Table::new();
        // No hub, no save: the bridge would take the host for another one.
        assert!(host.record(&mut tables, &settings).is_err());
        files::directory(&home.path.join("nats"), true).unwrap();
        let conf = "server_name: hgl-v3-1\nhttp: \"127.0.0.1:8323\"\n";
        mac::home::put(&home.path.join("nats/nats.conf"), conf, 0o600).unwrap();
        for (warn, fail) in [(60, 85), (70, 90), (60, 85)] {
            settings.limits.store_warn_percent = warn;
            settings.limits.store_fail_percent = fail;
            let text = host.record(&mut tables, &settings).unwrap();
            let saved: toml::Table = toml::from_str(&text).unwrap();
            let wanted = format!(
                "monitor = '127.0.0.1:8323'\nwarn_percent = {warn}\nfail_percent = {fail}\n"
            );
            let wanted: toml::Table = toml::from_str(&wanted).unwrap();
            assert_eq!(saved["hub_store"], wanted.into());
            assert!(saved["bridge"].get("hub_store").is_none());
        }
    }

    #[test]
    fn a_seat_takes_three_commands_without_their_services() {
        let program = |more: &str| -> Program {
            toml::from_str(&format!("manifest='/m'\npath='/p'\nsha256='0'\n{more}")).unwrap()
        };
        let plain = program("");
        for (unit, group) in [
            ("builder", "build"),
            ("tester", "test"),
            ("forge", "issues"),
        ] {
            let ask = |home, role: &str| plain.seat_command(home, role, unit).unwrap();
            assert_eq!(ask(Role::Seat, unit), Some(group));
            assert_eq!(ask(Role::Seat, &format!("{unit}.one")), None);
            for home in [Role::Hub, Role::Build, Role::Single] {
                assert_eq!(ask(home, unit), None, "{unit} {home:?}");
            }
            for more in ["includes=['a#1']", "[settings]\na=1"] {
                let why = program(more).seat_command(Role::Seat, unit, unit);
                let why = why.unwrap_err().to_string();
                assert!(why.contains("without service settings"), "{why}");
            }
        }
        let other = plain.seat_command(Role::Seat, "lander", "lander");
        assert_eq!(other.unwrap(), None);
    }

    #[test]
    fn a_stage_selects_one_account_of_a_seat_and_keeps_it() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        let now: toml::Value = table("account='agy-a'\nhost='one'").into();
        // A manifest of seat-agy from before the declaration, and one with it.
        for manifest in ["name='seat-agy'", "settings=['account']"] {
            let ask = |given: &str, now| seat_settings("seat-agy", manifest, &table(given), now);
            assert!(ask("", None).unwrap().is_empty());
            assert!(ask("", Some(&now)).unwrap().is_empty());
            for before in [None, Some(&now)] {
                let selected = ask("account='agy-a'", before).unwrap();
                assert_eq!(selected, table("account='agy-a'"));
            }
            let why = ask("account='agy-b'", Some(&now)).unwrap_err().to_string();
            assert!(why.contains("agy-a"), "{why}");
            for bad in [
                "account='../a'",
                "account=''",
                "account=1",
                "program='/bin/sh'",
                "account='agy-a'\nprogram='/bin/sh'",
            ] {
                assert!(ask(bad, None).is_err(), "{bad}");
            }
        }
    }

    #[test]
    fn a_seat_is_known_by_the_form_of_its_name() {
        for name in ["seat-agy", "seat-kimi", "seat-next"] {
            assert!(is_seat(name), "{name}");
        }
        for name in [
            "seat",
            "seat-",
            "seats-next",
            "next",
            "my-seat-next",
            "seat-../x",
        ] {
            assert!(!is_seat(name), "{name}");
        }
    }

    #[test]
    fn a_seat_takes_the_settings_that_its_manifest_declares() {
        let table = |text: &str| -> toml::Table { toml::from_str(text).unwrap() };
        let ask = |manifest: &str, given: &str| {
            seat_settings("seat-next", manifest, &table(given), None).map_err(|e| e.to_string())
        };
        let both = "name='seat-next'\nsettings=['account','usage']";
        let given = "account='next-1'\n[usage]\nregions=[{name='one'}]";
        assert_eq!(ask(both, given).unwrap(), table(given));
        let why = ask(both, "account='next-1'\nprogram='/bin/sh'").unwrap_err();
        assert!(
            why.contains("\"program\"") && !why.contains("/bin/sh"),
            "{why}"
        );
        for none in ["name='seat-next'", "settings=[]"] {
            assert!(ask(none, "").unwrap().is_empty());
            assert_eq!(ask(none, given).unwrap_err(), "unexpected program settings");
        }
        for own in ["logins", "host"] {
            let manifest = format!("settings=['{own}']");
            assert!(ask(&manifest, &format!("{own}='x'")).is_err(), "{own}");
        }
        assert!(ask("settings='account'", given).is_err());
    }

    #[test]
    fn a_secret_is_replaced_only_when_told_so() {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("secret").unwrap();
        let home = dir.path().canonicalize().unwrap().join("svc");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&home)
            .unwrap();
        let path = home.join("s/forge.token");
        assert!(secret(&home, &path).is_err());
        keep_secret(&home, &path, "old\n", false).unwrap();
        assert!(keep_secret(&home, &path, "new\n", false).is_err());
        assert!(keep_secret(&home, &path, "\n", true).is_err());
        assert_eq!(secret(&home, &path).unwrap(), "old\n");
        keep_secret(&home, &path, "new\n", true).unwrap();
        assert_eq!(secret(&home, &path).unwrap(), "new\n");
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
        // One that was put there by hand is named, with what is wrong.
        let mode = |mode| std::fs::set_permissions(&path, PermissionsExt::from_mode(mode)).unwrap();
        mode(0o644);
        let why = secret(&home, &path).unwrap_err().to_string();
        let at = path.display();
        assert_eq!(
            why,
            format!("unsafe managed file {at}: its mode is 0644, not 0600")
        );
        mode(0o600);
        // A run that was stopped can have removed it.
        std::fs::remove_file(&path).unwrap();
        keep_secret(&home, &path, "again\n", true).unwrap();
        assert!(keep_secret(&home, Path::new("/elsewhere/t"), "x", true).is_err());
        assert!(secret(&home, Path::new("/elsewhere/t")).is_err());
    }

    #[test]
    fn service_path_keeps_commands_first_and_includes_private_tools() {
        assert_eq!(
            service_path(Path::new("/seat")),
            "/seat/.local/bin/v3/bin:/usr/bin:/bin:/usr/sbin:/sbin:/seat/.local/bin:/seat/.cargo/bin"
        );
    }
}
