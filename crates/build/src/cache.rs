//! A builder's build slots (hgl-ai#1064): one directory for each (repository, change)
//! under the executor's Cargo cache, holding the change's checkout, updated in place
//! across its heads, and its Cargo outputs. Intermediates are keyed by the slot, never
//! by the prepared tree, and are never shared between changes. A slot has one owner from
//! before checkout through cleanup. An interrupted slot is discarded instead of being
//! lent to a build that could overlap a surviving process.
//!
//! An outgoing and an incoming builder share the index during a handover (hgl-ai#1122):
//! the owner of a slot holds `<id>.lock` with `flock` from reservation to release, and
//! eviction holds it while it deletes, so neither process lends or evicts a slot the
//! other uses. `.index.lock` orders reading and writing the records across processes.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use hgl_ai_proto::build::{
    CHANGE_SLOTS_LISTED, ChangeSlot, builder_inbox, check_build_id, new_build_id,
};
use serde::{Deserialize, Serialize};

use crate::exec::{Executor, HostError};
use crate::lock::FileLock;

pub(crate) struct Cache {
    index: PathBuf,
    namespace: String,
    limit: u64,
    live: Mutex<BTreeSet<String>>,
    pruning: Mutex<()>,
    retry: AtomicBool,
    /// The last reconciliation ([`Cache::clean`]) left slot directories no record names:
    /// no slot is lent until one succeeds.
    unreconciled: AtomicBool,
    /// The executor's generation of roots (docs/build.md BUILD-19): a slot recorded in
    /// another is never lent, and goes once no process holds it (hgl-ai#778 r3 F2).
    generation: std::sync::atomic::AtomicU64,
}

#[derive(Deserialize, Serialize)]
struct Record {
    repo: String,
    /// [`hgl_ai_proto::build::change_key`]. A record without one (from before slots
    /// were kept per change) is never reused.
    #[serde(default)]
    change: Option<String>,
    bytes: Option<u64>,
    /// Checked out, abandoned, or being deleted. Keep its last known size until
    /// deletion succeeds. Older records with no byte count are also unusable.
    #[serde(default)]
    discard: bool,
    /// The executor's generation of roots it was written in.
    #[serde(default = "first_generation")]
    generation: u64,
}

fn first_generation() -> u64 {
    1
}

impl Record {
    fn reusable(&self) -> bool {
        !self.discard && self.bytes.is_some() && self.change.is_some()
    }

    fn holds(&self, repo: &str, change: &str) -> bool {
        self.reusable() && self.repo == repo && self.change.as_deref() == Some(change)
    }
}

struct Entry {
    id: String,
    modified: SystemTime,
    record: Option<Record>,
}

pub(crate) struct Lease {
    cache: Arc<Cache>,
    id: String,
    repo: String,
    change: String,
    previous_bytes: Option<u64>,
    released: bool,
    pub path: String,
    /// Held until the slot is released: no other process lends or evicts it.
    slot: Option<FileLock>,
}

impl Cache {
    pub fn new(index_root: &Path, namespace: String, gib: u32) -> Self {
        Self {
            index: index_root.join(&namespace),
            namespace,
            limit: u64::from(gib) << 30,
            live: Mutex::default(),
            pruning: Mutex::default(),
            retry: AtomicBool::default(),
            unreconciled: AtomicBool::default(),
            generation: std::sync::atomic::AtomicU64::new(first_generation()),
        }
    }

    /// The executor's generation of roots after its takeover: slots of another are no
    /// longer lent, and are evicted once unheld.
    pub fn set_generation(&self, n: u64) {
        self.generation.store(n, Ordering::SeqCst);
    }

