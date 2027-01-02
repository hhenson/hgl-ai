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
    change::Change,
    hub::{self, Keys, Missing},
    managed::Managed,
    refusal::{Found, look, parsed, seen},
    rights::{self, Left, Record},
    sweep,
};

pub const HUB: &str = "nats";
const SERVICE: &str = "hgl-v3-nats.service";

pub fn services() -> impl Iterator<Item = &'static str> {
    [HUB, sweep::ROLE]
        .into_iter()
        .chain(hub::APPLICATIONS.iter().copied())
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
        .with_context(|| format!("required directory missing: {}", path.display()))?;
    let found = Found::new(&m).folder().owner(uid).closed();
    found.accept("unsafe directory", path)
}

fn present(path: &Path) -> Result<bool> {
    Ok(seen(path)?.is_some())
}

fn regular(path: &Path, uid: u32) -> Result<bool> {
    if !present(path)? {
        return Ok(false);
    }
    let m = look(path)?;
    let found = Found::new(&m).file().owner(uid).mode(0o600).one_link();
    found.accept("unsafe managed file", path)?;
    Ok(true)
}

// systemd --user owns startup. Only the hub and its sweep are enabled by this installer.
fn service(role: &str, server: &Path, monitor: std::net::SocketAddrV4) -> String {
    if role == HUB {
        unit_text(
            role,
            String::new(),
            format!(
                "ExecStart={} -c %h/.local/share/hgl-v3/nats/nats.conf\n\
             ExecStartPost=/usr/bin/curl -q -fsS --noproxy '*' --retry-connrefused --retry 10 --retry-max-time 60 --max-time 5 http://{monitor}/healthz?js-enabled-only=true\n",
                server.display()
            ),
        )
    } else if role == sweep::ROLE {
        sweep_unit()
    } else {
        application(role)
    }
}

/// It starts and stops with the hub: a stop waits for the call under way ([`sweep::STOP`]),
/// whose lock and purges would else stay. The program is staged later than the first apply, and the service
/// ends by itself once another version has its place, so it is started again after any end.
fn sweep_unit() -> String {
    let text = unit_text(
        sweep::ROLE,
        format!("After={SERVICE}\nPartOf={SERVICE}\n"),
        "ExecStart=%h/.local/share/hgl-v3/bin/install install sweep\n".into(),
    );
    text.replace(
        "Restart=on-failure\nRestartSec=10\n",
        &format!(
            "Restart=always\nRestartSec=60\nTimeoutStopSec={}\n",
            sweep::STOP.as_secs()
        ),
    )
    .replace(
        "WantedBy=default.target\n",
        &format!("WantedBy=default.target {SERVICE}\n"),
    )
}

/// Leave rules and deploy running until the last tick, whichever slot runs.
/// After alone never starts a disabled service.
pub fn order(role: &str) -> String {
    if role != hub::SCHEDULER {
        return String::new();
    }
    let mut after = String::from("After=hgl-v3-rules.service hgl-v3-deploy.service");
    for app in ["rules", hub::DEPLOY] {
        for slot in crate::pair::slots(app) {
            after.push(' ');
            after.push_str(&crate::pair::slot(app, slot));
        }
    }
    after.push('\n');
    after
}

pub fn application(role: &str) -> String {
    let program = format!("%h/.local/share/hgl-v3/bin/{role}");
    let after = order(role);
    let env = if role == "bridge" {
        "Environment=HGL_AI_HOST_FILE=%h/.local/share/hgl-v3/bridge/host.toml\n"
    } else {
        ""
    };
    unit_text(
        role,
        format!("After={SERVICE}\n{after}ConditionFileIsExecutable={program}\n"),
        format!("{env}ExecStart={program}\n"),
    )
}

