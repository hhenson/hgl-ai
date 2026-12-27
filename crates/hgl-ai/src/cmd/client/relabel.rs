use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use hgl_ai_bridge::lock::FileLock;
use hgl_ai_bus::{Bus, power::ServiceRecord, read_credential};
use hgl_ai_config::Config;
use hgl_ai_proto::{Seat, build::builder_key, seat_lock_key};
use hgl_ai_tree::layout::{CLONES, INBOX, SALVAGE, parse_task_dir_name};
use serde::{Deserialize, Serialize};

use crate::cmd::{Ctx, EXIT_OK, NotReady};

#[derive(clap::Args)]
pub struct Args {
    /// New host label.
    new: String,
    /// This config belongs to a separate builder account.
    #[arg(long)]
    builder_only: bool,
    /// Check that the client is idle and print the planned changes.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Deserialize, Serialize)]
struct Rename {
    old: String,
    new: String,
    builder_only: bool,
}

/// Use the directory's stable inode: the config itself is replaced atomically.
/// Shared holders can overlap for a bridge handover and concurrent builds.
fn guard_config(path: &Path, exclusive: bool) -> anyhow::Result<File> {
    let dir = path.parent().context("config has no parent directory")?;
    let lock = File::open(dir).with_context(|| format!("opening {}", dir.display()))?;
    let result = if exclusive {
        lock.try_lock()
    } else {
        lock.try_lock_shared()
    };
    match result {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) if exclusive => Err(NotReady(
            "a bridge or build is using this configuration; wait for work to finish and stop the client services".into(),
        ).into()),
        Err(TryLockError::WouldBlock) => Err(NotReady("client relabel is in progress".into()).into()),
        Err(TryLockError::Error(e)) => Err(e).context("locking the client configuration directory"),
    }
}

pub(crate) fn guard_client(ctx: &Ctx) -> anyhow::Result<File> {
    guard_client_path(&ctx.config_path()?.canonicalize()?)
}

fn guard_client_path(path: &Path) -> anyhow::Result<File> {
    let lock = guard_config(path, false)?;
    if journal_path(path).try_exists()? {
        return Err(
            NotReady("finish the interrupted client relabel before starting work".into()).into(),
        );
    }
    Ok(lock)
}

/// A seat edit replaces the selected file. For a symlink, relabel can use
/// the target directory before the replacement and the selected one after it.
pub(in crate::cmd) fn guard_config_edit(path: &Path) -> anyhow::Result<(File, Option<File>)> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()?;
    let selected = parent.join(path.file_name().context("config has no file name")?);
    let selected_guard = guard_client_path(&selected)?;
    let target = selected.canonicalize()?;
    let target_guard = (target != selected)
        .then(|| guard_client_path(&target))
        .transpose()?;
    Ok((selected_guard, target_guard))
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let path = ctx
        .config_path()?
        .canonicalize()
        .context("locating the client config")?;
    let lock = guard_config(&path, true)?;
    let cfg = Config::load(&path)?;
    let journal = journal_path(&path);
    let saved: Option<Rename> = match fs::read(&journal) {
        Ok(bytes) => {
            Some(serde_json::from_slice(&bytes).context("reading the interrupted relabel")?)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("reading the relabel recovery file"),
    };
    if let Some(saved) = &saved {
        ensure!(
            saved.new == args.new && (saved.old == cfg.host || saved.new == cfg.host),
            "resume the interrupted relabel from {} to {}",
            saved.old,
            saved.new
        );
    } else if cfg.host == args.new {
        println!("host label is already {}", cfg.host);
        return Ok(EXIT_OK);
    }
    let mut next = cfg.clone();
    next.host = args.new.clone();
    next.validate()?;
    let path_to_credential = if args.builder_only {
        cfg.builder
            .credential
            .as_deref()
            .map(hgl_ai_config::expand)
            .transpose()?
    } else {
        None
    };
    let credential = read_credential(&path_to_credential.unwrap_or(cfg.token_file()?))?;
    let builder_only =
        args.builder_only || credential.as_ref().and_then(|c| c.role()) == Some("builder");
    let resuming = saved.is_some();
    let rename = saved.unwrap_or(Rename {
        old: cfg.host.clone(),
        new: args.new,
        builder_only,
    });
    ensure!(
        rename.builder_only == builder_only,
        "resume the relabel with the same builder scope"
    );
    ensure!(
        !builder_only || cfg.seats.is_empty(),
        "--builder-only requires a separate builder config without seats"
    );
    next.host.clone_from(&rename.old);
    next.validate()?;
    let _turns = guard_turns(&cfg.work_root()?)?;
    let bus = Bus::connect_configured(&cfg, credential).await?;
    let request = Relabel {
        cfg: &cfg,
        rename: &rename,
        path: &path,
        lock: &lock,
        journal: &journal,
        resuming,
        dry_run: args.dry_run,
    };
    if args.dry_run {
        Box::pin(request.apply(&bus)).await?;
    } else {
        // Serialize relabels across accounts and across hosts competing for one label.
        let limit = bus.locks_max_age().await? / 2;
        let holder = format!("{} pid {} (client relabel)", rename.old, std::process::id());
        let lease = bus.lock_acquire("client-relabel", &holder).await?;
        let result = tokio::time::timeout(limit, Box::pin(request.apply(&bus))).await;
        let released = lease.release().await;
        result.context("relabel timed out; retry the same command")??;
        released?;
    }
    Ok(EXIT_OK)
}