    /// The slot of `change` of `repo`, or a new one when it has none idle: a change
    /// that is building already builds again in a slot of its own.
    pub fn reserve(
        self: &Arc<Self>,
        repo: &str,
        change: &str,
        ex: &dyn Executor,
    ) -> io::Result<Option<Lease>> {
        if !self.lends() {
            return Ok(None);
        }
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let _index = self.lock_index()?;
        let entries = self.entries()?;
        let mut warm = None;
        for e in entries.iter().rev().filter(|e| {
            !live.contains(&e.id) && e.record.as_ref().is_some_and(|r| r.holds(repo, change))
        }) {
            if let Some(held) = self.try_slot(&e.id)? {
                warm = Some((e, held));
                break;
            }
        }
        let (id, previous_bytes, slot) = match warm {
            Some((e, held)) => (e.id.clone(), e.record.as_ref().and_then(|r| r.bytes), held),
            None => {
                let id = loop {
                    let id = new_build_id();
                    if entries.iter().all(|e| e.id != id) {
                        break id;
                    }
                };
                let held = self.try_slot(&id)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::AlreadyExists, "a new slot is held")
                })?;
                (id, None, held)
            }
        };
        let path = ex.cargo_cache_path(&self.slot_name(&id));
        self.write(&id, repo, change, previous_bytes, true)?;
        live.insert(id.clone());
        Ok(Some(Lease {
            cache: self.clone(),
            id,
            repo: repo.to_string(),
            change: change.to_string(),
            previous_bytes,
            released: false,
            path,
            slot: Some(slot),
        }))
    }

    /// Hold the cross-process index lock (records read and written under it).
    fn lock_index(&self) -> io::Result<FileLock> {
        FileLock::lock(&self.index.join(".index.lock"))
    }

    fn slot_lock_path(&self, id: &str) -> PathBuf {
        self.index.join(id).with_extension("lock")
    }

    /// Hold slot `id`, or `None` when another process (or lease) holds it. Called under
    /// the index lock, which also orders the removal of its lock file.
    fn try_slot(&self, id: &str) -> io::Result<Option<FileLock>> {
        FileLock::try_lock(&self.slot_lock_path(id))
    }

    /// Whether a slot is lent now: caching on, no cleanup pending, the executor
    /// reconciled. The record advertises slots only then: a requester picks a builder for
    /// its warm slot, which a builder that lends none would build cold (hgl-ai#1250).
    fn lends(&self) -> bool {
        self.limit > 0 && !self.needs_retry() && !self.unreconciled.load(Ordering::Relaxed)
    }

    /// The slots that can be reused, most recently used first, for the builder record;
    /// none while no slot is lent.
    pub fn change_slots(&self) -> Vec<ChangeSlot> {
        if !self.lends() {
            return Vec::new();
        }
        let entries = match self.entries() {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!("reading the build slot index: {e}");
                return Vec::new();
            }
        };
        let mut held = Vec::new();
        for e in entries.into_iter().rev() {
            if let Some(Record {
                repo,
                change: Some(change),
                ..
            }) = e.record.filter(Record::reusable)
            {
                let slot = ChangeSlot { repo, change };
                if !held.contains(&slot) {
                    held.push(slot);
                }
            }
            if held.len() == CHANGE_SLOTS_LISTED {
                break;
            }
        }
        held
    }

    fn slot_name(&self, id: &str) -> String {
        format!("cache-{}-{id}", self.namespace)
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.index.join(id).with_extension("json")
    }

    fn entries(&self) -> io::Result<Vec<Entry>> {
        let dirs = match fs::read_dir(&self.index) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        for item in dirs {
            let item = item?;
            let path = item.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().is_none_or(|ext| ext != "json")
                || check_build_id(id).is_err()
                || !item.file_type()?.is_file()
            {
                continue;
            }
            let generation = self.generation.load(Ordering::SeqCst);
            let record = serde_json::from_slice::<Record>(&fs::read(&path)?)
                .ok()
                .map(|mut r| {
                    // A slot of another generation is as one being deleted.
                    r.discard |= r.generation != generation;
                    r
                });
            entries.push(Entry {
                id: id.into(),
                modified: item.metadata()?.modified()?,
                record,
            });
        }
        entries.sort_by(|a, b| (a.modified, &a.id).cmp(&(b.modified, &b.id)));
        Ok(entries)
    }

    fn write(
        &self,
        id: &str,
        repo: &str,
        change: &str,
        bytes: Option<u64>,
        discard: bool,
    ) -> io::Result<()> {
        fs::create_dir_all(&self.index)?;
        let path = self.record_path(id);
        let tmp = path.with_extension("tmp");
        let record = Record {
            repo: repo.to_string(),
            change: Some(change.to_string()),
            bytes,
            discard,
            generation: self.generation.load(Ordering::SeqCst),
        };
        fs::write(&tmp, serde_json::to_vec(&record)?)?;
        fs::rename(tmp, path)
    }

    /// Reconcile the executor with the local index: remove the slot directories no record
    /// names, then prune. The executor's work directory can outlive its proxy or builder
    /// label. Until a pass succeeds no slot is lent, and the lane's jobs build cold; the
    /// lane retries the pass beside them (hgl-ai#1250).
    pub fn clean(&self, ex: &dyn Executor) -> Result<(), HostError> {
        let unindexed = self.entries().map_err(index_error).and_then(|entries| {
            let indexed: BTreeSet<_> = entries.into_iter().map(|e| self.slot_name(&e.id)).collect();
            self.remove_unindexed(ex, &indexed)
        });
        self.unreconciled
            .store(unindexed.is_err(), Ordering::Relaxed);
        let pruned = self.prune(ex);
        unindexed.and(pruned)
    }

    /// Remove the slot directories not in `indexed`, a read of the index from before the
    /// executor's directory was listed. During a handover (hgl-ai#1122) the outgoing
    /// builder may have reserved a slot since that read and be checking it out: each one
    /// is checked again under the index lock, and removed only with no record and its
    /// lock taken here, held until it is gone.
    fn remove_unindexed(
        &self,
        ex: &dyn Executor,
        indexed: &BTreeSet<String>,
    ) -> Result<(), HostError> {
        let platform_suffix = format!(".{}-", ex.platform());
        for slot in ex.cargo_cache_slots()? {
            let Some((label, id)) = slot
                .strip_prefix("cache-")
                .and_then(|s| s.rsplit_once(&platform_suffix))
            else {
                continue;
            };
            if builder_inbox(label).is_err()
                || check_build_id(id).is_err()
                || indexed.contains(&slot)
            {
                continue;
            }
            let held = {
                let _index = self.lock_index().map_err(index_error)?;
                if self.record_path(id).exists() {
                    continue;
                }
                match self.try_slot(id).map_err(index_error)? {
                    Some(held) => held,
                    None => continue,
                }
            };
            let removed = ex.remove_cargo_cache(&ex.cargo_cache_path(&slot));
            let index = self.lock_index();
            // Still held, under the index lock: nobody else has it open.
            let _ = fs::remove_file(self.slot_lock_path(id));
            drop(held);
            drop(index);
            removed?;
        }
        Ok(())
    }

    /// Replace every slot (docs/build.md §2b, BUILD-19): at a takeover that cannot prove
    /// a former holder's writers gone, each slot no live process holds loses its record,
    /// so it is never lent again and [`Cache::clean`] deletes it, at this start and each
    /// later one. New slots get new ids. How many slots were discarded.
    pub fn discard_unheld(&self) -> io::Result<usize> {
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let _index = self.lock_index()?;
        let mut discarded = 0;
        for e in self.entries()? {
            if live.contains(&e.id) {
                continue;
            }
            let Some(held) = self.try_slot(&e.id)? else {
                continue;
            };
            fs::remove_file(self.record_path(&e.id))?;
            // Still held, under the index lock: nobody else has it open.
            let _ = fs::remove_file(self.slot_lock_path(&e.id));
            drop(held);
            discarded += 1;
        }
        Ok(discarded)
    }

    pub fn needs_retry(&self) -> bool {
        self.retry.load(Ordering::Relaxed)
    }

    /// Remove incomplete slots and evict least recently used idle slots to the cap.
    /// Serialize pruning passes, but allow leases to be reserved and released while
    /// deletion runs. Each selection uses the current set of idle slots.
    pub fn prune(&self, ex: &dyn Executor) -> Result<(), HostError> {
        self.prune_idle(false, |slot| {
            ex.remove_cargo_cache(&ex.cargo_cache_path(slot))
        })
    }

    fn prune_idle(
        &self,
        over_limit_only: bool,
        remove: impl Fn(&str) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let _pruning = self.pruning.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.evict(over_limit_only, remove);
        // A budget-only pass can leave abandoned slots for a pending full retry.
        if !over_limit_only || result.is_err() {
            self.retry.store(result.is_err(), Ordering::Relaxed);
        }
        result
    }

    fn evict(
        &self,
        over_limit_only: bool,
        remove: impl Fn(&str) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let mut failed = BTreeSet::new();
        let mut error = None;
        while let Some((id, _held)) = self
            .next_eviction(&failed, over_limit_only)
            .map_err(index_error)?
        {
            let slot = self.slot_name(&id);
            let result = remove(&slot).and_then(|()| {
                let _live = self.live.lock().unwrap_or_else(|e| e.into_inner());
                let _index = self.lock_index().map_err(index_error)?;
                fs::remove_file(self.record_path(&id)).map_err(index_error)?;
                // Still held, under the index lock: nobody else has it open.
                let _ = fs::remove_file(self.slot_lock_path(&id));
                Ok(())
            });
            match result {
                Ok(()) => (),
                Err(err @ HostError::Unreachable(_)) => return Err(err),
                Err(err @ HostError::Failed(_)) => {
                    tracing::warn!("evicting Cargo cache slot {slot}: {err:?}");
                    failed.insert(id);
                    error = Some(err);
                }
            }
        }
        error.map_or(Ok(()), Err)
    }

    fn next_eviction(
        &self,
        failed: &BTreeSet<String>,
        over_limit_only: bool,
    ) -> io::Result<Option<(String, FileLock)>> {
        let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let _index = self.lock_index()?;
        let entries = self.entries()?;
        let idle = entries.iter().filter(|e| !live.contains(&e.id));
        let chosen = choose_eviction(idle, failed, self.limit, over_limit_only, |id| {
            self.try_slot(id)
        })?;
        let Some((entry, held)) = chosen else {
            return Ok(None);
        };
        if let Some(r) = &entry.record
            && r.reusable()
        {
            // A partial or interrupted deletion must never leave a reusable slot.
            self.write(
                &entry.id,
                &r.repo,
                r.change.as_deref().unwrap_or_default(),
                r.bytes,
                true,
            )?;
        }
        Ok(Some((entry.id.clone(), held)))
    }
}

