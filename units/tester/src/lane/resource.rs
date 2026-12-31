//! Only a build's own inventory authorizes a read. The tar and the directory
//! are siblings of run storage, outside every workspace and attempt.
use super::*;
use crate::build::{Platform, ResourceUse};
use crate::exec::{Resource, ResourceDir};
use crate::recipe::Need;
use archive::unpack;
use std::sync::Weak;

pub(super) mod archive;
#[cfg(test)]
pub(crate) use archive::fixture;

pub(super) const STORE: &str = "resource-inputs";

type Failure = &'static str;
type Outcome<T> = std::result::Result<T, Failure>;

/// No persistent lookup by name. Sharing requires both the input key and
/// the digest of the bytes obtained from this run's build.
#[derive(Clone, Default)]
pub(super) struct Copies(Arc<Mutex<Shared>>);

type Shared = BTreeMap<(String, String), Weak<ResourceDir>>;

impl Copies {
    fn share(
        &self,
        key: String,
        digest: String,
        fresh: ResourceDir,
        cancel: &Cancel,
    ) -> Result<Arc<ResourceDir>> {
        let pair = (key, digest);
        let fresh = Arc::new(fresh);
        let mut copies = self.0.lock().unwrap();
        copies.retain(|_, dir| dir.strong_count() != 0);
        while let Some(old) = copies.get(&pair).and_then(Weak::upgrade) {
            // Pin this reader's candidate, but never hold the table lock over I/O.
            drop(copies);
            if same_tree(fresh.path(), old.path(), cancel).unwrap_or(false) {
                return Ok(old);
            }
            ensure!(!cancel.is_cancelled(), "ended");
            copies = self.0.lock().unwrap();
            if copies
                .get(&pair)
                .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(&old)))
            {
                // Existing readers own the old directory until they finish.
                break;
            }
        }
        copies.insert(pair, Arc::downgrade(&fresh));
        Ok(fresh)
    }
}

/// Compare every name, including empty directories, and never accept a link
/// in place of a regular file. A read error also rules out sharing.
fn same_tree(fresh: &Path, live: &Path, cancel: &Cancel) -> std::io::Result<bool> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let names = |dir: &Path| {
        fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<std::io::Result<BTreeSet<_>>>()
    };
    let mut pending = vec![(fresh.to_owned(), live.to_owned())];
    let mut expected = vec![0; 64 << 10];
    let mut actual = vec![0; expected.len()];
    while let Some((a, b)) = pending.pop() {
        let left = a.symlink_metadata()?;
        let right = b.symlink_metadata()?;
        if cancel.is_cancelled() || left.mode() != right.mode() {
            return Ok(false);
        }
        if left.is_dir() {
            let children = names(&a)?;
            if children != names(&b)? {
                return Ok(false);
            }
            pending.extend(
                children
                    .into_iter()
                    .map(|name| (a.join(&name), b.join(&name))),
            );
        } else {
            if !left.is_file() || left.len() != right.len() || right.nlink() != 1 {
                return Ok(false);
            }
            let mut a = fs::File::open(a)?;
            let mut b = fs::File::open(b)?;
            loop {
                let n = a.read(&mut expected)?;
                if n == 0 {
                    break;
                }
                b.read_exact(&mut actual[..n])?;
                if cancel.is_cancelled() || expected[..n] != actual[..n] {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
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
        // The driver reports an invalid plan through its normal not-run path.
        let Ok(plan) = driver::plan(recipe, platform, opts) else {
            return;
        };
        let mut resolved = BTreeMap::<_, Outcome<(String, Arc<ResourceDir>)>>::new();
        for (step, how) in plan.rows {
            if how.is_skipped()
                || opts
                    .resume
                    .as_ref()
                    .is_some_and(|prior| prior.passed(&step.name))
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
        let copies = self.lane.resources.clone();
        let fenced = self.lane.launcher.fenced.clone();
        let pair = (key.to_owned(), digest.to_owned());
        let dir = tokio::task::spawn_blocking(move || {
            // Handover waits for the last progress sender before cleanup.
            let _guard = guard;
            let _staging = staging;
            let dir = unpack(&root, &file, &stop)?;
            copies.share(pair.0, pair.1, ResourceDir { dir, fenced }, &stop)
        })
        .await
        .map_err(|_| "unpack failed")?
        .map_err(|_| "damaged archive")?;
        Ok((key.into(), dir))
    }
}