fn unit_text(role: &str, condition: String, start: String) -> String {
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

// Read-only adoption is also valid after the operator enables a staged
// application. Keep stopped/disabled requirements on the mutating hub plan.
pub fn check_app(home: &Path, managed: &Managed, role: &str, staged: bool) -> Result<()> {
    ensure!(hub::APPLICATIONS.contains(&role), "unexpected application");
    let units = home.join(".config/systemd/user");
    let name = format!("hgl-v3-{role}.service");
    let path = units.join(&name);
    ensure!(
        managed.read(&path)?.as_ref() == Some(&application(role)),
        "application definition drift"
    );
    crate::weight::drop_ins(managed, &path)?;
    let wants = units.join("default.target.wants");
    if present(&wants)? {
        managed.dir(&wants)?;
        let link = wants.join(&name);
        if present(&link)? {
            let target = fs::read_link(link)?;
            ensure!(
                staged && (target == path || target == Path::new("..").join(name)),
                "unexpected application enable link"
            );
        }
    }
    Ok(())
}

pub fn stub(base: &Path, host: &str) -> String {
    format!(
        "[bridge]\nhost = \"{}\"\nroles = \"{base}/bin/roles\"\ndata_dir = \"{base}/bridge\"\ncontracts = \"{base}/contracts\"\n",
        host,
        base = base.display()
    )
}
fn bootstrap_settings(text: &str, path: &Path, bridge: &str) -> Result<bool> {
    let expected: toml::Table = toml::from_str(bridge)?;
    let actual: toml::Table = parsed(text, "invalid bridge settings", path)?;
    Ok(expected["bridge"]
        .as_table()
        .unwrap()
        .iter()
        .all(|(k, v)| actual.get("bridge").and_then(|b| b.get(k)) == Some(v)))
}

// A worker launcher's service file is pinned by stage. Changing the
// grants cannot migrate those pins. Refuse even an interrupted stage
// with an incompatible file, before writing a candidate or retiring REQ.
fn check_worker_layout(paths: &Paths, layout: &Layout, host: &str) -> Result<()> {
    let base = paths.root.parent().unwrap();
    let services = base.join("services");
    let has_services = present(&services)?;
    if has_services {
        paths.managed.dir(&services)?;
    }
    for unit in crate::requests::WORKERS {
        let file = services.join(format!("{unit}.toml"));
        if !has_services || !present(&file)? {
            ensure!(
                !present(&base.join("bin").join(unit))?,
                "missing {unit} service settings"
            );
            continue;
        }
        let text = paths
            .managed
            .read(&file)?
            .context("worker settings disappeared")?;
        let worker = layout
            .units
            .iter()
            .find(|u| u.unit == unit)
            .context("worker contract")?;
        let principal = if worker.per_host {
            format!("{unit}.{host}")
        } else {
            unit.to_owned()
        };
        let credential = paths.root.join(format!("credentials/{principal}.cred"));
        let config: toml::Table = parsed(&text, "invalid worker settings", &file)?;
        ensure!(
            config
                .get("hub")
                .and_then(|hub| hub.get("credential"))
                .and_then(|v| v.as_str())
                == credential.to_str(),
            "staged {unit} credential incompatible with requested grants. Before the grants give each host a worker: install migrate-workers"
        );
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Retirement {
    issuer: String,
    host: String,
    keys: std::collections::BTreeMap<String, String>,
}

impl Retirement {
    fn read_key(&self, paths: &Paths, id: &str) -> Result<Option<String>> {
        let path = paths.root.join(format!("credentials/{id}.cred"));
        let Some(text) = paths.managed.read(&path)? else {
            return Ok(None);
        };
        let key = hub::credential(&text, "invalid retiring key", &path)?;
        ensure!(
            key.identity == id
                && text == format!("# issued by {} for {id}\n{}", self.issuer, key.render()),
            "foreign retiring key {}: it is not as this administrator issued it",
            path.display()
        );
        Ok(Some(key.public_key()))
    }

    fn validate(&self, paths: &Paths, prior: Option<&str>) -> Result<()> {
        ensure!(
            self.keys.contains_key(&format!("bridge.{}", self.host)),
            "missing retiring bridge"
        );
        for id in self.keys.keys() {
            ensure!(
                ["bridge", "builder", "tester"]
                    .iter()
                    .any(|u| *id == format!("{u}.{}", self.host)),
                "foreign removal intent"
            );
        }
        for unit in ["bridge", "builder", "tester"] {
            let id = format!("{unit}.{}", self.host);
            let expected = self.keys.get(&id);
            if let Some(key) = self.read_key(paths, &id)? {
                ensure!(expected == Some(&key), "retiring issuance changed");
            } else {
                ensure!(prior.is_none() || expected.is_none(), "missing active key");
            }
            if let Some(conf) = prior {
                let lines = conf
                    .lines()
                    .filter(|l| l.ends_with(&format!("  # {id}")))
                    .collect::<Vec<_>>();
                ensure!(
                    match (expected, lines.as_slice()) {
                        (None, []) => true,
                        (Some(key), [line]) => line.contains(&format!(r#"nkey: "{}","#, key)),
                        _ => false,
                    },
                    "retiring grant mismatch"
                );
            }
        }
        Ok(())
    }
}

// The buckets that this hub was given, by unit, after the administrator's
// public key. A unit of the contracts that is not in it is new, and gets its
// bucket. A bucket that is in it and missing is lost state. The record grows
// only after a new bucket is verified, so an interrupted run can go on.
pub const BUCKETS: &str = "buckets";

/// The record of a deploy agent that loses its key, before its host's name. It stays until
/// the hub refuses the key.
const REVOKING: &str = "revoking-";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Revocation {
    issuer: String,
    host: String,
    key: String,
}

impl Revocation {
    fn record(root: &Path, host: &str) -> PathBuf {
        root.join(format!("{REVOKING}{host}"))
    }

    fn file(root: &Path, host: &str) -> PathBuf {
        let name = format!("{}.cred", hub::agent_on(host));
        root.join("credentials").join(name)
    }

    /// The key of the agent on `host` as `issuer` gave it out. None once it is removed.
    fn issued(paths: &Paths, issuer: &str, host: &str) -> Result<Option<Credential>> {
        let file = Self::file(&paths.root, host);
        if !present(file.parent().unwrap())? {
            return Ok(None);
        }
        let Some(text) = paths.managed.read(&file)? else {
            return Ok(None);
        };
        let key = hub::credential(&text, "invalid deploy agent key", &file)?;
        let origin = format!("# issued by {issuer} for {}\n", hub::agent_on(host));
        ensure!(
            key.identity == hub::DEPLOY && text == format!("{origin}{}", key.render()),
            "foreign deploy agent key {}: it is not as this administrator issued it",
            file.display()
        );
        Ok(Some(key))
    }

    /// The end of the agent on `host`, with whether its record is still to be written. None
    /// if there is nothing left to end.
    fn begin(paths: &Paths, issuer: &str, host: &str) -> Result<Option<(Self, bool)>> {
        let issued = Self::issued(paths, issuer, host)?.map(|key| key.public_key());
        let record = Self::record(&paths.root, host);
        if let Some(text) = paths.managed.read(&record)? {
            let found: Self = parsed(&text, "invalid revocation record", &record)?;
            ensure!(
                found.host == host && found.issuer == issuer,
                "foreign revocation record {}: it is for another host or of another administrator",
                record.display()
            );
            ensure!(
                issued.is_none_or(|key| key == found.key),
                "the key of a deploy agent changed during its revocation"
            );
            return Ok(Some((found, false)));
        }
        Ok(issued.map(|key| {
            let (issuer, host) = (issuer.to_owned(), host.to_owned());
            (Self { issuer, host, key }, true)
        }))
    }
}

/// The other hosts whose deploy agent `conf` admits, by the key files here. The hub's own
/// file cannot name them, as all have one identity.
pub fn agents(managed: &Managed, root: &Path, conf: &str) -> Result<Vec<String>> {
    let creds = root.join("credentials");
    if !present(&creds)? {
        return Ok(vec![]);
    }
    managed.dir(&creds)?;
    let admitted = hub::keys(conf);
    let mut out = vec![];
    for entry in fs::read_dir(&creds)? {
        let name = entry?.file_name();
        let Some(host) = name.to_str().and_then(|name| {
            let name = name.strip_prefix(hub::AGENT)?.strip_prefix('.')?;
            name.strip_suffix(".cred")
        }) else {
            continue;
        };
        let path = creds.join(&name);
        let text = managed.read(&path)?;
        let text = text.context("a deploy agent key disappeared")?;
        let key = hub::credential(&text, "invalid deploy agent key", &path)?;
        if admitted.contains(&(key.identity.as_str(), key.public_key().as_str())) {
            out.push(host.to_owned());
        }
    }
    out.sort();
    Ok(out)
}

type Names = std::collections::BTreeSet<String>;

pub fn with_buckets(layout: &Layout) -> impl Iterator<Item = &String> {
    let units = layout.units.iter().filter(|u| u.identity.is_some());
    units.map(|u| &u.unit)
}

fn bucket_record(admin: &str, names: &Names) -> String {
    let names = names.iter().map(String::as_str);
    let lines: Vec<_> = std::iter::once(admin).chain(names).collect();
    lines.join("\n")
}

/// The configuration of the hub in the file `path`. The cause names a line by its number alone.
fn nats_conf(text: &str, path: &Path) -> Result<crate::conf::Value> {
    crate::conf::parse(text)
        .map_err(|e| anyhow::anyhow!("invalid NATS configuration {}: {e}", path.display()))
}

fn given(managed: &Managed, root: &Path, admin: &str, conf: &str) -> Result<(Names, bool)> {
    let record = root.join(BUCKETS);
    if let Some(text) = managed.read(&record)? {
        let mut lines = text.lines();
        ensure!(
            lines.next() == Some(admin),
            "foreign record of buckets {}: it is not of this administrator",
            record.display()
        );
        return Ok((lines.map(str::to_owned).collect(), true));
    }
    // A hub from before the record: its accounts name every bucket.
    let conf = nats_conf(conf, &root.join("nats.conf"))?;
    let accounts = conf.get("accounts").context("missing accounts")?;
    let names = accounts.entries().iter().map(|(name, _)| name.to_string());
    Ok((names.collect(), false))
}

struct Plan {
    initializing: bool,
    /// What the store's messages occupy on the disk, in bytes.
    occupied: u64,
    given: Names,
    recorded: bool,
    adding: Names,
    retiring: Vec<Retirement>,
    revoking: Vec<Revocation>,
    keys: Keys,
    conf: String,
    files: Vec<(PathBuf, String)>,
    dirs: Vec<PathBuf>,
    config_changed: bool,
    /// What differs from the configuration in force. A running hub takes what only adds
    /// by a reload.
    change: Change,
    old: Option<String>,
    journal: Option<String>,
    /// The record of rights here, and the one that goes with `conf`.
    rights: Option<(Option<String>, String)>,
    /// The settings of the sweep here, and those that the profile puts in their place.
    sweep: Option<(Option<String>, String)>,
}

/// What an instance is bound to for good, in the order of its record. Another address,
/// place or user is another instance.
const BOUND: [&str; 8] = [
    "uid", "machine", "host", "home", "listen", "client", "local", "monitor",
];

/// Which of these a profile gives otherwise than the record of the instance.
fn others(record: &str, binding: &str) -> String {
    let words = |text: &str| -> Vec<String> {
        let line = text.lines().next().unwrap_or_default();
        let words = line.trim_start_matches("# hgl-v3 ").split(' ');
        words.map(str::to_owned).collect()
    };
    let (record, binding) = (words(record), words(binding));
    if record.len() != BOUND.len() {
        return String::new();
    }
    let pairs = BOUND.iter().zip(record.iter().zip(&binding));
    let named: Vec<_> = pairs
        .filter(|(_, (is, asked))| is != asked)
        .map(|(what, (is, asked))| format!("{what} is {is} here and {asked} in the profile"))
        .collect();
    format!(": {}", named.join(", "))
}

/// The administrator's connection to the hub that is installed here.
pub async fn admin(p: &Profile) -> Result<async_nats::jetstream::Context> {
    Ok(running(p).await?.1)
}

/// The same, with the generation that runs.
pub async fn running(p: &Profile) -> Result<(String, async_nats::jetstream::Context)> {
    let path = p.home.join(".local/share/hgl-v3/nats/admin.cred");
    let text = Managed::new(&p.home, p.uid)
        .read(&path)?
        .context("this user has no v3 hub")?;
    let admin = hub::credential(&text, "invalid admin key", &path)?;
    let keys = Keys {
        admin,
        users: vec![],
        apart: vec![],
    };
    keys.admin(&p.url()).await
}

/// The record of buckets of the hub that is installed here, for a snapshot.
pub fn buckets(home: &Path) -> Result<String> {
    let managed = Managed::new(home, unsafe { libc::geteuid() });
    let root = home.join(".local/share/hgl-v3/nats");
    let read = |name: &str| {
        managed
            .read(&root.join(name))?
            .context("this user has no v3 hub")
    };
    let at = root.join("admin.cred");
    let admin = hub::credential(&read("admin.cred")?, "invalid admin key", &at)?.public_key();
    let (held, _) = given(&managed, &root, &admin, &read("nats.conf")?)?;
    let layout = hub::contracts()?;
    // The accounts of a hub from before the record name more than buckets.
    let held = with_buckets(&layout).filter(|u| held.contains(*u));
    Ok(bucket_record(&admin, &held.cloned().collect()))
}

/// The generation of the configuration that is in force here ([`hub::text_generation`]).
pub fn text_generation(home: &Path) -> Result<String> {
    let managed = Managed::new(home, unsafe { libc::geteuid() });
    let conf = managed.read(&home.join(".local/share/hgl-v3/nats/nats.conf"))?;
    hub::text_generation(&conf.context("this user has no v3 hub")?)
}

/// The generation and the profile of the hub that is installed here, from its
/// own files.
pub fn profile(home: &Path) -> Result<(String, Profile)> {
    let uid = unsafe { libc::geteuid() };
    profile_with(home, uid, || {
        let account = Command::new("id").arg("-un").output()?;
        Ok(String::from_utf8(account.stdout)?.trim().into())
    })
}

fn profile_with(
    home: &Path,
    uid: u32,
    account: impl FnOnce() -> Result<String>,
) -> Result<(String, Profile)> {
    let managed = Managed::new(home, uid);
    let root = home.join(".local/share/hgl-v3/nats");
    let read = |name: &str| {
        managed
            .read(&root.join(name))
            .and_then(|t| t.context("missing"))
            .context("this user has no v3 hub")
    };
    let admin = read("admin.cred")?;
    let words: Vec<&str> = admin
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("# hgl-v3 "))
        .context("unknown v3 hub")?
        .split(' ')
        .collect();
    let [id, machine, host, at, listen, client, local, monitor] = words[..] else {
        anyhow::bail!("unknown v3 hub");
    };
    ensure!(
        Path::new(at) == home && id == uid.to_string(),
        "another user's hub"
    );
    let text = read("nats.conf")?;
    let conf = nats_conf(&text, &root.join("nats.conf"))?;
    let mib = |key: &str| -> Result<u32> {
        let bytes: u64 = conf
            .get("jetstream")
            .and_then(|j| j.get(key)?.as_str())
            .context("the v3 hub states no limits")?
            .parse()?;
        ensure!(bytes.is_multiple_of(1 << 20), "unknown v3 hub limits");
        Ok(u32::try_from(bytes >> 20)?)
    };
    let monitor: std::net::SocketAddrV4 = monitor.parse()?;
    let profile = Profile {
        machine: machine.into(),
        account: account()?,
        uid,
        home: home.into(),
        host: host.into(),
        listen: listen.parse()?,
        loopback: *monitor.ip(),
        client: client.parse()?,
        local: local.parse()?,
        monitor: monitor.port(),
        memory_mib: mib("max_memory_store")?,
        file_mib: mib("max_file_store")?,
        stream_consumers: match conf.get("jetstream").and_then(|j| j.get("limits")) {
            Some(limits) => limits
                .get("default_max_consumers")
                .and_then(crate::conf::Value::as_str)
                .context("unknown v3 hub limits")?
                .parse()?,
            // A hub of before hgl-ai#5403 states none and has the server's own default.
            None => crate::stream_consumers(),
        },
        reload_seconds: crate::reload_seconds(),
        reply_age_seconds: None,
        reload_check_ms: crate::reload_check_ms(),
        other_hosts: text
            .lines()
            .filter_map(|l| Some(l.split_once("  # bridge.")?.1.to_owned()))
            .filter(|h| h != host)
            .collect(),
        remove_hosts: vec![],
        deploy_agents: agents(&managed, &root, &text)?,
        remove_deploy_agents: vec![],
        sweep: Some(sweep::Settings::of(
            managed.read(&root.join(sweep::FILE))?.as_deref(),
        )?),
    };
    Ok((hub::checked_name(&text)?, profile))
}

impl Plan {
    fn build(p: &Profile, paths: &Paths, server: &Path, layout: &Layout) -> Result<Self> {
        Self::build_for(p, paths, server, layout, Mode::Apply)
    }

    /// With [`Mode::Rights`], a right that goes is a reload too ([`hub::next`]).
    fn build_for(
        p: &Profile,
        paths: &Paths,
        server: &Path,
        layout: &Layout,
        mode: Mode,
    ) -> Result<Self> {
        let takes = mode == Mode::Rights;
        // Only apply gives a hub the sweep. Its lack keeps no right back, nor the end of a
        // removal that an installer from before it began.
        let without_sweep = matches!(mode, Mode::Rights | Mode::RecoverRemoval);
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
            let m = look(root)?;
            let found = Found::new(&m).mode(0o700);
            found.accept("nonprivate hub root", root)?;
            ensure!(
                text.starts_with(&binding),
                "profile does not own this instance{}",
                others(text, &binding)
            );
            let key = hub::credential(text, "invalid admin key", &marker)?;
            ensure!(
                key.identity == "admin" && *text == format!("{binding}{}", key.render()),
                "invalid admin credential {}: it is not as this installer wrote it",
                marker.display()
            );
            key
        } else {
            let empty = fs::read_dir(root)?.next().is_none();
            ensure!(
                !empty || !present(&paths.unit(HUB))?,
                "{} is empty, and this login has a hub's service. If the folder is a filesystem \
                 of its own, mount it first",
                root.display()
            );
            // The first key is staged beside the folder, so that a torn write leaves it empty.
            // No file moves from one filesystem to another in one step.
            let base = root.parent().unwrap();
            ensure!(
                managed.dir(root)?.metadata()?.dev() == managed.dir(base)?.metadata()?.dev(),
                "{} is a filesystem of its own, and a new hub cannot begin there. Unmount it, run \
                 install apply, and move the hub's folder there then, as the README says",
                root.display()
            );
            ensure!(empty, "refusing existing data");
            let admin = Credential::generate("admin")?;
            files.push((marker, binding + &admin.render()));
            admin
        };
        let old = managed.read(&root.join("nats.conf"))?;
        let journal = managed.read(&root.join("generation"))?;
        // #2685 predates this marker. Treat every prior installation as
        // established unless it still has our first-provision intent.
        let marker = root.join("initializing");
        let initializing = if let Some(value) = managed.read(&marker)? {
            ensure!(value == admin.public_key(), "foreign initialization marker");
            true
        } else if old.is_none() {
            ensure!(journal.is_none(), "lost installation configuration");
            let issued = root.join("credentials");
            if present(&issued)? {
                managed.dir(&issued)?;
                ensure!(
                    fs::read_dir(&issued)?.next().is_none(),
                    "lost installation configuration"
                );
            }
            files.push((marker, admin.public_key()));
            true
        } else {
            false
        };
        let (mut held, mut recorded, mut new) = <(Names, bool, Names)>::default();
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
            if !initializing {
                (held, recorded) = given(managed, root, &admin.public_key(), conf)?;
                new = with_buckets(layout)
                    .filter(|u| !held.contains(*u))
                    .cloned()
                    .collect();
            }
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
                let m = look(dir)?;
                let mode = m.mode() & 0o7777;
                let open = format!("its mode {mode:04o} gives others access");
                let found = Found::new(&m).also(mode & 0o077 == 0, open);
                found.accept("private directory required:", dir)?;
            } else {
                ensure!(old.is_none(), "missing credential directory or store");
            }
        }
        let mut occupied = 0;
        if present(&store)? {
            if old.is_none() {
                ensure!(fs::read_dir(&store)?.next().is_none(), "unmanaged store");
            }
            occupied = managed.check_store(root)?;
            if !initializing {
                crate::forge::check_established(&store, layout, &new)?;
            }
        }
        if regular(&root.join("nats.pid"), p.uid)? {
            ensure!(old.is_some(), "unknown PID file");
        }
        // Journal intent before the config rename. An interrupted revocation
        // cannot be forgotten by running with a profile that omits the host.
        let mut retiring = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if let Some(h) = entry
                .file_name()
                .to_string_lossy()
                .strip_prefix("retiring-")
            {
                ensure!(
                    p.remove_hosts.iter().any(|v| v == h),
                    "complete pending host removal first"
                );
            }
            if let Some(h) = entry.file_name().to_string_lossy().strip_prefix(REVOKING) {
                ensure!(
                    p.remove_deploy_agents.iter().any(|v| v == h),
                    "complete the pending removal of the deploy agent of {h} first: name it in remove_deploy_agents"
                );
            }
        }
        for h in &p.remove_hosts {
            let path = root.join(format!("retiring-{h}"));
            let active = old.as_deref().filter(|conf| {
                conf.lines()
                    .any(|l| l.ends_with(&format!("  # bridge.{h}")))
            });
            let intent = if let Some(found) = managed.read(&path)? {
                let intent: Retirement = parsed(&found, "invalid removal record", &path)?;
                ensure!(
                    intent.host == *h && intent.issuer == admin.public_key(),
                    "foreign removal intent {}: it is for another host or of another administrator",
                    path.display()
                );
                intent
            } else if active.is_some() {
                let mut intent = Retirement {
                    issuer: admin.public_key(),
                    host: h.clone(),
                    keys: Default::default(),
                };
                for unit in ["bridge", "builder", "tester"] {
                    let id = format!("{unit}.{h}");
                    if let Some(key) = intent.read_key(paths, &id)? {
                        intent.keys.insert(id, key);
                    }
                }
                files.push((path, toml::to_string(&intent)?));
                intent
            } else {
                continue;
            };
            intent.validate(paths, active)?;
            retiring.push(intent);
        }
        let (mut users, mut apart) = (Vec::new(), Vec::new());
        let mut revoking = Vec::new();
        for h in &p.remove_deploy_agents {
            if let Some((intent, new)) = Revocation::begin(paths, &admin.public_key(), h)? {
                if new {
                    files.push((Revocation::record(root, h), toml::to_string(&intent)?));
                }
                revoking.push(intent);
            }
        }
        let mut principals = hub::principals(layout, &p.hosts())?;
        principals.extend(hub::remote_agents(layout, &p.deploy_agents)?);
        if let Some(old) = &old {
            for h in agents(managed, root, old)? {
                ensure!(
                    p.deploy_agents.contains(&h) || p.remove_deploy_agents.contains(&h),
                    "the deploy agent of {h} has a key. Keep it in deploy_agents, or end it by remove_deploy_agents"
                );
            }
            for identity in old
                .lines()
                .filter_map(|l| l.split_once("  # ").map(|(_, id)| id))
            {
                if let Some((unit, host)) = identity.split_once('.')
                    && matches!(unit, "builder" | "tester" | "bridge")
                {
                    ensure!(
                        p.hosts().iter().chain(&p.remove_hosts).any(|h| h == host),
                        "omitted host requires explicit removal"
                    );
                }
            }
        }
        for (principal, id) in principals {
            if present(&creds)?
                && let Some(key) = hub::apart(&crate::root_of(&p.home), &p.home, &principal)?
            {
                apart.push((id, key));
                continue;
            }
            let origin = format!("# issued by {} for {principal}\n", admin.public_key());
            let file = creds.join(format!("{principal}.cred"));
            // Its identity has other keys, so the lines of that say nothing of this one.
            let remote = principal.starts_with(&hub::agent_on(""));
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
                let key = hub::credential(&text, "invalid identity file", &file)?;
                ensure!(
                    key.identity == id && text == format!("{origin}{}", key.render()),
                    "foreign identity file {}: it is not as this administrator issued it",
                    file.display()
                );
                if !prior.is_empty() && !remote {
                    ensure!(
                        prior.iter().any(|line|line.contains(&format!(r#"nkey: "{}","#, key.public_key()))),
                        "identity key mismatch"
                    );
                }
                key
            } else {
                // Root took it away again (hgl-ai#4193). Such a key asks nothing.
                let back = hub::APART.contains(&&*principal);
                ensure!(
                    prior.is_empty() || back || remote,
                    "missing issued key, restore it"
                );
                if !prior.is_empty() && back {
                    report!(
                        "{principal} has no key here, and root keeps none for this hub: it gets \
                         a new one of this login. The earlier key ends"
                    );
                }
                let c = Credential::generate(&id)?;
                files.push((file, format!("{origin}{}", c.render())));
                c
            };
            users.push(c);
        }
        if present(&creds)? {
            apart.extend(hub::never_here(layout, &crate::root_of(&p.home), &p.home)?);
        }
        let keys = Keys {
            admin,
            users,
            apart,
        };
        let ended: Vec<_> = revoking.iter().map(|intent| intent.key.clone()).collect();
        if let Some(old) = &old {
            let users = keys.users.iter().map(Credential::public_key);
            let known: Names = users.chain(ended.iter().cloned()).collect();
            let lost = |(id, key): &(&str, &str)| *id == hub::DEPLOY && !known.contains(*key);
            ensure!(
                !hub::keys(old).iter().any(lost),
                "missing issued key of a deploy agent, restore it"
            );
        }
        let conf = keys.render(layout, p, root)?;
        let (conf, change) = match &old {
            Some(old) => {
                // The last of several names is of a file that no server has read, unless
                // it is still the one in force.
                let names: Vec<_> = journal.iter().flat_map(|names| names.lines()).collect();
                let earlier = names.split_last().map(|(_, earlier)| earlier);
                let next = hub::next(old, &conf, earlier.unwrap_or_default(), takes, &ended)?;
                (next.conf, next.change)
            }
            None => (conf, Change::default()),
        };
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
                let m = look(&path)?;
                let found = Found::new(&m).mode(0o700);
                found.accept("nonprivate application directory", &path)?;
            } else {
                dirs.push(path);
            }
        }
        let settings = base.join("bridge/host.toml");
        let bridge = stub(base, &p.host);
        if present(settings.parent().unwrap())?
            && let Some(text) = managed.read(&settings)?
        {
            ensure!(
                existing.is_some() && bootstrap_settings(&text, &settings, &bridge)?,
                "bridge settings collision"
            );
            crate::client::verify_host(managed, base, &p.home, Some(&text))?;
        } else {
            ensure!(
                managed.read(&base.join(".host-generation"))?.is_none(),
                "missing adopted host file"
            );
            files.push((settings, bridge));
        }
        check_worker_layout(paths, layout, &p.host)?;
        let wants = paths.units.join("default.target.wants");
        if present(&wants)? {
            managed.destination(&wants)?;
        }
        for role in services() {
            if without_sweep && role == sweep::ROLE {
                continue;
            }
            let unit = paths.unit(role);
            let file = unit.file_name().unwrap();
            let link = wants.join(file);
            if present(&link)? {
                // What systemd makes for an enabled service (#3864).
                let target = fs::read_link(&link)?;
                ensure!(
                    existing.is_some() && (target == unit || target == Path::new("..").join(file)),
                    "enable link collision"
                );
            }
            let wanted = service(role, server, p.monitor_addr());
            let log = paths.logs.join(format!("{role}.log"));
            if regular(&log, p.uid)? {
                ensure!(existing.is_some(), "log collision");
            }
            crate::weight::drop_ins(managed, &unit)?;
            if let Some(text) = managed.read(&unit)? {
                ensure!(existing.is_some() && text == wanted, "unit collision");
            } else {
                files.push((unit, wanted));
            }
        }
        let old_sweep = managed.read(&root.join(sweep::FILE))?;
        let sweep = match &p.sweep {
            Some(wanted)
                if !without_sweep && *wanted != sweep::Settings::of(old_sweep.as_deref())? =>
            {
                Some((old_sweep, toml::to_string(wanted)?))
            }
            _ => None,
        };
        Ok(Self {
            initializing,
            occupied,
            given: held,
            recorded,
            adding: new,
            retiring,
            revoking,
            keys,
            conf,
            files,
            dirs,
            config_changed,
            change,
            old,
            journal,
            rights: None,
            sweep,
        })
    }

    fn rights_changed(&self) -> bool {
        let rights = self.rights.as_ref();
        rights.is_some_and(|(old, new)| old.as_ref() != Some(new))
    }

    /// Refuse, before anything is written, what `install rights` leaves to a person.
    fn check_only_rights(&self, running: Option<&str>, name: &str) -> Result<()> {
        // A key that root keeps joins or changes with no file of its own here.
        let old = self.old.as_deref().map(hub::keys);
        let running = running.context("the hub does not run, so it takes no rights")?;
        ensure!(
            !self.initializing
                && self.files.is_empty()
                && self.dirs.is_empty()
                && self.adding.is_empty()
                && self.retiring.is_empty()
                && self.revoking.is_empty()
                && self.change.settings.is_empty()
                && !self.change.any_setting
                && !self.change.ends
                && old == Some(hub::keys(&self.conf)),
            "more than rights would change on the hub, and that is a person's step: run install \
             apply first"
        );
        ensure!(
            running == name,
            "an earlier change still waits for a restart of the hub: run install apply"
        );
        Ok(())
    }

    /// Whether the server that runs as `running` still has to read its
    /// configuration again. A server of this name was started with the file, or
    /// with one that had less, which the journal shows ([`unread`]).
    fn reloads(&self, running: Option<&str>, name: &str) -> bool {
        let unread = || unread(self.journal.as_deref().unwrap_or_default(), name);
        running == Some(name) && (self.config_changed || unread())
    }

    /// What the services that run have to stop for, by name. `running` is the hub's name
    /// and `name` that of the file: what only adds needs a reload at most.
    fn needs_a_stop(&self, paths: &Paths, running: Option<&str>, name: &str) -> Vec<String> {
        let mut why = self.change.reasons();
        match running {
            None => why.push("the hub does not run".into()),
            Some(running) if running != name && self.change.only_adds() => {
                why.push("an earlier change still waits for a restart of the hub".into())
            }
            Some(_) => {}
        }
        let hosts = self.retiring.iter().map(|intent| &intent.host);
        why.extend(hosts.map(|host| format!("the host {host} is removed")));
        let creds = paths.root.join("credentials");
        let joins = |path: &Path| {
            let revokes = self.revoking.iter();
            path.parent() == Some(&creds)
                || revokes
                    .map(|intent| Revocation::record(&paths.root, &intent.host))
                    .any(|record| *path == record)
                || services().any(|role| *path == paths.unit(role))
        };
        let files = self.files.iter().map(|(path, _)| path);
        let missing = files.filter(|path| !joins(path)).chain(&self.dirs);
        why.extend(missing.map(|path| format!("{} is not there", path.display())));
        why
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
        // Before the new configuration names more accounts.
        if !self.initializing && !self.recorded {
            let record = bucket_record(&self.keys.admin.public_key(), &self.given);
            managed.write(&root.join(BUCKETS), &record, None)?;
        }
        // Before the configuration, so that a right in that is never unknown here.
        if self.rights_changed()
            && let Some((old, new)) = &self.rights
        {
            managed.write(&root.join(rights::FILE), new, old.as_deref())?;
        }
        if let Some((old, new)) = &self.sweep {
            managed.write(&root.join(sweep::FILE), new, old.as_deref())?;
        }
        if self.config_changed {
            let intent = self.intent(running)?;
            managed.write(&root.join("generation"), &intent, self.journal.as_deref())?;
            managed.write(&root.join("nats.conf"), &self.conf, self.old.as_deref())?;
        }
        Ok(())
    }
}