/// The slot to evict among `idle` (oldest first), held with `probe`: the oldest one that
/// cannot be reused, else, over the limit, the oldest one. A slot `probe` finds held
/// (`None`) is in use by another process and neither counts nor goes. Each probe is let
/// go at once but for the two candidates: at most three held at a time, however many
/// slots there are (hgl-ai#1122 review r6).
fn choose_eviction<'a, L>(
    idle: impl Iterator<Item = &'a Entry>,
    failed: &BTreeSet<String>,
    limit: u64,
    over_limit_only: bool,
    mut probe: impl FnMut(&str) -> io::Result<Option<L>>,
) -> io::Result<Option<(&'a Entry, L)>> {
    let mut used = 0u64;
    let mut unusable: Option<(&Entry, L)> = None;
    let mut oldest: Option<(&Entry, L)> = None;
    for e in idle {
        let Some(held) = probe(&e.id)? else {
            continue;
        };
        used = used.saturating_add(e.record.as_ref().and_then(|r| r.bytes).unwrap_or(0));
        if failed.contains(&e.id) || unusable.is_some() {
            continue;
        }
        if !e.record.as_ref().is_some_and(Record::reusable) {
            // An unusable slot goes first: the oldest idle one is not needed then.
            unusable = Some((e, held));
            oldest = None;
        } else if oldest.is_none() {
            oldest = Some((e, held));
        }
    }
    if over_limit_only && used <= limit {
        return Ok(None);
    }
    Ok(match unusable {
        Some(c) => Some(c),
        None if used > limit => oldest,
        None => None,
    })
}

