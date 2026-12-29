//! Only a build's own inventory authorizes a read. The tar and the directory
//! are siblings of run storage, outside every workspace and attempt.
use super::*;
use crate::build::{Platform, ResourceUse};
use crate::exec::{Resource, ResourceDir};
use crate::recipe::Need;
use std::sync::Weak;
use tempfile::TempDir;

pub(super) const STORE: &str = "resource-inputs";

type Failure = &'static str;
type Outcome<T> = std::result::Result<T, Failure>;

/// No persistent lookup by name. Sharing requires both the input key and
/// the digest of the bytes obtained from this run's build.
#[derive(Default)]
pub(super) struct Copies(Mutex<Shared>);

type Shared = BTreeMap<(String, String), Weak<ResourceDir>>;

impl Copies {
    fn share(&self, key: String, digest: String, dir: ResourceDir) -> Arc<ResourceDir> {
        let mut copies = self.0.lock().unwrap();
        copies.retain(|_, dir| dir.strong_count() != 0);
        let slot = copies.entry((key, digest)).or_default();
        if let Some(old) = slot.upgrade() {
            return old;
        }
        let dir = Arc::new(dir);
        *slot = Arc::downgrade(&dir);
        dir
    }
}

fn select<'a>(build: &'a Value, name: &str, mode: Option<&str>) -> Outcome<&'a Value> {
    let mut rows = build["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["name"] == name)
        .peekable();
    rows.peek().ok_or("absent")?;
    let mut matches = rows.filter(|r| mode.is_none_or(|m| r["mode"] == m));
    let row = matches.next().ok_or("mode mismatch")?;
    if matches.next().is_some() {
        return Err("ambiguous");
    }
    Ok(row)
}

fn checked(row: &Value) -> Outcome<(&str, &str, &str)> {
    match row["status"].as_str() {
        Some("missing") => return Err("missing"),
        Some("made" | "taken") => {}
        _ => return Err("invalid status"),
    }
    let hex = |s: &&str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    let name = row["name"].as_str().ok_or("invalid name")?;
    let mode = row["mode"]
        .as_str()
        .filter(|m| crate::recipe::name_ok(m))
        .ok_or("invalid mode")?;
    let key = row["key"].as_str().filter(hex).ok_or("invalid key")?;
    let digest = row["digest"].as_str().filter(hex).ok_or("invalid digest")?;
    let path = row["artifact"].as_str().ok_or("missing artifact")?;
    if path != format!("artifacts/@resource/{name}/{mode}.tar") {
        return Err("artifact mismatch");
    }
    Ok((key, digest, path))
}