/// Whether the server `name` may not have read the file of its name. The journal names it
/// twice from before the file changes until the server has read it and shown that it knows
/// every key. A later change to another name that is cut off takes the place of that record.
/// The file then still has this name, and the journal no longer ends with it: what the server
/// has read is not known, so it reads the file again (hgl-ai#4646).
fn unread(journal: &str, name: &str) -> bool {
    let mut names = journal.lines().rev();
    names.next() != Some(name) || names.any(|n| n == name)
}

pub fn per_host_workers(layout: &Layout) -> bool {
    crate::requests::WORKERS
        .iter()
        .all(|unit| layout.units.iter().any(|u| u.unit == *unit && u.per_host))
}

// A fixture exercises the complete transition with real ephemeral NATS servers.
pub trait Manager {
    fn server(&self) -> &Path;
    fn inspect(&self, paths: &Paths, installed: bool) -> Result<Option<u32>>;
    fn control(&self, args: &[&str]) -> Result<String>;
    fn url(&self) -> String;
    /// Applications that run or are enabled, from the last `inspect`.
    fn busy(&self) -> Vec<String>;
    fn capacity(&self, paths: &Paths, used_memory: u64, used_disk: u64) -> Result<()>;
    fn health(&self, paths: &Paths) -> Result<()>;
    /// Whether the live hub already runs with `p`'s JetStream limits and store path.
    fn live_limits_match(&self, p: &Profile, paths: &Paths) -> Result<bool>;
    /// When the running hub last read its configuration.
    fn loaded(&self) -> Result<String>;
}