fn index_error(e: io::Error) -> HostError {
    HostError::Failed(format!("updating the Cargo cache index: {e}"))
}

impl Lease {
    /// The slot was kept from an earlier build of the change: the build starts warm.
    pub fn warm(&self) -> bool {
        self.previous_bytes.is_some()
    }

    /// Release the slot after its build; `keep` it for the change's next build when the
    /// build ran to its end, passed or failed (hgl-ai#1065). A slot over the limit goes.
    pub fn finish(mut self, ex: &dyn Executor, keep: bool) {
        let bytes = if keep {
            match ex.cargo_cache_size(&self.path) {
                Ok(size) => Some(size),
                Err(e) => {
                    tracing::warn!("measuring Cargo cache {}: {e:?}", self.path);
                    None
                }
            }
        } else {
            None
        };
        let reusable = bytes.is_some_and(|size| size > 0 && size <= self.cache.limit);
        self.release(bytes, reusable);
        if let Err(e) = self.cache.prune(ex) {
            tracing::warn!("pruning the Cargo cache: {e:?}");
        }
    }

    /// Checkout failed before any recipe step could touch the Cargo directory. A warm
    /// slot stays: its next checkout updates whatever the failed one left. A new slot
    /// is removed with what the checkout made.
    pub fn checkout_failed(mut self, ex: &dyn Executor) {
        let warm = self.previous_bytes.is_some();
        self.release(self.previous_bytes.or(Some(0)), warm);
        let pruned = if warm {
            self.cache.prune_idle(true, |slot| {
                ex.remove_cargo_cache(&ex.cargo_cache_path(slot))
            })
        } else {
            self.cache.prune(ex)
        };
        if let Err(e) = pruned {
            tracing::warn!("pruning the Cargo cache after checkout failed: {e:?}");
        }
    }

