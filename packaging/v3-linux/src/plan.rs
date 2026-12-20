use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{
    hub::{cred::Credential, new_id},
    testing::layout::Layout,
};

use crate::{
    Mode, Profile,
    hub::{self, Keys},
    managed::Managed,
};

pub const HUB: &str = "nats";
const SERVICE: &str = "hgl-v3-nats.service";

pub fn services() -> impl Iterator<Item = &'static str> {
    std::iter::once(HUB).chain(hub::APPLICATIONS.iter().copied())
}

pub struct Paths {
    pub root: PathBuf,
    units: PathBuf,
    logs: PathBuf,
    work: PathBuf,
    pub managed: Managed,
}

impl Paths {
    fn open(p: &Profile) -> Result<Self> {
        let check = |suffix: &str| -> Result<PathBuf> {
            let mut path = p.home.clone();
            for part in suffix.split('/') {
                path.push(part);
                owned_dir(&path, p.uid)?;
            }
            Ok(path)
        };
        Ok(Self {
            root: check(".local/share/hgl-v3/nats")?,
            units: check(".config/systemd/user")?,
            logs: check(".local/state/hgl-v3/logs")?,
            work: check("work")?.join("hgl-v3"),
            managed: Managed::new(&p.home, p.uid),
        })
    }

    pub fn unit(&self, role: &str) -> PathBuf {
        self.units.join(format!("hgl-v3-{role}.service"))
    }
}

pub fn owned_dir(path: &Path, uid: u32) -> Result<()> {
    let m = path
        .symlink_metadata()
        .context("required directory missing")?;
    ensure!(
        m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0,
        "unsafe directory"
    );
    Ok(())
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn regular(path: &Path, uid: u32) -> Result<bool> {
    if !present(path)? {
        return Ok(false);
    }
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_file() && m.uid() == uid && m.mode() & 0o777 == 0o600 && m.nlink() == 1,
        "unsafe managed file"
    );
    Ok(true)
}

// systemd --user owns startup. Only the hub is enabled by this installer.
fn service(role: &str, server: &Path, monitor: std::net::SocketAddrV4) -> String {
    let (condition, start) = if role == HUB {
        (
            String::new(),
            format!(
                "ExecStart={} -c %h/.local/share/hgl-v3/nats/nats.conf\n\
             ExecStartPost=/usr/bin/curl -q -fsS --noproxy '*' --retry-connrefused --retry 10 --retry-max-time 60 --max-time 5 http://{monitor}/healthz?js-enabled-only=true\n",
                server.display()
            ),
        )
    } else {
        let program = format!("%h/.local/share/hgl-v3/bin/{role}");
        let env = if role == "bridge" {
            "Environment=HGL_AI_HOST_FILE=%h/.local/share/hgl-v3/bridge/host.toml\n"
        } else {
            ""
        };
        (
            format!("After={SERVICE}\nConditionFileIsExecutable={program}\n"),
            format!("{env}ExecStart={program}\n"),
        )
    };
    format!(
        "# Written by hgl-v3-linux\n\
        [Unit]\nDescription=HGL v3 {role}\n{condition}\n\
        [Service]\nType=exec\nUMask=0077\n{start}\
        Restart=on-failure\nRestartSec=10\n\
        StandardOutput=append:%h/.local/state/hgl-v3/logs/{role}.log\n\
        StandardError=append:%h/.local/state/hgl-v3/logs/{role}.log\n\n\
        [Install]\nWantedBy=default.target\n"
    )
}

struct Plan {
    keys: Keys,
    conf: String,
    files: Vec<(PathBuf, String)>,
    dirs: Vec<PathBuf>,
    config_changed: bool,
    old: Option<String>,
    journal: Option<String>,
}