fn journal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".relabel");
    name.into()
}

struct Relabel<'a> {
    cfg: &'a Config,
    rename: &'a Rename,
    path: &'a Path,
    lock: &'a File,
    journal: &'a Path,
    resuming: bool,
    dry_run: bool,
}

impl Relabel<'_> {
    async fn apply(&self, bus: &Bus) -> anyhow::Result<()> {
        let Rename {
            old,
            new,
            builder_only,
        } = self.rename;
        let labels = Box::pin(quiet_labels(bus, self.cfg, old, new, *builder_only)).await?;
        let heartbeats = bus.plan_host_relabel(old, &labels, !builder_only).await?;
        let retire_main_node_clients = heartbeats.retires_main_node_clients();
        let trees = if *builder_only {
            None
        } else {
            Some(bus.plan_tree_relabel(old, new, self.resuming).await?)
        };
        let original = fs::read_to_string(self.path)?;
        let text = replace_host(original.clone(), &self.cfg.host, new)?;
        if self.dry_run {
            if let Some(trees) = &trees {
                for (from, to) in trees.keys() {
                    println!("would move HGL_TREES/{from} to HGL_TREES/{to}");
                }
                for key in trees.repairs() {
                    println!("would repair HGL_TREES/{key}");
                }
                println!(
                    "HGL_TREES moves {} repairs {}",
                    trees.keys().count(),
                    trees.repairs().count()
                );
            }
            for key in heartbeats.keys() {
                println!("would retire HGL_HOSTS/{key}");
            }
            if retire_main_node_clients {
                println!("would retire client heartbeats in HGL_STATE/mainnode.{old}");
            }
            if let Some(key) = heartbeats.bridge_sighting_key() {
                println!("would retire HGL_STATE/{key}");
            }
            println!("would set host = {new:?} in {}", self.path.display());
            return Ok(());
        }
        if !self.resuming {
            replace_file(self.journal, &serde_json::to_vec(self.rename)?, None)?;
            self.lock.sync_all()?;
        }
        if let Some(trees) = trees {
            let count = trees.keys().count();
            let repairs = trees.repairs().count();
            trees.apply().await?;
            println!("moved {count} HGL_TREES records from {old} to {new}");
            println!("repaired {repairs} HGL_TREES records");
        }
        let count = heartbeats.keys().count();
        heartbeats.apply().await?;
        println!("retired {count} HGL_HOSTS records");
        if retire_main_node_clients {
            println!("retired client heartbeats in HGL_STATE/mainnode.{old}");
        }
        if self.cfg.host != *new {
            ensure!(
                fs::read_to_string(self.path)? == original,
                "config changed during relabel; retry the same command"
            );
            replace_file(
                self.path,
                text.as_bytes(),
                Some(fs::metadata(self.path)?.permissions()),
            )?;
            self.lock.sync_all()?;
        }
        fs::remove_file(self.journal)?;
        self.lock.sync_all()?;
        println!("set host = {new:?} in {}", self.path.display());
        Ok(())
    }
}

fn belongs(holder: &str, host: &str) -> bool {
    holder.split_ascii_whitespace().next() == Some(host)
}