    fn release(&mut self, bytes: Option<u64>, reusable: bool) {
        let mut live = self.cache.live.lock().unwrap_or_else(|e| e.into_inner());
        let index = self.cache.lock_index();
        if let Err(e) = &index {
            tracing::warn!("locking the Cargo cache index for {}: {e}", self.path);
        }
        let update = match bytes {
            Some(_) => self
                .cache
                .write(&self.id, &self.repo, &self.change, bytes, !reusable),
            None => Ok(()),
        };
        if let Err(e) = update {
            tracing::warn!("recording Cargo cache {}: {e}", self.path);
        }
        live.remove(&self.id);
        self.slot.take();
        drop(index);
        self.released = true;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.released {
            self.cache
                .live
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::local::Local;

    fn executor(dir: &Path) -> Local {
        Local::new(dir.join("builder"), Default::default(), Default::default())
    }

    fn fill(lease: &Lease, bytes: u64) {
        fs::create_dir_all(&lease.path).unwrap();
        fs::File::create(Path::new(&lease.path).join("artifact"))
            .unwrap()
            .set_len(bytes)
            .unwrap();
    }

    #[test]
    fn only_completed_slots_can_be_reused() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let index = dir.path().join("index");
        let cache = Arc::new(Cache::new(&index, "test".into(), 1));
        let interrupted = cache.reserve("a", "pr/1", &ex).unwrap().unwrap();
        let successful = cache.reserve("a", "pr/1", &ex).unwrap().unwrap();
        assert_ne!(interrupted.path, successful.path);
        fill(&interrupted, 1);
        fill(&successful, 1);
        let abandoned_path = interrupted.path.clone();
        let ready_path = successful.path.clone();
        successful.finish(&ex, true);
        assert!(
            Path::new(&abandoned_path).exists(),
            "active slots are protected"
        );
        drop(interrupted);
        drop(cache);

        let cache = Arc::new(Cache::new(&index, "test".into(), 1));
        cache.prune(&ex).unwrap();
        assert!(!Path::new(&abandoned_path).exists());
        assert_ne!(
            cache.reserve("b", "pr/1", &ex).unwrap().unwrap().path,
            ready_path
        );
        assert_eq!(
            cache.reserve("a", "pr/1", &ex).unwrap().unwrap().path,
            ready_path
        );
    }

    #[test]
    fn a_slot_serves_one_change_of_one_repository() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let cache = Arc::new(Cache::new(dir.path(), "index".into(), 1));
        let first = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        let path = first.path.clone();
        fill(&first, 1);
        first.finish(&ex, true);
        let other = cache.reserve("demo", "pr/2", &ex).unwrap().unwrap();
        assert_ne!(other.path, path, "two changes never share a slot");
        let elsewhere = cache.reserve("tool", "pr/1", &ex).unwrap().unwrap();
        assert_ne!(elsewhere.path, path, "nor two repositories");
        fill(&other, 1);
        other.finish(&ex, true);
        drop(elsewhere);
        let again = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(again.path, path, "the change's next head reuses its slot");
        let busy = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_ne!(busy.path, path, "a slot has one build at a time");
        drop(busy);
        again.finish(&ex, true);
        let mut held = cache.change_slots();
        held.sort();
        assert_eq!(
            held.iter()
                .map(|s| (s.repo.as_str(), s.change.as_str()))
                .collect::<Vec<_>>(),
            [("demo", "pr/1"), ("demo", "pr/2")]
        );

        // A record from before slots were kept per change is never reused.
        let old = "20261127-090000-000001";
        fs::write(
            cache.record_path(old),
            r#"{"repo":"demo","bytes":1,"discard":false}"#,
        )
        .unwrap();
        cache.prune(&ex).unwrap();
        assert!(!cache.record_path(old).exists());
    }

    #[test]
    fn discards_oldest_idle_slots_over_budget() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let mut cache = Cache::new(dir.path(), "index".into(), 1);
        cache.limit = 10;
        let cache = Arc::new(cache);
        let a = cache.reserve("a", "pr/1", &ex).unwrap().unwrap();
        let a_path = a.path.clone();
        let a_entry = cache.index.join(&a.id).with_extension("json");
        fill(&a, 6);
        a.finish(&ex, true);
        fs::File::open(a_entry)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let b = cache.reserve("b", "pr/1", &ex).unwrap().unwrap();
        let b_path = b.path.clone();
        fill(&b, 6);
        b.finish(&ex, true);
        assert!(!Path::new(&a_path).exists());
        assert!(Path::new(&b_path).exists());

        let oversized = cache.reserve("c", "pr/1", &ex).unwrap().unwrap();
        let oversized_path = oversized.path.clone();
        fill(&oversized, 11);
        oversized.finish(&ex, true);
        assert!(!Path::new(&oversized_path).exists());
        assert!(Path::new(&b_path).exists());