impl Plan {
    fn build(p: &Profile, paths: &Paths, server: &Path, layout: &Layout) -> Result<Self> {
        let root = &paths.root;
        let managed = &paths.managed;
        for dest in [
            root.as_path(),
            root.parent().unwrap(),
            &paths.units,
            &paths.logs,
            paths.work.parent().unwrap(),
        ] {
            managed.destination(dest)?;
        }
        ensure!(
            managed.dir(root)?.metadata()?.dev()
                == managed.dir(root.parent().unwrap())?.metadata()?.dev(),
            "admin staging and NATS root require the same filesystem"
        );
        let marker = root.join("admin.cred");
        let binding = format!(
            "# hgl-v3 {} {} {} {} {} {} {} {}\n",
            p.uid,
            p.machine,
            p.host,
            p.home.display(),
            p.listen,
            p.client,
            p.local,
            p.monitor_addr()
        );
        let mut files = Vec::new();
        let existing = managed.read(&marker)?;
        let admin = if let Some(text) = &existing {
            ensure!(
                root.symlink_metadata()?.mode() & 0o777 == 0o700,
                "nonprivate hub root"
            );
            ensure!(
                text.starts_with(&binding),
                "profile does not own this instance"
            );
            let key = Credential::parse(text).map_err(|_| anyhow::anyhow!("invalid admin key"))?;
            ensure!(
                key.identity == "admin" && *text == format!("{binding}{}", key.render()),
                "invalid admin credential"
            );
            key
        } else {
            ensure!(
                fs::read_dir(root)?.next().is_none(),
                "refusing existing data"
            );
            let admin = Credential::generate("admin")?;
            files.push((marker, binding + &admin.render()));
            admin
        };
        let old = managed.read(&root.join("nats.conf"))?;
        let journal = managed.read(&root.join("generation"))?;
        if let Some(conf) = &old {
            let disk = hub::checked_name(conf)?;
            let names = journal
                .as_deref()
                .context("missing generation")?
                .lines()
                .collect::<Vec<_>>();
            ensure!(
                match names.as_slice() {
                    [only] => *only == disk,
                    [previous, next] | [_, previous, next] => *previous == disk || *next == disk,
                    _ => false,
                },
                "untracked disk generation"
            );
            ensure!(
                conf.contains(&format!(
                    r#"nkey: "{}" }}  # administrator"#,
                    admin.public_key()
                )),
                "admin mismatch"
            );
        }
        let creds = root.join("credentials");
        let store = root.join("store");
        for dir in [&creds, &store] {
            if present(dir)? {
                managed.destination(dir)?;
                ensure!(
                    dir.symlink_metadata()?.mode() & 0o077 == 0,
                    "private directory required"
                );
            } else {
                ensure!(old.is_none(), "missing credential directory or store");
            }
        }
        if present(&store)? {
            if old.is_none() {
                ensure!(fs::read_dir(&store)?.next().is_none(), "unmanaged store");
            }
            managed.check_store(root)?;
        }
        if regular(&root.join("nats.pid"), p.uid)? {
            ensure!(old.is_some(), "unknown PID file");
        }
        let mut users = Vec::new();
        for (principal, id) in hub::principals(layout, &p.host)? {
            let origin = format!("# issued by {} for {principal}\n", admin.public_key());
            let file = creds.join(format!("{principal}.cred"));
            let label = format!("  # {id}");
            let prior: Vec<_> = old
                .as_deref()
                .unwrap_or_default()
                .lines()
                .filter(|l| l.ends_with(&label))
                .collect();
            let issued = if present(&creds)? {
                managed.read(&file)?
            } else {
                None
            };
            let c = if let Some(text) = issued {
                let key = Credential::parse(&text)
                    .map_err(|_| anyhow::anyhow!("invalid identity file"))?;
                ensure!(
                    key.identity == id && text == format!("{origin}{}", key.render()),
                    "foreign identity file"
                );
                if !prior.is_empty() {
                    ensure!(
                        prior.iter().any(|line|line.contains(&format!(r#"nkey: "{}","#, key.public_key()))),
                        "identity key mismatch"
                    );
                }
                key
            } else {
                ensure!(prior.is_empty(), "missing issued key, restore it");
                let c = Credential::generate(&id)?;
                files.push((file, format!("{origin}{}", c.render())));
                c
            };
            users.push(c);
        }
        let keys = Keys { admin, users };
        let conf = keys.render(layout, p, root)?;
        let config_changed = old.as_deref() != Some(&conf);
        let base = root.parent().unwrap();
        let mut dirs = Vec::new();
        for path in [
            "bin",
            "tools",
            "skills",
            "logins",
            "sessions",
            "build",
            "test",
            "bridge",
            "contracts",
        ]
        .into_iter()
        .map(|name| base.join(name))
        .chain([paths.work.clone()])
        {
            if present(&path)? {
                managed.destination(&path)?;
                ensure!(
                    path.symlink_metadata()?.mode() & 0o777 == 0o700,
                    "nonprivate application directory"
                );
            } else {
                dirs.push(path);
            }
        }
        let settings = base.join("bridge/host.toml");
        let bridge = format!(
            "[bridge]\nhost = \"{}\"\nroles = \"{base}/bin/roles\"\ndata_dir = \"{base}/bridge\"\ncontracts = \"{base}/contracts\"\n",
            p.host,
            base = base.display()
        );
        if present(settings.parent().unwrap())?
            && let Some(text) = managed.read(&settings)?
        {
            ensure!(
                existing.is_some() && text == bridge,
                "bridge settings collision"
            );
        } else {
            files.push((settings, bridge));
        }
        let wants = paths.units.join("default.target.wants");
        if present(&wants)? {
            managed.destination(&wants)?;
        }
        for role in services() {
            let unit = paths.unit(role);
            let link = wants.join(unit.file_name().unwrap());
            if present(&link)? {
                let target = fs::read_link(&link)?;
                ensure!(
                    role == HUB
                        && existing.is_some()
                        && (target == unit || target == Path::new("..").join(SERVICE)),
                    "enable link collision"
                );
            }
            let wanted = service(role, server, p.monitor_addr());
            let log = paths.logs.join(format!("{role}.log"));
            if regular(&log, p.uid)? {
                ensure!(existing.is_some(), "log collision");
            }
            ensure!(
                !present(&unit.with_extension("service.d"))?,
                "unit overrides present"
            );
            if let Some(text) = managed.read(&unit)? {
                ensure!(existing.is_some() && text == wanted, "unit collision");
            } else {
                files.push((unit, wanted));
            }
        }
        Ok(Self {
            keys,
            conf,
            files,
            dirs,
            config_changed,
            old,
            journal,
        })
    }

    fn accepts(&self, running: &str) -> Result<()> {
        let disk = hub::checked_name(self.old.as_deref().context("running without config")?)?;
        let journal = self.journal.as_deref().context("untracked instance")?;
        ensure!(
            running == disk || journal.lines().next() == Some(running),
            "unknown running generation"
        );
        Ok(())
    }

    // When replacing an unactivated candidate, the running generation can
    // differ from both sides of the rename. Keep all three until activation.
    fn intent(&self, running: Option<&str>) -> Result<String> {
        let next = hub::checked_name(&self.conf)?;
        let Some(old) = &self.old else {
            return Ok(next);
        };
        let disk = hub::checked_name(old)?;
        Ok(match running {
            Some(live) if live != disk => format!("{live}\n{disk}\n{next}"),
            _ => format!("{disk}\n{next}"),
        })
    }

    fn install(&self, paths: &Paths, server: &Path, running: Option<&str>) -> Result<()> {
        let root = &paths.root;
        let managed = &paths.managed;
        // An interruption before the first commit must leave an empty root.
        // The validation file contains only public keys.
        let candidate = root.parent().unwrap().join(format!(".nats-{}", new_id()));
        managed.write(&candidate, &self.conf, None)?;
        let test = Command::new(server)
            .arg("-t")
            .arg("-c")
            .arg(&candidate)
            .stdin(Stdio::null())
            .output();
        let validated = managed.read(&candidate)?.as_deref() == Some(&self.conf);
        managed.remove_temp(&candidate)?;
        ensure!(validated, "candidate changed during validation");
        ensure!(test?.status.success(), "nats-server rejected candidate");
        let pinned = managed.destination(root)?;
        if pinned.metadata()?.mode() & 0o777 != 0o700 {
            pinned.set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        for (path, data) in &self.files {
            if path.ends_with("admin.cred") {
                managed.write(path, data, None)?;
            }
        }
        for dir in ["credentials", "store"] {
            let path = root.join(dir);
            if !present(&path)? {
                managed.mkdir(&path)?;
            } else {
                managed.destination(&path)?;
            }
        }
        for dir in &self.dirs {
            managed.mkdir(dir)?;
        }
        for (path, data) in &self.files {
            if !path.ends_with("admin.cred") {
                managed.write(path, data, None)?;
            }
        }
        if self.config_changed {
            let intent = self.intent(running)?;
            managed.write(&root.join("generation"), &intent, self.journal.as_deref())?;
            managed.write(&root.join("nats.conf"), &self.conf, self.old.as_deref())?;
        }
        Ok(())
    }
}

// A fixture exercises the complete transition with real ephemeral NATS servers.
pub trait Manager {
    fn server(&self) -> &Path;
    fn inspect(&self, paths: &Paths, installed: bool) -> Result<Option<u32>>;
    fn control(&self, args: &[&str]) -> Result<String>;
    fn url(&self) -> String;
    fn capacity(&self, paths: &Paths, used_memory: u64, used_disk: u64) -> Result<()>;
    fn health(&self, paths: &Paths) -> Result<()>;
}

pub async fn run(p: &Profile, host: &impl Manager, mode: Mode) -> Result<()> {
    let layout = hub::contracts()?;
    let paths = Paths::open(p)?;
    let lock = paths.managed.dir(&paths.root)?;
    lock.try_lock().context("another installer owns the hub")?;
    let plan = Plan::build(p, &paths, host.server(), &layout)?;
    let pid = host.inspect(&paths, false)?;
    let name = hub::checked_name(&plan.conf)?;
    // Only authenticated JetStream usage counts toward the ceiling. When
    // stopped, require space for the entire budget even on an existing store.
    let (before, memory, storage) = if pid.is_some() {
        let (running, js) = plan.keys.admin(&host.url()).await?;
        plan.accepts(&running)?;
        let usage = js.query_account().await?;
        (Some(running), usage.memory, usage.storage)
    } else {
        (None, 0, 0)
    };
    let current = before.as_ref() == Some(&name);
    if mode != Mode::Verify {
        host.capacity(&paths, memory, storage)?;
    }
    println!(
        "preflight passed, {} new directories, {} new files, config change {}, activation needed {}",
        plan.dirs.len(),
        plan.files.len(),
        plan.config_changed,
        !current
    );
    println!("applications stopped (including bridge, builder and tester), pending configuration");
    println!("#2479 pending: all units can read all events, notes and identified buckets");
    match mode {
        Mode::Prepare => return Ok(()),
        Mode::Apply => {
            plan.install(&paths, host.server(), before.as_deref())?;
            host.control(&["daemon-reload"])?;
            ensure!(
                host.inspect(&paths, true)? == pid,
                "service changed during apply"
            );
            host.control(&["enable", SERVICE])?;
            if !current {
                if let Some(before) = &before {
                    let (running, _) = plan.keys.admin(&host.url()).await?;
                    ensure!(&running == before, "running generation changed");
                }
                ensure!(
                    host.inspect(&paths, true)? == pid,
                    "service changed before activation"
                );
                host.control(&[if pid.is_some() { "restart" } else { "start" }, SERVICE])?;
            }
        }
        Mode::Verify => ensure!(
            plan.dirs.is_empty() && plan.files.is_empty() && !plan.config_changed && current,
            "service drift"
        ),
    }
    ensure!(
        host.control(&["is-enabled", SERVICE])? == "enabled"
            && host.inspect(&paths, true)?.is_some(),
        "hub inactive"
    );
    host.health(&paths)?;
    let (running, js) = plan.keys.admin(&host.url()).await?;
    ensure!(running == name, "wrong server generation");
    ensure!(
        paths.managed.read(&paths.root.join("nats.conf"))?.as_ref() == Some(&plan.conf),
        "configuration changed during activation"
    );
    let journal = paths.root.join("generation");
    let recorded = paths
        .managed
        .read(&journal)?
        .context("lost generation record")?;
    if recorded != name {
        ensure!(mode == Mode::Apply, "pending activation");
        let expected = if plan.config_changed {
            plan.intent(before.as_deref())?
        } else {
            plan.journal.context("missing generation")?
        };
        ensure!(recorded == expected, "generation changed during activation");
        paths.managed.write(&journal, &name, Some(&recorded))?;
    }
    paths.managed.check_store(&paths.root)?;
    hub::provision(&js, &layout, mode == Mode::Apply).await?;
    plan.keys.access(&host.url(), &layout).await
}

#[cfg(all(test, feature = "integration"))]
#[path = "tests.rs"]
mod fixtures;
