//! Adopt the account and paths prepared by the platform bootstrap. A
//! reviewed entry point is an input, never a command line from the profile.
use crate::{
    files,
    managed::Managed,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    hub::{cred::Credential, is_host, new_id},
    testing::player::UnitToml,
};
use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags, openat, renameat_with, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    host: String,
    machine: String,
    user: String,
    endpoint: String,
    program: BTreeMap<String, Program>,
    landing: Option<Policy>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Program {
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
#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub host: String,
    pub user: String,
    pub endpoint: String,
    pub program: BTreeMap<String, String>,
    pub landing: Option<Policy>,
    #[serde(default)]
    pub logins: BTreeMap<String, Login>,
}

#[derive(Deserialize, Serialize)]
pub struct Login {
    pub user: String,
    pub runtime: String,
    pub login_dir: bool,
}

pub struct Host {
    pub base: PathBuf,
    pub home: PathBuf,
    pub file: PathBuf,
    pub managed: Managed,
    _lock: File,
    previous: Option<String>,
    pub tables: toml::Table,
}

fn identity(tool: &str, arg: &str) -> Result<String> {
    let o = RealSystem.run(&Cmd::new(tool).arg(arg).bounded_output(1024))?;
    ensure!(o.ok() && !o.stdout_invalid, "cannot verify local identity");
    Ok(o.stdout.trim().to_owned())
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

const MAX: u64 = 512 << 20;

fn image(path: &Path, installed: bool) -> Result<Vec<u8>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !installed {
        ensure!(path.is_absolute(), "absolute path required");
    }
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.len() > 0 && m.len() <= MAX && m.mode() & 0o022 == 0,
        "unsafe program"
    );
    if installed {
        ensure!(
            m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o700 && m.nlink() == 1,
            "unsafe installed program"
        );
    }
    let mut bytes = vec![];
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 == m.len(), "program changed");
    Ok(bytes)
}

// single_user/files.rs put_file, with the bootstrap's rename-no-replace
// and a unique staging name. Initial installation never replaces a binary.
fn put_file(dir: &File, dest: &str, bytes: &[u8]) -> Result<()> {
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
        renameat_with(dir, &stage, dir, dest, RenameFlags::NOREPLACE)?;
        dir.sync_all()?;
        Ok(())
    })();
    if r.is_err() {
        let _ = unlinkat(dir, &stage, AtFlags::empty());
    }
    r
}

// v2 env::service_path, using the private staged directory and a fixed
// system path. Never inherit a calling shell's search path.
fn service_path(exe: &Path) -> String {
    let dir = exe.parent().and_then(Path::to_str).unwrap_or_default();
    let mut parts = vec!["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    if !dir.is_empty() && !parts.contains(&dir) {
        parts.insert(0, dir);
    }
    parts.join(":")
}

