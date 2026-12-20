use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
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
    linux::Host,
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

fn read(path: &Path, uid: u32) -> Result<Option<String>> {
    if regular(path, uid)? {
        Ok(Some(fs::read_to_string(path)?))
    } else {
        Ok(None)
    }
}

fn write(path: &Path, data: &str) -> Result<()> {
    let dir = path.parent().unwrap();
    // Before the first rename even a torn staging file must not make the
    // unclaimed store look occupied. Both directories are under the v3 root.
    let stage = if path.ends_with("admin.cred") {
        dir.parent().unwrap()
    } else {
        dir
    };
    let temp = stage.join(format!(".hgl-v3-{}", new_id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(data.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

// systemd --user owns startup. Only the hub is enabled by this installer.
fn service(role: &str, server: &Path, monitor: u16) -> String {
    let (condition, start) = if role == HUB {
        (
            String::new(),
            format!(
                "ExecStart={} -c %h/.local/share/hgl-v3/nats/nats.conf\n\
             ExecStartPost=/usr/bin/curl -q -fsS --noproxy '*' --retry-connrefused --retry 10 --retry-max-time 60 --max-time 5 http://127.0.0.1:{monitor}/healthz?js-enabled-only=true\n",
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
}

impl Plan {
    fn build(p: &Profile, paths: &Paths, server: &Path, layout: &Layout) -> Result<Self> {
        let root = &paths.root;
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
            p.monitor
        );
        let mut files = Vec::new();
        let existing = read(&marker, p.uid)?;
        let admin = if let Some(text) = &existing {
            ensure!(
                root.symlink_metadata()?.mode() & 0o777 == 0o700,
                "nonprivate hub root"
            );
            ensure!(
                text.starts_with(&binding),
                "profile does not own this instance"
            );
            Credential::load("admin", &marker).map_err(|_| anyhow::anyhow!("invalid admin key"))?
        } else {
            ensure!(
                fs::read_dir(root)?.next().is_none(),
                "refusing existing data"
            );
            let admin = Credential::generate("admin")?;
            files.push((marker, binding + &admin.render()));
            admin
        };
        let old = read(&root.join("nats.conf"), p.uid)?;
        if let Some(conf) = &old {
            hub::checked_name(conf)?;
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
                owned_dir(dir, p.uid)?;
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
            let js = store.join("jetstream");
            if present(&js)? {
                owned_dir(&js, p.uid)?;
            }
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
            let c = if regular(&file, p.uid)? {
                let key = Credential::load(&id, &file)
                    .map_err(|_| anyhow::anyhow!("invalid identity file"))?;
                ensure!(
                    fs::read_to_string(&file)? == format!("{origin}{}", key.render()),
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
                owned_dir(&path, p.uid)?;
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
        if let Some(text) = read(&settings, p.uid)? {
            ensure!(
                existing.is_some() && text == bridge,
                "bridge settings collision"
            );
        } else {
            files.push((settings, bridge));
        }
        let wants = paths.units.join("default.target.wants");
        if present(&wants)? {
            owned_dir(&wants, p.uid)?;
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
            let wanted = service(role, server, p.monitor);
            let log = paths.logs.join(format!("{role}.log"));
            if regular(&log, p.uid)? {
                ensure!(existing.is_some(), "log collision");
            }
            ensure!(
                !present(&unit.with_extension("service.d"))?,
                "unit overrides present"
            );
            if let Some(text) = read(&unit, p.uid)? {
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
        })
    }

    fn install(&self, paths: &Paths, server: &Path) -> Result<()> {
        let root = &paths.root;
        // An interruption before the first commit must leave an empty root.
        // The validation file contains only public keys.
        let candidate = root.parent().unwrap().join(format!(".nats-{}", new_id()));
        write(&candidate, &self.conf)?;
        let test = Command::new(server)
            .arg("-t")
            .arg("-c")
            .arg(&candidate)
            .stdin(Stdio::null())
            .output();
        fs::remove_file(candidate)?;
        ensure!(test?.status.success(), "nats-server rejected candidate");
        if root.symlink_metadata()?.mode() & 0o777 != 0o700 {
            fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
        }
        for (path, data) in &self.files {
            if path.ends_with("admin.cred") {
                write(path, data)?;
            }
        }
        for dir in ["credentials", "store"] {
            let path = root.join(dir);
            if !present(&path)? {
                DirBuilder::new().mode(0o700).create(path)?;
            }
        }
        for dir in &self.dirs {
            DirBuilder::new().mode(0o700).create(dir)?;
        }
        for (path, data) in &self.files {
            if !path.ends_with("admin.cred") {
                write(path, data)?;
            }
        }
        if self.config_changed {
            write(&root.join("nats.conf"), &self.conf)?;
        }
        Ok(())
    }
}

pub async fn run(p: &Profile, host: &Host<'_>, mode: Mode) -> Result<()> {
    let layout = hub::contracts()?;
    let paths = Paths::open(p)?;
    let lock = File::open(&paths.root)?;
    lock.try_lock().context("another installer owns the hub")?;
    let plan = Plan::build(p, &paths, &host.server, &layout)?;
    let pid = host.inspect(&paths, false)?;
    let url = format!("nats://{}:{}", p.listen, p.client);
    let name = hub::checked_name(&plan.conf)?;
    let current = if pid.is_some() {
        let (running, _) = plan.keys.admin(&url).await?;
        ensure!(running.starts_with("hgl-v3-"), "foreign instance");
        running == name
    } else {
        false
    };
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
            plan.install(&paths, &host.server)?;
            host.control(&["daemon-reload"])?;
            ensure!(
                host.inspect(&paths, true)? == pid,
                "service changed during apply"
            );
            host.control(&["enable", SERVICE])?;
            if !current {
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
    crate::linux::health(p, &paths)?;
    let (running, js) = plan.keys.admin(&url).await?;
    ensure!(running == name, "wrong server generation");
    hub::provision(&js, &layout, mode == Mode::Apply).await?;
    plan.keys.access(&url, &layout).await
}

#[cfg(all(test, feature = "integration"))]
#[path = "fixtures.rs"]
mod fixtures;