async fn check_removals(plan: &Plan, js: &async_nats::jetstream::Context) -> Result<()> {
    if !plan.retiring.is_empty() {
        let req = js.get_stream("REQ").await?;
        for intent in &plan.retiring {
            crate::requests::check_removal(&req, &intent.host).await?;
        }
    }
    Ok(())
}

pub async fn run(p: &Profile, host: &impl Manager, mode: Mode) -> Result<()> {
    run_with(p, host, mode, hub::contracts()?).await
}

/// Give the units of the hub that runs here the rights of the versions in use, without a
/// restart. What it returns was left out.
pub async fn give_rights(
    p: &Profile,
    host: &impl Manager,
    request: rights::Request,
) -> Result<Vec<Left>> {
    let contracts = hub::contracts()?;
    let paths = Paths::open(p)?;
    let lock = lock(&paths)?;
    let (old, mut record) = match Record::read(&paths.managed, &paths.root)? {
        Some((text, record)) => (Some(text), record),
        None => {
            // Only of a hub with the rights of this installer is it known what it gives.
            let now = Plan::build(p, &paths, host.server(), &contracts)?;
            ensure!(
                now.old.is_some() && !now.config_changed,
                "the hub has other rights than this installer: run install apply first"
            );
            let issuer = now.keys.admin.public_key();
            (None, Record::new(issuer, &contracts))
        }
    };
    let left = record.give(request)?;
    for line in rights::lines(&left) {
        report!("left out for {line}");
    }
    let (layout, rights) = (record.layout(), Some((old, record)));
    carry_out(p, host, Mode::Rights, layout, (&paths, lock), rights).await?;
    Ok(left)
}