        let disabled = Arc::new(Cache::new(dir.path(), "index".into(), 0));
        disabled.prune(&ex).unwrap();
        assert!(!Path::new(&b_path).exists());
        assert!(disabled.reserve("b", "pr/1", &ex).unwrap().is_none());
    }

    /// hgl-ai#1065: removal goes by last use, not by when a slot was made, and keeps the
    /// idle slots within the bound.
    #[test]
    fn the_least_recently_used_slot_goes_under_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let mut cache = Cache::new(dir.path(), "index".into(), 1);
        cache.limit = 10;
        let cache = Arc::new(cache);
        let made = |repo: &str, at: u64| {
            let lease = cache.reserve(repo, "pr/1", &ex).unwrap().unwrap();
            fill(&lease, 4);
            let (path, record) = (lease.path.clone(), cache.record_path(&lease.id));
            lease.finish(&ex, true);
            fs::File::open(record)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(at))
                .unwrap();
            path
        };
        let a = made("a", 1);
        let b = made("b", 2);
        // `a` builds again (a failed build keeps its slot too): now the most recent.
        let again = cache.reserve("a", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(again.path, a);
        again.finish(&ex, true);
        let c = cache.reserve("c", "pr/1", &ex).unwrap().unwrap();
        fill(&c, 4);
        let c_path = c.path.clone();
        c.finish(&ex, true);
        assert!(Path::new(&a).exists(), "the most recently used stays");
        assert!(!Path::new(&b).exists(), "the least recently used goes");
        assert!(Path::new(&c_path).exists());
        let kept: u64 = cache
            .entries()
            .unwrap()
            .iter()
            .filter_map(|e| e.record.as_ref().and_then(|r| r.bytes))
            .sum();
        assert!(kept <= cache.limit, "{kept} bytes kept");
    }

    #[test]
    fn failed_deletions_keep_their_size_and_a_disconnect_stops_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let mut cache = Cache::new(dir.path(), "index".into(), 1);
        cache.limit = 10;
        let ids = [
            "20261127-090000-000001",
            "20261127-090000-000002",
            "20261127-090000-000003",
        ];
        for (i, id) in ids.iter().enumerate() {
            cache.write(id, "demo", "pr/1", Some(4), false).unwrap();
            fs::File::open(cache.record_path(id))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64))
                .unwrap();
        }
        let first = cache.slot_name(ids[0]);
        assert!(matches!(
            cache.prune_idle(true, |slot| {
                assert_eq!(slot, first);
                Err(HostError::Unreachable("disconnected".into()))
            }),
            Err(HostError::Unreachable(_))
        ));
        assert!(cache.needs_retry());
        let record = |id| -> Record {
            serde_json::from_slice(&fs::read(cache.record_path(id)).unwrap()).unwrap()
        };
        assert_eq!(record(ids[0]).bytes, Some(4));
        assert!(!record(ids[0]).reusable());
        assert!(record(ids[1]).reusable());
        assert!(record(ids[2]).reusable());

        assert!(matches!(
            cache.prune_idle(false, |slot| {
                assert!(
                    cache.live.try_lock().is_ok(),
                    "deletion holds the live lock"
                );
                if slot == first {
                    Err(HostError::Failed("locked directory".into()))
                } else {
                    ex.remove_cargo_cache(&ex.cargo_cache_path(slot))
                }
            }),
            Err(HostError::Failed(_))
        ));
        assert_eq!(record(ids[0]).bytes, Some(4));
        assert!(
            !cache.record_path(ids[1]).exists(),
            "stuck bytes count toward the cap"
        );
        assert!(record(ids[2]).reusable());
        cache
            .prune_idle(true, |_| panic!("idle bytes are within the cap"))
            .unwrap();
        assert!(cache.needs_retry(), "an abandoned slot still needs cleanup");
        cache.prune(&ex).unwrap();
        assert!(!cache.needs_retry());
    }

    #[test]
    fn failed_checkout_preserves_a_warm_slot() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let cache = Arc::new(Cache::new(dir.path(), "index".into(), 1));
        let lease = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        let path = lease.path.clone();
        fill(&lease, 1);
        lease.finish(&ex, true);

        let failed = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(failed.path, path);
        let abandoned = cache.reserve("abandoned", "pr/1", &ex).unwrap().unwrap();
        fill(&abandoned, 1);
        let abandoned_path = abandoned.path.clone();
        drop(abandoned);
        failed.checkout_failed(&ex);
        assert!(
            Path::new(&abandoned_path).exists(),
            "idle bytes are within the cap"
        );
        assert_eq!(
            cache.reserve("demo", "pr/1", &ex).unwrap().unwrap().path,
            path
        );
        let cold = cache.reserve("other", "pr/1", &ex).unwrap().unwrap();
        let cold_record = cache.record_path(&cold.id);
        cold.checkout_failed(&ex);
        assert!(!cold_record.exists());
    }

    #[test]
    fn failed_checkout_prunes_newly_idle_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let mut cache = Cache::new(dir.path(), "index".into(), 1);
        cache.limit = 10;
        let cache = Arc::new(cache);
        let warm = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&warm, 6);
        let warm_path = warm.path.clone();
        warm.finish(&ex, true);
        let checkout = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(checkout.path, warm_path);

        let parallel = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&parallel, 6);
        let parallel_path = parallel.path.clone();
        let parallel_record = cache.record_path(&parallel.id);
        parallel.finish(&ex, true);
        fs::File::open(parallel_record)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(Path::new(&parallel_path).exists(), "one slot is still live");

        checkout.checkout_failed(&ex);
        assert!(Path::new(&warm_path).exists());
        assert!(
            !Path::new(&parallel_path).exists(),
            "idle bytes exceeded the cap"
        );
    }

    /// hgl-ai#1122: an outgoing and an incoming builder on one index (two `Cache`s stand
    /// for the two processes). Neither lends nor evicts a slot the other holds, and a
    /// slot the outgoing one releases is the incoming one's to reuse.
    #[test]
    fn two_processes_never_share_or_evict_a_held_slot() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let index = dir.path().join("index");
        let outgoing = Arc::new(Cache::new(&index, "test".into(), 1));
        let incoming = Arc::new(Cache::new(&index, "test".into(), 1));
        let warm = outgoing.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&warm, 1);
        let warm_path = warm.path.clone();
        warm.finish(&ex, true);

        // The outgoing builder runs a job in the warm slot (checked out: discard).
        let running = outgoing.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(running.path, warm_path);
        incoming.clean(&ex).unwrap();
        incoming.prune(&ex).unwrap();
        assert!(
            Path::new(&warm_path).exists(),
            "a held slot is never evicted"
        );
        let other = incoming.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_ne!(other.path, warm_path, "a held slot is never lent");
        fill(&other, 1);

        // The outgoing job ends while the incoming one runs: its pruning spares that slot.
        running.finish(&ex, true);
        assert!(Path::new(&other.path).exists());
        let other_path = other.path.clone();
        other.finish(&ex, true);
        assert!(Path::new(&other_path).exists());
        // Both warm and neither held now: the incoming builder may reuse each.
        let a = incoming.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        let b = incoming.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert_eq!(
            BTreeSet::from([a.path.clone(), b.path.clone()]),
            BTreeSet::from([warm_path, other_path])
        );
    }

    /// hgl-ai#1122 review r6: choosing a slot to evict holds at most three locks, however
    /// many idle slots there are, and still counts every idle slot's bytes.
    #[test]
    fn choosing_an_eviction_holds_few_locks() {
        struct Guard(std::rc::Rc<std::cell::Cell<(usize, usize)>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                let (n, peak) = self.0.get();
                self.0.set((n - 1, peak));
            }
        }
        let count = std::rc::Rc::new(std::cell::Cell::new((0usize, 0usize)));
        let entries: Vec<Entry> = (0..500)
            .map(|i| Entry {
                id: format!("20261205-1{:05}-000000", i),
                modified: SystemTime::UNIX_EPOCH,
                record: Some(Record {
                    repo: "demo".into(),
                    change: Some("pr/1".into()),
                    bytes: Some(1),
                    discard: i == 400,
                    generation: 1,
                }),
            })
            .collect();
        let probe = |_: &str| {
            let (n, peak) = count.get();
            count.set((n + 1, peak.max(n + 1)));
            Ok(Some(Guard(count.clone())))
        };
        let (e, _held) = choose_eviction(entries.iter(), &BTreeSet::new(), 10, false, probe)
            .unwrap()
            .unwrap();
        assert_eq!(e.id, entries[400].id, "the unusable slot goes first");
        assert!(count.get().1 <= 3, "peak {}", count.get().1);
        // Within the cap and nothing unusable: none; over it: the oldest.
        let usable: Vec<&Entry> = entries.iter().filter(|e| e.id != entries[400].id).collect();
        let none = choose_eviction(
            usable.iter().copied(),
            &BTreeSet::new(),
            1000,
            false,
            |_| Ok(Some(())),
        );
        assert!(none.unwrap().is_none());
        let (e, ()) = choose_eviction(usable.iter().copied(), &BTreeSet::new(), 10, true, |_| {
            Ok(Some(()))
        })
        .unwrap()
        .unwrap();
        assert_eq!(e.id, entries[0].id);
        // A slot held elsewhere neither counts nor goes.
        let held_elsewhere =
            choose_eviction(usable.iter().copied(), &BTreeSet::new(), 10, true, |id| {
                Ok((id != entries[0].id).then_some(()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(held_elsewhere.0.id, entries[1].id);
    }

    /// r16 round 4 on #1153: an incoming builder's startup cleanup read the index before
    /// the outgoing builder reserved a slot and made its directory. The slot is checked
    /// again under the index lock and kept; a slot nobody indexed or holds goes.
    #[test]
    fn startup_cleanup_keeps_a_slot_reserved_since_its_index_read() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let index = dir.path().join("index");
        let namespace = format!("lab1.{}", ex.platform());
        let outgoing = Arc::new(Cache::new(&index, namespace.clone(), 1));
        let incoming = Arc::new(Cache::new(&index, namespace, 1));
        let stale = BTreeSet::new();
        let reserved = outgoing.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&reserved, 1);
        let orphan = ex.cargo_cache_path(&incoming.slot_name("20261127-090000-000001"));
        fs::create_dir_all(&orphan).unwrap();

        incoming.remove_unindexed(&ex, &stale).unwrap();
        assert!(
            Path::new(&reserved.path).exists(),
            "a reserved slot is kept"
        );
        assert!(!Path::new(&orphan).exists(), "an orphan goes");
        assert!(!incoming.slot_lock_path("20261127-090000-000001").exists());

        // Held but not yet recorded (between the lock and the record): kept too.
        let id = "20261127-090000-000002";
        let _held = outgoing.try_slot(id).unwrap().unwrap();
        let unrecorded = ex.cargo_cache_path(&incoming.slot_name(id));
        fs::create_dir_all(&unrecorded).unwrap();
        incoming.remove_unindexed(&ex, &stale).unwrap();
        assert!(Path::new(&unrecorded).exists(), "a held slot is kept");
        reserved.finish(&ex, true);
    }

    /// hgl-ai#1250: an unindexed slot that cannot be removed fails the reconciliation, but
    /// the prune still runs, and no slot is lent until a later pass removes it.
    #[test]
    fn a_failed_reconciliation_lends_no_slot_until_a_pass_succeeds() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let cache = Arc::new(Cache::new(
            &dir.path().join("index"),
            format!("lab1.{}", ex.platform()),
            1,
        ));
        let abandoned = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&abandoned, 1);
        let abandoned_path = abandoned.path.clone();
        drop(abandoned);
        let orphan = PathBuf::from(ex.cargo_cache_path(&format!(
            "cache-old.{}-20261127-090000-000001",
            ex.platform()
        )));
        fs::create_dir_all(orphan.join("src")).unwrap();
        struct RestoreMode(PathBuf);
        impl Drop for RestoreMode {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        // The executor gives a slot's own directories their rights back (hgl-ai#1707),
        // so the directory holding the slots is what refuses here.
        let slots = orphan.parent().unwrap();
        let mode = |m| fs::set_permissions(slots, fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        let restore = RestoreMode(slots.to_path_buf());
        if fs::write(slots.join("probe"), "").is_ok() {
            // Permissions do not hold (root): nothing to test.
            return;
        }

        assert!(cache.clean(&ex).is_err());
        assert!(
            !Path::new(&abandoned_path).join("artifact").exists(),
            "the prune ran although the reconciliation failed"
        );
        assert!(cache.reserve("demo", "pr/1", &ex).unwrap().is_none());
        // A warm slot stays indexed but is not advertised while none is lent (r6 on #1251).
        let warm = ChangeSlot {
            repo: "demo".into(),
            change: "pr/2".into(),
        };
        let id = "20261127-090000-000002";
        cache
            .write(id, &warm.repo, &warm.change, Some(1), false)
            .unwrap();
        assert!(cache.change_slots().is_empty(), "advertised while not lent");

        drop(restore);
        cache.clean(&ex).unwrap();
        assert!(!orphan.exists());
        assert_eq!(
            cache.change_slots(),
            [warm],
            "advertised again once reconciled"
        );
        let lent = cache.reserve("demo", "pr/1", &ex).unwrap();
        assert!(lent.is_some(), "lent again once reconciled");
    }

    /// BUILD-19: a takeover that replaces the roots discards every warm slot no live
    /// process holds; the startup cleanup deletes them, and the change's next build gets
    /// a new slot. A slot another process holds (an outgoing builder's) stays.
    #[test]
    fn a_replacing_takeover_discards_every_unheld_slot() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let index = dir.path().join("index");
        let namespace = format!("host.{}", ex.platform());
        let cache = Arc::new(Cache::new(&index, namespace.clone(), 1));
        let warm = cache.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&warm, 1);
        let warm_path = warm.path.clone();
        warm.finish(&ex, true);
        let outgoing = Arc::new(Cache::new(&index, namespace.clone(), 1));
        let held = outgoing.reserve("demo", "pr/2", &ex).unwrap().unwrap();
        fill(&held, 1);

        let successor = Arc::new(Cache::new(&index, namespace.clone(), 1));
        assert_eq!(successor.discard_unheld().unwrap(), 1);
        successor.clean(&ex).unwrap();
        assert!(
            !Path::new(&warm_path).exists(),
            "a replaced slot is deleted"
        );
        assert!(Path::new(&held.path).exists(), "a held slot is left alone");
        let next = successor.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert!(!next.warm());
        assert_ne!(next.path, warm_path, "the change builds in a new slot");
        drop(next);
        held.finish(&ex, true);
    }

    /// hgl-ai#778 r3 F2: an outgoing builder's slot, released after a successor's
    /// takeover replaced the roots, is of the former generation: never lent warm, and
    /// evicted once released.
    #[test]
    fn a_slot_released_into_a_former_generation_is_not_lent() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let index = dir.path().join("index");
        let namespace = format!("host.{}", ex.platform());
        let outgoing = Arc::new(Cache::new(&index, namespace.clone(), 1));
        let held = outgoing.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        fill(&held, 1);
        let old_path = held.path.clone();
        let successor = Arc::new(Cache::new(&index, namespace.clone(), 1));
        successor.set_generation(2);
        assert_eq!(successor.discard_unheld().unwrap(), 0, "held: left alone");
        // The outgoing build ends and keeps its slot, in its own generation.
        held.finish(&ex, true);
        assert!(successor.change_slots().is_empty(), "not advertised");
        let next = successor.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert!(!next.warm());
        assert_ne!(next.path, old_path, "not lent");
        successor.prune(&ex).unwrap();
        assert!(!Path::new(&old_path).exists(), "evicted once unheld");
        fill(&next, 1);
        let new_path = next.path.clone();
        next.finish(&ex, true);
        let again = successor.reserve("demo", "pr/1", &ex).unwrap().unwrap();
        assert!(
            again.warm() && again.path == new_path,
            "its own generation's is lent"
        );
    }

    #[test]
    fn startup_removes_unindexed_slots_even_with_caching_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let ex = executor(dir.path());
        let cache = Cache::new(dir.path(), format!("new.{}", ex.platform()), 0);
        let old = ex.cargo_cache_path(&format!(
            "cache-old-name.{}-20261127-090000-000001",
            ex.platform()
        ));
        let other = ex.cargo_cache_path("cache-unmanaged");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&other).unwrap();
        cache.clean(&ex).unwrap();
        assert!(!Path::new(&old).exists());
        assert!(Path::new(&other).exists());
    }
}