impl Pieces<'_> {
    pub(super) async fn supply(
        &mut self,
        recipe: &Recipe,
        opts: &mut driver::Options,
        cancel: &Cancel,
        progress: &tokio::sync::watch::Sender<Value>,
        mut left: u64,
    ) {
        let platform = Platform::current().unwrap();
        let mut resolved = BTreeMap::<_, Outcome<(String, Arc<ResourceDir>)>>::new();
        for step in &recipe.steps {
            if !step.applies(platform)
                || !step.on_arch(Some(std::env::consts::ARCH))
                || opts.only.as_ref().is_some_and(|o| !o.contains(&step.name))
            {
                continue;
            }
            if let Some(plan) = &opts.plan {
                let selected = plan.iter().any(|r| {
                    r.name == step.name
                        && r.trigger_skip.is_none()
                        && r.selection != Some(crate::build::StepSelection::Unrelated)
                });
                if !selected {
                    continue;
                }
            } else if driver::scope_exclusion(step, platform, opts).is_some()
                || (opts.release
                    && opts.ready
                    && opts.only.is_none()
                    && opts.trigger != driver::Trigger::Nightly
                    && step.waits_for_train())
            {
                continue;
            }
            for need in step.needs() {
                let id = need.to_string();
                let Need::Resource(name, mode) = need else {
                    continue;
                };
                if opts.resources.contains_key(&id) {
                    continue;
                }
                let mut record = ResourceUse {
                    name,
                    mode,
                    key: None,
                    status: "missing".into(),
                    reason: None,
                };
                let build = self.build;
                let result = match select(build, &record.name, record.mode.as_deref()) {
                    Err(why) => Err(why),
                    Ok(row) => {
                        let mode = row["mode"].as_str();
                        if let Some(mode) = mode.filter(|m| crate::recipe::name_ok(m)) {
                            record.mode = Some(mode.into());
                        }
                        // A bare and a qualified need can name the same row.
                        let pair = (record.name.clone(), record.mode.clone());
                        match resolved.entry(pair) {
                            std::collections::btree_map::Entry::Occupied(e) => e.get().clone(),
                            std::collections::btree_map::Entry::Vacant(e) => {
                                let got =
                                    self.take_resource(row, cancel, progress, &mut left).await;
                                e.insert(got.clone());
                                got
                            }
                        }
                    }
                };
                let directory = match result {
                    Ok((key, dir)) => {
                        record.key = Some(key);
                        record.status = "taken".into();
                        Some(dir)
                    }
                    Err(why) => {
                        record.reason = Some(why.into());
                        None
                    }
                };
                opts.resources.insert(id, Resource { record, directory });
            }
        }
    }

    async fn take_resource(
        &mut self,
        row: &Value,
        cancel: &Cancel,
        progress: &tokio::sync::watch::Sender<Value>,
        left: &mut u64,
    ) -> Outcome<(String, Arc<ResourceDir>)> {
        let (key, digest, path) = checked(row)?;
        let root = self
            .lane
            .cfg
            .root
            .canonicalize()
            .map_err(|_| "no storage")?
            .join(STORE);
        fs::create_dir_all(&root).map_err(|_| "no storage")?;
        if !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err("invalid storage path");
        }
        root.to_str().ok_or("invalid storage path")?;
        let staging = tempfile::tempdir_in(&root).map_err(|_| "no storage")?;
        let mut files = BTreeMap::new();
        *left = fetch_paths(
            self,
            staging.path(),
            &mut files,
            cancel,
            progress,
            &[path],
            *left,
        )
        .await
        .map_err(|_| "artifact unavailable")?;
        let file = staging.path().join(path);
        if hex::encode(files[&file]) != digest {
            return Err("digest mismatch");
        }
        let stop = cancel.clone();
        let guard = progress.clone();
        let dir = tokio::task::spawn_blocking(move || {
            // Handover waits for the last progress sender before cleanup.
            let _guard = guard;
            let _staging = staging;
            unpack(&root, &file, &stop)
        })
        .await
        .map_err(|_| "unpack failed")?
        .map_err(|_| "damaged archive")?;
        let dir = ResourceDir {
            dir,
            fenced: self.lane.launcher.fenced.clone(),
        };
        let dir = self.lane.resources.share(key.into(), digest.into(), dir);
        Ok((key.into(), dir))
    }
}

/// Copy regular files only. Never restore links, devices, special permissions
/// or ownership from a repository's archive.
fn unpack(root: &Path, file: &Path, cancel: &Cancel) -> Result<TempDir> {
    use std::io::{Read, Seek, SeekFrom};
    use std::path::Component;
    let dir = tempfile::tempdir_in(root)?;
    let mut input = fs::File::open(file)?;
    let mut left = input.metadata()?.len();
    ensure!(left >= 1024 && left.is_multiple_of(512), "short tar");
    let mut end = [0; 1024];
    input.seek(SeekFrom::End(-1024))?;
    input.read_exact(&mut end)?;
    ensure!(end == [0; 1024], "missing tar end");
    input.rewind()?;
    let mut archive = tar::Archive::new(std::io::BufReader::new(input));
    for entry in archive.entries()? {
        ensure!(!cancel.is_cancelled(), "ended");
        let mut entry = entry?;
        let path = entry.path()?;
        ensure!(
            path.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "invalid resource path"
        );
        let target = dir.path().join(path);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(target)?;
        } else {
            ensure!(kind.is_file() && entry.size() <= left, "invalid entry");
            left -= entry.size();
            fs::create_dir_all(target.parent().context("invalid resource path")?)?;
            let mut out = fs::File::create_new(target)?;
            let mode = 0o400 | (entry.header().mode()? & 0o100);
            let mut remaining = entry.size();
            while remaining != 0 {
                ensure!(!cancel.is_cancelled(), "ended");
                let mut chunk = (&mut entry).take(remaining.min(1 << 20));
                let copied = std::io::copy(&mut chunk, &mut out)?;
                ensure!(copied != 0, "short entry");
                remaining -= copied;
            }
            out.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(dir)
}

#[test]
fn damaged_or_linked_archives_never_supply_a_directory() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("input.tar");
    let cancel = Cancel::default();
    fs::write(&file, b"broken").unwrap();
    assert!(unpack(root.path(), &file, &cancel).is_err());

    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    tar.append_link(&mut header, "link", "../input.tar")
        .unwrap();
    fs::write(&file, tar.into_inner().unwrap()).unwrap();
    assert!(unpack(root.path(), &file, &cancel).is_err());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}