async fn run_with(p: &Profile, host: &impl Manager, mode: Mode, layout: Layout) -> Result<()> {
    let paths = Paths::open(p)?;
    let lock = lock(&paths)?;
    let Some((old, mut record)) = Record::read(&paths.managed, &paths.root)? else {
        return carry_out(p, host, mode, layout, (&paths, lock), None).await;
    };
    let layout = if matches!(mode, Mode::Prepare | Mode::Apply) {
        for line in rights::lines(&record.apply(&layout)?) {
            report!("not given by install rights for {line}");
        }
        record.layout()
    } else {
        // What only apply gives is no drift of the hub.
        record.expected(&layout)
    };
    let rights = Some((Some(old), record));
    carry_out(p, host, mode, layout, (&paths, lock), rights).await
}

fn lock(paths: &Paths) -> Result<crate::files::DirectoryLock> {
    let root = paths.managed.dir(&paths.root)?;
    crate::files::DirectoryLock::after_shared(root).context("another installer owns the hub")
}

/// `rights` is the record of rights that `layout` comes from, after the text of the one here.
async fn carry_out(
    p: &Profile,
    host: &impl Manager,
    mode: Mode,
    layout: Layout,
    (paths, lock): (&Paths, crate::files::DirectoryLock),
    rights: Option<(Option<String>, Record)>,
) -> Result<()> {
    let mut plan = Plan::build_for(p, paths, host.server(), &layout, mode)?;
    if let Some((old, record)) = rights {
        record.check_issuer(&plan.keys.admin.public_key())?;
        plan.rights = Some((old, record.text()?));
    }
    let pid = host.inspect(paths, false)?;
    let name = hub::checked_name(&plan.conf)?;
    // What the store uses counts toward its ceiling: by the hub's own authenticated
    // figure, or while it is stopped by what its messages occupy on the disk.
    let (before, memory, storage) = if pid.is_some() {
        let (running, js) = plan.keys.admin(&host.url()).await?;
        plan.accepts(&running)?;
        if !plan.initializing {
            let keep = hub::ReplyAge::Keep;
            let now = hub::provision(&js, &layout, Missing::Allow(&plan.adding), keep).await?;
            if let Some(age) = p.reply_age()
                && age != now
            {
                report!(
                    "the hub keeps a reply {} s now, apply sets {} s without a restart (reply_age_seconds)",
                    now.as_secs(),
                    age.as_secs()
                );
            }
        }
        if running != name {
            check_removals(&plan, &js).await?;
        }
        let usage = js.query_account().await?;
        (Some(running), usage.memory, usage.storage)
    } else {
        ensure!(
            plan.retiring.is_empty() || !plan.config_changed,
            "start the existing hub to check deliveries before removing a host"
        );
        (None, 0, plan.occupied)
    };
    let reload = plan.reloads(before.as_deref(), &name);
    let current = before.as_ref() == Some(&name) && !reload;
    if matches!(mode, Mode::Prepare | Mode::Apply) {
        host.capacity(paths, memory, storage)?;
    }
    report!(
        "preflight passed, {} new directories, {} new files, config change {}, activation needed {}",
        plan.dirs.len(),
        plan.files.len(),
        plan.config_changed,
        !current
    );
    for unit in &plan.adding {
        report!(
            "new identity {unit}: gets its own key and an empty bucket, existing keys and data stay"
        );
    }
    if plan.sweep.is_some() {
        report!("the sweep of deletion markers gets other settings, from its next bucket on");
    }
    for intent in &plan.revoking {
        report!(
            "the deploy agent of {} loses its key, every other key stays",
            intent.host
        );
    }
    let busy = host.busy();
    if mode == Mode::Rights {
        plan.check_only_rights(before.as_deref(), &name)?;
        ensure!(
            host.control(&["is-enabled", SERVICE])
                .is_ok_and(|s| s == "enabled"),
            "the hub's service is not enabled, and that is a person's step: run install apply first"
        );
        ensure!(
            host.live_limits_match(p, paths)?,
            "the running hub has other limits than the installed configuration: run install apply \
             first"
        );
        for lost in &plan.change.lost {
            report!("no version in use has it any more: {lost}");
        }
    } else if busy.is_empty() {
        report!(
            "applications stopped (including bridge, builder and tester), pending configuration"
        );
    } else {
        ensure!(
            matches!(mode, Mode::Prepare | Mode::Apply | Mode::Verify),
            "stop and disable these v3 services first: {}",
            busy.join(", ")
        );
        let unchanged = plan.files.is_empty()
            && plan.dirs.is_empty()
            && !plan.config_changed
            && current
            && plan.sweep.is_none()
            && plan.adding.is_empty();
        let why = plan.needs_a_stop(paths, before.as_deref(), &name);
        ensure!(
            why.is_empty(),
            "the hub's settings must change while these v3 services run or are enabled: {}. Stop and disable them first, since {}",
            busy.join(", "),
            why.join(". Also ")
        );
        ensure!(
            unchanged || mode != Mode::Verify,
            "the hub has yet to take all of this profile: run install apply. No v3 service has to stop for it"
        );
        report!("applications left as they are: {}", busy.join(", "));
    }
    if reload {
        report!(
            "the hub takes this change by a reload, without a restart. Apply waits up to {} s for it (reload_seconds) and asks every {} ms (reload_check_ms)",
            p.reload_seconds,
            p.reload_check_ms
        );
    }
    report!("#2479 pending: all units can read all events, notes and identified buckets");
    match mode {
        Mode::Prepare => return Ok(()),
        Mode::Apply | Mode::Rights
            if plan.files.is_empty()
                && plan.dirs.is_empty()
                && !plan.config_changed
                && !plan.rights_changed()
                && plan.sweep.is_none()
                && current
                && host
                    .control(&["is-enabled", SERVICE])
                    .is_ok_and(|s| s == "enabled") => {}
        Mode::Apply | Mode::Rights => {
            plan.install(paths, host.server(), before.as_deref())?;
            if mode == Mode::Apply {
                host.control(&["daemon-reload"])?;
            }
            ensure!(
                host.inspect(paths, true)? == pid,
                "service changed during apply"
            );
            if mode == Mode::Apply {
                host.control(&["enable", SERVICE])?;
            }
            if !current {
                if let Some(before) = &before {
                    let (running, js) = plan.keys.admin(&host.url()).await?;
                    check_removals(&plan, &js).await?;
                    ensure!(&running == before, "running generation changed");
                }
                ensure!(
                    host.inspect(paths, true)? == pid,
                    "service changed before activation"
                );
                if reload {
                    // NATS 2.15.3 serves an account that a reload brings only from the next
                    // reload on: until then its requests to the hub reach nobody. A run that
                    // goes on after another cannot see which are new, so it is always twice.
                    for _ in 0..2 {
                        let before = host.loaded()?;
                        host.control(&["kill", "--signal=HUP", SERVICE])?;
                        let read = || Ok(host.loaded()? != before);
                        let (seconds, ms) = (p.reload_seconds, p.reload_check_ms);
                        plan.keys.known(&host.url(), seconds, ms, read).await?;
                    }
                } else {
                    host.control(&[if pid.is_some() { "restart" } else { "start" }, SERVICE])?;
                }
            }
        }
        // Recovery can only finish cleanup on a matching running
        // generation. It cannot write a new configuration or revoke access.
        Mode::Verify | Mode::Switch | Mode::RecoverRemoval => {
            ensure!(
                plan.dirs.is_empty()
                    && plan.files.is_empty()
                    && !plan.config_changed
                    && current
                    && !plan.initializing
                    && plan.sweep.is_none()
                    && plan.adding.is_empty(),
                "service drift"
            );
            if mode == Mode::RecoverRemoval {
                ensure!(!plan.retiring.is_empty(), "no matching pending removal");
            } else {
                ensure!(plan.retiring.is_empty(), "pending host removal");
                ensure!(
                    plan.revoking.is_empty(),
                    "pending removal of a deploy agent: run install apply"
                );
            }
        }
    }
    ensure!(
        host.control(&["is-enabled", SERVICE])? == "enabled"
            && host.inspect(paths, true)?.is_some(),
        "hub inactive"
    );
    host.health(paths)?;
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
        ensure!(
            matches!(mode, Mode::Apply | Mode::Rights | Mode::RecoverRemoval),
            "pending activation"
        );
        let expected = if plan.config_changed {
            plan.intent(before.as_deref())?
        } else {
            plan.journal.context("missing generation")?
        };
        ensure!(recorded == expected, "generation changed during activation");
        paths.managed.write(&journal, &name, Some(&recorded))?;
    }
    paths.managed.check_store(&paths.root)?;
    let missing = match mode {
        Mode::Apply if plan.initializing => Missing::Create,
        Mode::Apply => Missing::Add(&plan.adding),
        _ => Missing::Refuse,
    };
    let age = match (mode, p.reply_age()) {
        (Mode::Apply, Some(age)) => hub::ReplyAge::Set(age),
        (Mode::Apply, None) if plan.initializing => hub::ReplyAge::Set(hub::REPLY_AGE),
        (Mode::Verify, Some(age)) => hub::ReplyAge::Is(age),
        _ => hub::ReplyAge::Keep,
    };
    let age = hub::provision(&js, &layout, missing, age).await?;
    report!(
        "the hub keeps a reply {} s (reply_age_seconds)",
        age.as_secs()
    );
    if mode == Mode::Apply {
        crate::forge::check_established(&paths.root.join("store"), &layout, &Default::default())?;
        let mut names = plan.given.clone();
        names.extend(with_buckets(&layout).cloned());
        let record = bucket_record(&plan.keys.admin.public_key(), &names);
        let path = paths.root.join(BUCKETS);
        let old = paths.managed.read(&path)?;
        if old.as_ref() != Some(&record) {
            paths.managed.write(&path, &record, old.as_deref())?;
        }
    }
    if plan.initializing {
        paths
            .managed
            .remove_temp(&paths.root.join("initializing"))?;
        lock.sync_all()?;
    }
    plan.keys.access(&host.url(), &layout).await?;
    if mode == Mode::Apply {
        for intent in &plan.revoking {
            let record = Revocation::record(&paths.root, &intent.host);
            ensure!(
                paths.managed.read(&record)? == Some(toml::to_string(intent)?),
                "changed revocation record"
            );
            // The key goes only once the hub refuses it, so an interruption can be retried.
            if let Some(key) = Revocation::issued(paths, &intent.issuer, &intent.host)? {
                ensure!(key.public_key() == intent.key, "changed deploy agent key");
                hub::refused(&host.url(), &key).await?;
                let file = Revocation::file(&paths.root, &intent.host);
                paths.managed.remove_temp(&file)?;
                paths.managed.dir(file.parent().unwrap())?.sync_all()?;
            }
            paths.managed.remove_temp(&record)?;
            lock.sync_all()?;
            report!(
                "the hub refuses the key of the deploy agent of {}",
                intent.host
            );
        }
    }
    let req = js.get_stream("REQ").await?;
    if matches!(mode, Mode::Apply | Mode::RecoverRemoval) {
        for intent in &plan.retiring {
            let removed = &intent.host;
            let record = paths.root.join(format!("retiring-{removed}"));
            ensure!(
                paths.managed.read(&record)? == Some(toml::to_string(intent)?),
                "changed removal record"
            );
            intent.validate(paths, None)?;
            // Revoke first, including any running generation. Keep the key
            // until the purge succeeds so interruption can be retried.
            let n = crate::requests::forget(&req, removed, mode == Mode::RecoverRemoval).await?;
            report!("removed {n} addressed requests for {removed}");
            for (id, key) in &intent.keys {
                if let Some(found) = intent.read_key(paths, id)? {
                    ensure!(&found == key, "changed retiring key");
                    paths
                        .managed
                        .remove_temp(&paths.root.join(format!("credentials/{id}.cred")))?;
                }
            }
            paths
                .managed
                .dir(&paths.root.join("credentials"))?
                .sync_all()?;
            paths
                .managed
                .remove_temp(&paths.root.join(format!("retiring-{removed}")))?;
            lock.sync_all()?;
        }
    }
    if mode == Mode::Apply {
        // Its program can still be missing, so nothing waits for it. It waits for our lock.
        host.control(&["enable", sweep::SERVICE])?;
        host.control(&["start", "--no-block", sweep::SERVICE])?;
    }
    if mode == Mode::Switch {
        ensure!(
            per_host_workers(&layout),
            "singleton contracts still installed"
        );
        // The readers that go belong to these keys.
        for unit in crate::requests::WORKERS {
            let path = paths.root.join(format!("credentials/{unit}.cred"));
            if let Some(text) = paths.managed.read(&path)? {
                let key = hub::credential(&text, "invalid identity file", &path)?;
                hub::refused(&host.url(), &key).await?;
                report!("the hub refuses the key of the fleet's one {unit}");
            }
        }
        crate::requests::retire(&js, &req).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sweep_ends_with_the_hub_and_starts_again_after_any_end() {
        let text = service(
            sweep::ROLE,
            Path::new("/unused"),
            "127.0.0.1:1".parse().unwrap(),
        );
        for line in [
            "After=hgl-v3-nats.service",
            "PartOf=hgl-v3-nats.service",
            "TimeoutStopSec=600",
            "ExecStart=%h/.local/share/hgl-v3/bin/install install sweep",
            "Restart=always",
            "RestartSec=60",
            "WantedBy=default.target hgl-v3-nats.service",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}: {text}");
        }
        assert_eq!(text.matches("Restart=").count(), 1);
    }

    #[test]
    fn a_refused_folder_or_file_is_named_with_what_is_wrong() {
        use crate::refusal::tests::{chmod, file, place, why};
        let (_dir, root, uid) = place();
        owned_dir(&root, uid).unwrap();
        chmod(&root, 0o770);
        assert_eq!(
            why(owned_dir(&root, uid + 1)),
            format!(
                "unsafe directory {}: UID {uid} owns it, not {}, and its mode 0770 lets others \
                 write it",
                root.display(),
                uid + 1
            )
        );
        let path = root.join("file");
        let gone = why(owned_dir(&path, uid));
        assert!(
            gone.starts_with(&format!("required directory missing: {}: ", path.display()))
                && gone.contains("os error 2"),
            "{gone}"
        );
        // The command prints the cause too.
        let e = owned_dir(&path, uid).unwrap_err();
        assert_eq!(crate::failure(&e, false), format!("Error: {gone}"));
        assert!(crate::failure(&e, true).contains("os error 2"));
        assert!(!regular(&path, uid).unwrap());
        file(&path, "", 0o644);
        assert_eq!(
            why(regular(&path, uid)),
            format!(
                "unsafe managed file {}: its mode is 0644, not 0600",
                path.display()
            )
        );
        let said = why(regular(&path.join("below"), uid));
        assert!(
            said.contains("below: ") && said.contains("os error 20"),
            "{said}"
        );
    }

    #[test]
    fn settings_that_cannot_be_read_say_why_without_their_text() {
        use crate::refusal::tests::{place, why};
        let path = Path::new("/f/host.toml");
        let text = "[bridge]\nkey = s3cret\n";
        let said = why(bootstrap_settings(text, path, "[bridge]\n"));
        let start = "invalid bridge settings /f/host.toml: ";
        assert!(
            said.starts_with(start) && said.len() > start.len(),
            "{said}"
        );
        assert!(!said.contains("s3cret"), "{said}");
        let (_dir, root, uid) = place();
        let managed = Managed::new(&root, uid);
        let said = why(given(&managed, &root, "admin", "accounts {\n"));
        assert!(
            said.starts_with(&format!(
                "invalid NATS configuration {}: line ",
                root.join("nats.conf").display()
            )) && said.contains("not closed"),
            "{said}"
        );
    }

    fn profile_of(home: &Path, uid: u32) -> Profile {
        Profile {
            machine: "box".into(),
            account: "svc".into(),
            uid,
            home: home.into(),
            host: "one".into(),
            listen: std::net::Ipv4Addr::new(10, 0, 0, 7),
            loopback: std::net::Ipv4Addr::LOCALHOST,
            client: 4322,
            local: 4323,
            monitor: 8323,
            memory_mib: 128,
            file_mib: 256,
            stream_consumers: 25_000,
            reload_seconds: crate::reload_seconds(),
            reply_age_seconds: None,
            reload_check_ms: crate::reload_check_ms(),
            other_hosts: vec![],
            remove_hosts: vec![],
            deploy_agents: vec![],
            remove_deploy_agents: vec![],
            sweep: Some(Default::default()),
        }
    }

    fn binding(p: &Profile) -> String {
        format!(
            "# hgl-v3 {} {} {} {} {} {} {} {}\n",
            p.uid,
            p.machine,
            p.host,
            p.home.display(),
            p.listen,
            p.client,
            p.local,
            p.monitor_addr()
        )
    }

    /// Each file and folder that a plan reads is refused by its path, and what the file holds
    /// stays out.
    #[test]
    fn a_plan_names_each_file_and_folder_that_it_refuses() {
        use crate::refusal::tests::{chmod, file, place, why};
        use std::os::unix::fs::DirBuilderExt;
        let (_dir, home, uid) = place();
        let folder = |path: &Path| {
            let made = fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(path);
            made.unwrap();
        };
        for dir in [
            ".local/share/hgl-v3/nats",
            ".config/systemd/user",
            ".local/state/hgl-v3/logs",
            "work",
        ] {
            folder(&home.join(dir));
        }
        let mut p = profile_of(&home, uid);
        let paths = Paths::open(&p).unwrap();
        let (root, base) = (paths.root.clone(), paths.root.parent().unwrap().to_owned());
        let layout = hub::contracts().unwrap();
        let build = |p: &Profile| why(Plan::build(p, &paths, Path::new("/server"), &layout));
        // With the cause, and without a line of the file.
        let malformed = |said: String, what: &str, path: &Path| {
            let start = format!("{what} {}: ", path.display());
            let cause = said
                .strip_prefix(&start)
                .unwrap_or_else(|| panic!("{said}"));
            assert!(!cause.is_empty() && !said.contains("s3cret"), "{said}");
        };
        let foreign = |said: String, what: &str, path: &Path| {
            assert_eq!(
                said,
                format!(
                    "foreign {what} {}: {}",
                    path.display(),
                    match what {
                        "record of buckets" => "it is not of this administrator",
                        "removal intent" | "revocation record" => {
                            "it is for another host or of another administrator"
                        }
                        _ => "it is not as this administrator issued it",
                    }
                )
            );
        };
        let open = |what: &str, path: &Path, wrong: &str| {
            chmod(path, 0o750);
            assert_eq!(build(&p), format!("{what} {}: {wrong}", path.display()));
            chmod(path, 0o700);
        };
        Plan::build(&p, &paths, Path::new("/server"), &layout).unwrap();

        let marker = root.join("admin.cred");
        file(&marker, &format!("{}seed = s3cret\n", binding(&p)), 0o600);
        malformed(build(&p), "invalid admin key", &marker);
        let admin = Credential::generate("admin").unwrap();
        file(&marker, &(binding(&p) + &admin.render() + "\n"), 0o600);
        assert!(build(&p).starts_with(&format!("invalid admin credential {}", marker.display())));
        file(&marker, &(binding(&p) + &admin.render()), 0o600);
        file(&root.join("initializing"), &admin.public_key(), 0o600);
        open("nonprivate hub root", &root, "its mode is 0750, not 0700");
        let (creds, store, bin) = (
            root.join("credentials"),
            root.join("store"),
            base.join("bin"),
        );
        for dir in [&creds, &store, &bin] {
            folder(dir);
        }
        for dir in [&creds, &store] {
            open(
                "private directory required:",
                dir,
                "its mode 0750 gives others access",
            );
        }
        open(
            "nonprivate application directory",
            &bin,
            "its mode is 0750, not 0700",
        );

        let key = creds.join("bridge.one.cred");
        file(&key, "seed = s3cret\n", 0o600);
        malformed(build(&p), "invalid identity file", &key);
        let other = Credential::generate("tester").unwrap();
        file(&key, &other.render(), 0o600);
        foreign(build(&p), "identity file", &key);
        fs::remove_file(&key).unwrap();

        p.remove_hosts = vec!["two".into()];
        let record = root.join("retiring-two");
        file(&record, "issuer = s3cret\n", 0o600);
        malformed(build(&p), "invalid removal record", &record);
        let intent = |issuer: &str, host: &str| Retirement {
            issuer: issuer.into(),
            host: host.into(),
            keys: Default::default(),
        };
        for intent in [
            intent("another", "two"),
            intent(&admin.public_key(), "three"),
        ] {
            file(&record, &toml::to_string(&intent).unwrap(), 0o600);
            foreign(build(&p), "removal intent", &record);
        }
        fs::remove_file(&record).unwrap();
        p.remove_hosts.clear();
        p.remove_deploy_agents = vec!["two".into()];
        let record = Revocation::record(&root, "two");
        file(&record, "issuer = s3cret\n", 0o600);
        malformed(build(&p), "invalid revocation record", &record);
        for (issuer, host) in [("another", "two"), (&*admin.public_key(), "three")] {
            let found = Revocation {
                issuer: issuer.into(),
                host: host.into(),
                key: String::new(),
            };
            file(&record, &toml::to_string(&found).unwrap(), 0o600);
            foreign(build(&p), "revocation record", &record);
        }
        fs::remove_file(&record).unwrap();
        let agent = Revocation::file(&root, "two");
        file(&agent, "seed = s3cret\n", 0o600);
        malformed(build(&p), "invalid deploy agent key", &agent);
        let listed = why(agents(&paths.managed, &root, ""));
        malformed(listed, "invalid deploy agent key", &agent);
        file(&agent, &other.render(), 0o600);
        foreign(build(&p), "deploy agent key", &agent);
        fs::remove_file(&agent).unwrap();
        p.remove_deploy_agents.clear();

        let retiring = intent(&admin.public_key(), "one");
        file(&key, "seed = s3cret\n", 0o600);
        let said = why(retiring.read_key(&paths, "bridge.one"));
        malformed(said, "invalid retiring key", &key);
        file(&key, &other.render(), 0o600);
        let said = why(retiring.read_key(&paths, "bridge.one"));
        foreign(said, "retiring key", &key);
        fs::remove_file(&key).unwrap();

        let services = base.join("services");
        folder(&services);
        for unit in crate::requests::WORKERS {
            file(&services.join(format!("{unit}.toml")), "", 0o600);
        }
        let worker = services.join(format!("{}.toml", crate::requests::WORKERS[0]));
        file(&worker, "credential = s3cret\n", 0o600);
        malformed(build(&p), "invalid worker settings", &worker);

        let record = root.join(BUCKETS);
        file(&record, "another\nstate", 0o600);
        let said = why(given(&paths.managed, &root, &admin.public_key(), ""));
        foreign(said, "record of buckets", &record);
        fs::remove_file(&record).unwrap();

        // The reads of a hub that is there.
        let conf = root.join("nats.conf");
        file(&conf, "accounts {\n  s3cret\n", 0o600);
        let account = || Ok("svc".into());
        let said = why(profile_with(&home, uid, account));
        malformed(said, "invalid NATS configuration", &conf);
        file(&marker, &format!("{}seed = s3cret\n", binding(&p)), 0o600);
        malformed(why(buckets(&home)), "invalid admin key", &marker);
    }

    #[test]
    fn only_a_journal_that_ends_with_the_name_once_says_that_the_file_was_read() {
        for (journal, unread) in [
            ("a", false),
            // Started anew under this name.
            ("b\na", false),
            ("c\nb\na", false),
            ("a\na", true),
            ("b\na\na", true),
            // Another change was cut off before its file.
            ("a\nb", true),
            ("b\na\nc", true),
        ] {
            assert_eq!(super::unread(journal, "a"), unread, "{journal:?}");
        }
    }

    #[test]
    fn profile_reads_pre_5403_and_non_default_consumer_limits() -> Result<()> {
        use hgl_ai_kit::testing::hub_process::OwnedDir;
        use std::os::unix::fs::DirBuilderExt;

        let dir = OwnedDir::new("profile")?;
        let home = dir.path().join("service");
        let root = home.join(".local/share/hgl-v3/nats");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&root)?;
        let uid = home.metadata()?.uid();
        let write = |name: &str, text: &str| -> Result<()> {
            let path = root.join(name);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(())
        };
        let mut p = profile_of(&home, uid);
        let binding = binding(&p);
        let keys = Keys {
            admin: Credential::generate("admin")?,
            users: vec![],
            apart: vec![],
        };
        write("admin.cred", &(binding + &keys.admin.render()))?;
        let layout = hub::contracts()?;
        let non_default = keys.render(&layout, &p, &root)?;
        write("nats.conf", &non_default)?;
        let (generation, found) = profile_with(&home, uid, || Ok("svc".into()))?;
        assert_eq!(generation, hub::checked_name(&non_default)?);
        assert_eq!(found.stream_consumers, 25_000);
        assert_eq!((found.memory_mib, found.file_mib), (128, 256));

        // A hub of before hgl-ai#5403 has no `jetstream.limits` block and defaults to 10000.
        let line = "  limits { default_max_consumers: 25000 }\n";
        let (_, orig_body) = non_default.split_once('\n').unwrap();
        let body = orig_body.replacen(line, "", 1);
        assert_ne!(body, orig_body);
        let pre_name = hub::text_generation(&format!("server_name: x\n{body}"))?;
        let pre_conf = format!("server_name: {pre_name}\n{body}");
        write("nats.conf", &pre_conf)?;
        let (generation, found) = profile_with(&home, uid, || Ok("svc".into()))?;
        assert_eq!(generation, pre_name);
        assert_eq!(found.stream_consumers, 10_000);
        p.stream_consumers = 10_000;
        assert_eq!(toml::to_string(&found)?, toml::to_string(&p)?);

        // An empty, non-map or non-numeric limits block is refused.
        for bad in [
            "  limits {}\n",
            "  limits: \"x\"\n",
            "  limits { default_max_consumers: bad }\n",
        ] {
            let body = orig_body.replacen(line, bad, 1);
            let name = hub::text_generation(&format!("server_name: x\n{body}"))?;
            write("nats.conf", &format!("server_name: {name}\n{body}"))?;
            let found = profile_with(&home, uid, || Ok("svc".into()));
            assert!(found.is_err(), "{bad}");
        }
        Ok(())
    }
}

crate::integration_items! {
    #[cfg(all(test, feature = "integration"))]
    #[path = "../integration/fixtures.rs"]
    mod fixtures;
}