impl Host {
    fn stage_command(&self, unit: &str, manifest: &str, bytes: &[u8]) -> Result<()> {
        let mut root = self.base.clone();
        for component in ["units", unit, "bin"] {
            root.push(component);
            files::directory(&root, true)?;
            self.managed.destination(&root)?;
        }
        let path = root.join(format!("hgl-ai-{unit}"));
        match path.symlink_metadata() {
            Ok(_) => ensure!(image(&path, true)? == bytes, "command collision"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => put_file(
                &self.managed.destination(&root)?,
                path.file_name().unwrap().to_str().unwrap(),
                bytes,
            )?,
            Err(e) => return Err(e.into()),
        }
        let meta = root.parent().unwrap().join("unit.toml");
        if let Some(old) = self.managed.read(&meta)? {
            ensure!(old == manifest, "manifest collision");
        } else {
            self.managed.write(&meta, manifest, None)?;
        }
        Ok(())
    }

    pub fn open() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("missing home")?);
        ensure!(
            home.is_absolute() && home.canonicalize()? == home,
            "expected canonical service home"
        );
        let uid = unsafe { libc::geteuid() };
        let managed = Managed::new(&home, uid);
        let base = if cfg!(target_os = "macos") {
            home.clone()
        } else {
            home.join(".local/share/hgl-v3")
        };
        let root = managed.dir(&base)?;
        files::child_dir(&root, "bin", false)?;
        files::child_dir(&root, "logins", false)?;
        let (lock, file) = if cfg!(target_os = "macos") {
            files::directory(&home, false)?;
            files::child_dir(&root, "queue-bridge", false)?;
            (root, home.join("host.toml"))
        } else {
            files::child_dir(&root, "bridge", false)?;
            (
                files::child_dir(&root, "nats", false)?,
                base.join("bridge/host.toml"),
            )
        };
        lock.try_lock().context("installation in progress")?;
        let previous = managed.read(&file)?;
        let tables = toml::from_str(previous.as_deref().unwrap_or_default())
            .map_err(|_| anyhow::anyhow!("invalid host file"))?;
        Ok(Self {
            base,
            home,
            file,
            managed,
            _lock: lock,
            previous,
            tables,
        })
    }

    pub fn settings(&self) -> Result<Settings> {
        let settings: Settings = self
            .tables
            .get("install")
            .context("stage the host first")?
            .clone()
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid install settings"))?;
        ensure!(
            settings.user == identity("id", "-un")? && is_host(&settings.host),
            "wrong service login"
        );
        Ok(settings)
    }

    pub fn save(&mut self, settings: &Settings) -> Result<()> {
        self.tables
            .insert("install".into(), toml::Value::try_from(settings)?);
        let text = toml::to_string(&self.tables)?;
        if Some(&text) != self.previous.as_ref() {
            self.managed
                .write(&self.file, &text, self.previous.as_deref())?;
            self.previous = Some(text);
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
            &digest(&image(&path, true)?) == wanted,
            "program digest mismatch"
        );
        Ok(Cmd::new(path.to_str().context("bad program path")?)
            .cwd(&self.home)
            .env("PATH", service_path(&path))
            .env("HOME", self.home.display().to_string())
            .env("HGL_AI_HOST_FILE", self.file.display().to_string())
            .bounded_output(1 << 20))
    }

    pub fn credentials(&self) -> PathBuf {
        self.base.join(if cfg!(target_os = "macos") {
            "credentials"
        } else {
            "nats/credentials"
        })
    }

    pub fn credential(&self, role: &str, identity: &str) -> Result<Credential> {
        let dir = self.credentials();
        self.managed.dir(&dir)?;
        let data = files::read_at(
            &files::directory(&dir, false)?,
            &format!("{role}.cred"),
            16384,
        )?;
        let c = Credential::parse(std::str::from_utf8(&data)?)
            .map_err(|_| anyhow::anyhow!("invalid credential"))?;
        ensure!(c.identity == identity, "wrong credential");
        Ok(c)
    }

    // v2 users/audit: the exact layout now comes from the contract renderer.
    // Compare the whole account block including imports, exports, placement,
    // identity marks and both directions of every user's permissions.
    pub fn audit(&self, s: &Settings) -> Result<(crate::hub::Keys, Vec<String>, String)> {
        let layout = crate::hub::contracts()?;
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
        let admin = Credential::parse(&read("admin.cred")?)
            .map_err(|_| anyhow::anyhow!("invalid administrator"))?;
        ensure!(admin.identity == "admin", "wrong admin");
        let hosts: Vec<_> = conf
            .lines()
            .filter_map(|line| line.split_once("  # bridge.").map(|(_, h)| h.to_owned()))
            .collect();
        ensure!(
            hosts.first() == Some(&s.host),
            "wrong local bridge identity"
        );
        let mut users = vec![];
        for (role, id) in crate::hub::principals(&layout, &hosts)? {
            users.push(self.credential(&role, &id)?);
        }
        let keys = crate::hub::Keys { admin, users };
        keys.audit(&layout, &conf)?;
        Ok((keys, hosts, name))
    }

    pub fn stage(&mut self, s: Stage) -> Result<()> {
        ensure!(
            is_host(&s.host)
                && s.machine == identity("uname", "-n")?
                && s.user == identity("id", "-un")?,
            "host or user mismatch"
        );
        ensure!(
            s.endpoint
                .split_once("://")
                .is_some_and(|(scheme, addr)| matches!(scheme, "nats" | "tls")
                    && !addr.is_empty()
                    && addr
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-:[]".contains(&c))),
            "invalid hub endpoint"
        );
        ensure!(!s.program.is_empty(), "no reviewed programs");
        let mut settings = if self.tables.contains_key("install") {
            let old = self.settings()?;
            ensure!(
                old.host == s.host && old.endpoint == s.endpoint,
                "another installation"
            );
            old
        } else {
            Settings {
                host: s.host.clone(),
                user: s.user,
                endpoint: s.endpoint.clone(),
                ..Settings::default()
            }
        };
        if !cfg!(target_os = "macos") {
            ensure!(
                self.tables
                    .get("bridge")
                    .and_then(|v| v.get("host"))
                    .and_then(|v| v.as_str())
                    == Some(&s.host),
                "bootstrap host mismatch"
            );
            self.audit(&settings)?;
        }
        if let Some(policy) = s.landing {
            crate::doctor::landing(&policy, &self.home)?;
            settings.landing = Some(policy);
        }
        let dir = self.managed.destination(&self.base.join("bin"))?;
        let layout = crate::hub::contracts()?;
        let mut pending = vec![];
        let mut commands = vec![];
        for (role, input) in &s.program {
            let manifest = fs::read_to_string(&input.manifest)?;
            let unit: UnitToml =
                toml::from_str(&manifest).map_err(|_| anyhow::anyhow!("invalid manifest"))?;
            let name = unit.name.as_str();
            ensure!(
                is_host(name) && !name.starts_with(|c: char| c.is_ascii_digit()),
                "bad unit name"
            );
            let account = layout.units.iter().find(|u| u.unit == name);
            ensure!(
                account.is_some()
                    || name == "install"
                    || matches!(
                        name,
                        "seat-claude" | "seat-agy" | "seat-codex" | "seat-kimi"
                    ),
                "unknown unit"
            );
            let platform = if cfg!(target_os = "macos") {
                "macos-arm64"
            } else if cfg!(target_arch = "aarch64") {
                "linux-arm64"
            } else {
                "linux-x86_64"
            };
            ensure!(
                !unit.job.is_empty() && unit.platforms.iter().any(|p| p == platform),
                "unsupported program"
            );
            let service = account.is_some_and(|u| u.identity.is_some());
            let per_host = account.is_some_and(|u| u.per_host);
            let principal = if per_host {
                format!("{name}.{}", s.host)
            } else {
                name.into()
            };
            ensure!(
                *role == principal || (name == "deploy" && role == "deploy-agent"),
                "role does not match manifest"
            );
            if cfg!(target_os = "macos") && service {
                ensure!(
                    name == "bridge" || role == "deploy-agent",
                    "unsupported Mac service"
                );
            }
            if service {
                ensure!(
                    crate::hub::APPLICATIONS.contains(&name),
                    "no staged launch definition"
                );
                let identity = account.unwrap().identity.as_ref().unwrap();
                let identity = if per_host {
                    format!("{identity}.{}", s.host)
                } else {
                    identity.clone()
                };
                self.credential(role, &identity)?;
                let cred_path = self.credentials().join(format!("{role}.cred"));
                let table = self
                    .tables
                    .entry(role.split('.').next().unwrap().to_string())
                    .or_insert_with(|| toml::Table::new().into())
                    .as_table_mut()
                    .context("invalid service table")?;
                let mut hub = toml::Table::new();
                hub.insert("url".into(), s.endpoint.clone().into());
                hub.insert("credential".into(), cred_path.display().to_string().into());
                table.insert("hub".into(), hub.into());
            }
            if name.starts_with("seat-") {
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
            }
            let bytes = image(&input.path, false)?;
            ensure!(digest(&bytes) == input.sha256, "reviewed digest mismatch");
            if !unit.commands.is_empty() && role == &principal {
                commands.push((name.to_owned(), manifest, input));
            }
            let alias = match name {
                "cli" => Some("hgl-ai"),
                "deploy" if cfg!(target_os = "macos") => Some("deploy"),
                _ if per_host => Some(name),
                _ => None,
            };
            for dest in [Some(role.as_str()), alias].into_iter().flatten() {
                let path = self.base.join("bin").join(dest);
                match path.symlink_metadata() {
                    Ok(_) => ensure!(image(&path, true)? == bytes, "program collision"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        pending.push((dest.to_owned(), input.path.clone(), input.sha256.clone()))
                    }
                    Err(e) => return Err(e.into()),
                }
                settings.program.insert(dest.into(), input.sha256.clone());
            }
        }
        if let Some(policy) = &settings.landing {
            for unit in ["coordinator", "lander"] {
                let t = self
                    .tables
                    .entry(unit.to_owned())
                    .or_insert_with(|| toml::Table::new().into())
                    .as_table_mut()
                    .context("policy settings")?;
                t.insert("landing".into(), policy.path.display().to_string().into());
            }
        }
        if cfg!(target_os = "macos") && settings.program.contains_key("bridge") {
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
        for (unit, manifest, program) in commands {
            let bytes = image(&program.path, false)?;
            ensure!(digest(&bytes) == program.sha256, "command changed");
            self.stage_command(&unit, &manifest, &bytes)?;
        }
        self.save(&settings)?;
        for (dest, path, sha) in pending {
            let bytes = image(&path, false)?;
            ensure!(digest(&bytes) == sha, "staging input changed");
            put_file(&dir, &dest, &bytes)?;
        }
        println!("staged reviewed programs, activation remains separate");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_path_puts_exe_dir_first() {
        assert_eq!(
            service_path(Path::new("/opt/x/bin/hgl-ai")),
            "/opt/x/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        assert_eq!(
            service_path(Path::new("/usr/bin/hgl-ai")),
            "/usr/bin:/bin:/usr/sbin:/sbin"
        );
    }
}