async fn quiet_labels(
    bus: &Bus,
    cfg: &Config,
    old: &str,
    new: &str,
    builder_only: bool,
) -> anyhow::Result<Vec<String>> {
    let (hosts, builders) = tokio::try_join!(Box::pin(bus.hosts()), Box::pin(bus.builders()))?;
    if hosts
        .iter()
        .any(|h| h.host == new && (!builder_only || h.bridge.is_some()))
    {
        return Err(NotReady(format!("host label {new} already has a host advertisement")).into());
    }
    for host in hosts.iter().filter(|h| h.host == old) {
        if host.seats.iter().any(|s| s.turn.is_some()) {
            return Err(NotReady(format!("a turn is running on {old}")).into());
        }
        if !host.power.awake()
            || host
                .bridge
                .as_ref()
                .is_some_and(|b| b.pid != 0 && hgl_ai_bus::holder::process_alive(b.pid))
        {
            return Err(NotReady(format!("stop the bridge on {old} before relabelling")).into());
        }
    }
    let mut seats: BTreeSet<_> = cfg.seats.iter().map(|s| &s.name).collect();
    seats.extend(
        hosts
            .iter()
            .filter(|h| h.host == old)
            .flat_map(|h| h.seats.iter().map(|s| &s.seat)),
    );
    for seat in seats {
        if bus
            .lock_get(&seat_lock_key(seat))
            .await?
            .is_some_and(|l| belongs(&l.holder, old))
        {
            return Err(NotReady(format!(
                "stop the seat serving {seat} on {old} before relabelling"
            ))
            .into());
        }
    }
    let mut labels = BTreeSet::from([old.to_string()]);
    let mut targets = BTreeSet::from([new.to_string()]);
    for remote in &cfg.builder.remote {
        let from = remote.label(old);
        let to = remote.label(new);
        if from != to {
            targets.insert(to);
        }
        labels.insert(from);
    }
    for b in &builders {
        if targets.contains(&b.label) {
            return Err(NotReady(format!(
                "builder label {} already has an advertisement",
                b.label
            ))
            .into());
        }
        if b.proxy.as_deref() == Some(old) {
            labels.insert(b.label.clone());
        }
        if labels.contains(&b.label) {
            if b.busy > 0 {
                return Err(NotReady(format!("builder {} has an active build", b.label)).into());
            }
            ensure!(
                b.proxy.as_deref().unwrap_or(&b.label) == old,
                "builder label {} belongs to another host",
                b.label
            );
            if !b.power.awake() {
                return Err(
                    NotReady(format!("builder {} still has a sleep reservation", b.label)).into(),
                );
            }
        }
    }
    // Awake power records also reserve claims and can outlive the last heartbeat.
    for entry in bus
        .power_entries()
        .await?
        .into_iter()
        .filter(|e| !e.presence.released)
    {
        let matched = match &entry.presence.member {
            ServiceRecord::Bridge(h) => h.host == old || h.host == new,
            ServiceRecord::Builder(b) => labels.contains(&b.label) || targets.contains(&b.label),
        };
        if matched {
            return Err(NotReady(
                "stop the client services and let their power reservations clear".into(),
            )
            .into());
        }
    }
    for label in labels.iter().chain(&targets) {
        if bus.lock_get(&builder_key(label)).await?.is_some() {
            return Err(NotReady(format!(
                "builder {label} still holds its service lease; wait for it to finish and stop it"
            ))
            .into());
        }
    }
    Ok(labels.into_iter().collect())
}

/// Check the two layout levels without sizing trees or changing their contents.
fn guard_turns(root: &Path) -> anyhow::Result<BTreeMap<String, FileLock>> {
    let mut locks = BTreeMap::new();
    let seats = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(locks),
        Err(e) => return Err(e).with_context(|| format!("checking {}", root.display())),
    };
    for seat in seats {
        let seat = seat?;
        let name = seat.file_name();
        let name = name.to_string_lossy();
        if [CLONES, SALVAGE].contains(&name.as_ref())
            || Seat::new(name.as_ref()).is_err()
            || !seat.path().is_dir()
        {
            continue;
        }
        for task in fs::read_dir(seat.path())? {
            let task = task?;
            let name = task.file_name();
            let name = name.to_string_lossy();
            if name != INBOX && parse_task_dir_name(&name).is_none() || !task.path().is_dir() {
                continue;
            }
            let path = task.path();
            match FileLock::guard_turn(root, &path, &mut locks) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(
                        NotReady(format!("a turn lock is held at {}", path.display())).into(),
                    );
                }
                Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
            }
        }
    }
    Ok(locks)
}

#[test]
fn relabel_shares_case_variant_guards_but_checks_each_legacy_lock() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let dirs = [root.join("w1/Demo-7"), root.join("w1/demo-7")];
    for dir in &dirs {
        fs::create_dir_all(dir).unwrap();
    }
    assert_eq!(guard_turns(root).unwrap().len(), 1);
    for dir in &dirs {
        let legacy = File::create(dir.join("turn.lock")).unwrap();
        legacy.try_lock().unwrap();
        assert!(guard_turns(root).is_err());
        legacy.unlock().unwrap();
    }
}

fn replace_host(mut text: String, old: &str, new: &str) -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Host {
        host: toml::Spanned<String>,
    }
    let field: Host =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("cannot read host from config"))?;
    ensure!(
        field.host.get_ref() == old,
        "host changed while preparing the relabel"
    );
    text.replace_range(field.host.span(), &format!("\"{new}\""));
    let checked: Config =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("cannot edit host in config"))?;
    checked.validate()?;
    Ok(text)
}

fn replace_file(path: &Path, bytes: &[u8], mode: Option<fs::Permissions>) -> anyhow::Result<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing config directory")?)?;
    tmp.write_all(bytes)?;
    if let Some(mode) = mode {
        tmp.as_file().set_permissions(mode)?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}
