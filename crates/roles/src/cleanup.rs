//! Closed-issue checks and clean-only worktree removal for the host report.

use std::fmt::Write as _;
use std::path::Path;

use hgl_ai_tree::IsClosed;
use hgl_ai_tree::clean::Clean;
use hgl_ai_tree::stale::human_bytes;
use tokio::sync::watch;

use hgl_ai_bridge::lock::{FileLock, Purpose, TurnLock};
use hgl_ai_bridge::{Bridge, BusApi};
use hgl_ai_proto::Seat;

use crate::Service;

pub(crate) async fn stop_tree_runs<B: BusApi>(
    host: &Bridge<B>,
    seat: &Seat,
    tree: &Path,
) -> Result<(), String> {
    if let Some(bus) = host.bus().jetstream_hub() {
        hgl_ai_build::orphan::stop_tree_runs(bus, host.config(), seat, tree)
            .await
            .map_err(|e| format!("closing local build records: {e}"))?;
    }
    Ok(())
}

/// Keep this guard through the removal and any preceding reconciliation.
pub(crate) async fn removal_lock(
    root: &Path,
    dir: &Path,
    grace: std::time::Duration,
) -> Result<FileLock, String> {
    match FileLock::turn(root, dir, Purpose::Reap(grace)).await {
        Ok(TurnLock::Taken(guard)) => Ok(guard),
        Ok(TurnLock::Busy(why)) => Err(format!("turn lock: {why}")),
        Err(e) => Err(format!("checking the turn lock: {e}")),
    }
}

/// Look up closed work only while the report is still running.
pub(crate) fn issue_closed(
    closed: &dyn IsClosed,
    stopped: Option<&watch::Receiver<bool>>,
    repo: &str,
    issue: u64,
    pr: bool,
) -> Option<bool> {
    if stopped.is_some_and(|stop| *stop.borrow()) {
        return None;
    }
    closed.is_closed(repo, issue, pr)
}

impl Service {
    /// The clean-only removal (hgl-ai#538, PROTO-25): each listed tree of a seat this bridge
    /// serves, judged and removed under its turn lock, taken by
    /// [`FileLock::try_turn`] and held by the blocking jobs themselves until the
    /// directory is gone; [`hgl_ai_tree::Trees::remove_if_clean`] decides. A directory whose
    /// clean removal stopped (its record in place of `task.json`) is resumed through the same
    /// gates ([`hgl_ai_tree::Trees::resume_clean`]). Only once the checkout is gone is the
    /// tree deregistered, and only while the registry holds its record; then the directory
    /// goes ([`hgl_ai_tree::Trees::finish_removal`]). Any lock or read failure keeps it.
    pub(crate) async fn remove_clean<B: BusApi>(
        &self,
        host: &Bridge<B>,
        list: &[hgl_ai_tree::LocalTree],
        body: &mut String,
    ) {
        let served = host.served_seats();
        let (mut removed, mut kept) = (Vec::new(), Vec::new());
        for t in list.iter().filter(|t| served.contains(&t.record.seat)) {
            let key = t.record.key();
            let stopped = t.file.is_none();
            if stopped
                && std::fs::symlink_metadata(t.dir.join(hgl_ai_tree::clean::CLEANING_FILE)).is_err()
            {
                continue;
            }
            let guard = match FileLock::try_turn(self.trees.layout().root(), &t.dir) {
                Ok(Some(g)) => g,
                Ok(None) => continue,
                Err(e) => {
                    kept.push(format!("- {key}: turn lock: {e}"));
                    continue;
                }
            };
            if let Err(why) = stop_tree_runs(host, &t.record.seat, &t.dir).await {
                kept.push(format!("- {key}: {why}"));
                continue;
            }
            let (trees, pr, dir, listed) = (
                self.trees.clone(),
                self.deps.pr.clone(),
                t.dir.clone(),
                t.file.clone(),
            );
            // The guard moves into the job: a cancelled report cannot release it while the
            // removal runs.
            let res = tokio::task::spawn_blocking(move || {
                let r = match &listed {
                    Some(l) => trees.remove_if_clean(&dir, l, pr.as_ref()),
                    None => trees.resume_clean(&dir, pr.as_ref()),
                };
                (guard, r)
            })
            .await;
            let (guard, rm, record) = match res {
                Ok((g, Ok(Clean::Removed(rm, record)))) => (g, rm, record),
                Ok((_, Ok(Clean::Kept(why)))) => {
                    kept.push(format!("- {key}: {why}"));
                    continue;
                }
                Ok((_, Err(e))) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
                Err(e) => {
                    kept.push(format!("- {key}: {e}"));
                    continue;
                }
            };
            // The record removed is this directory's own (its key the listed one).
            let rec = self.trees.record(&t.dir, &record, 0);
            if rec.key() != key {
                kept.push(format!("- {key}: removed; its record names {}", rec.key()));
                continue;
            }
            // The clean removal record is still present, so a failure here
            // can resume before deregistration and the final directory rename.
            if let Err(e) = guard.clear() {
                kept.push(format!("- {key}: clearing the turn prompt: {e}"));
                continue;
            }
            // Deregistered only while the registry holds this tree's record: a tree made
            // anew at the key keeps its own. A failure leaves the record and the directory
            // for the next pass.
            let _reg = host.registry_lock(&key).await;
            let _file_lock =
                match hgl_ai_bridge::lock::FileLock::registry(self.trees.layout().root(), &key)
                    .await
                {
                    Ok(held) => held,
                    Err(e) => {
                        kept.push(format!("- {key}: removed; locking its registry entry: {e}"));
                        continue;
                    }
                };
            if let Err(e) = host.bus().tree_del_of(&rec).await {
                kept.push(format!("- {key}: removed; still registered: {e}"));
                continue;
            }
            let (trees, dir) = (self.trees.clone(), t.dir.clone());
            let res = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                trees
                    .finish_removal(&dir, &record)
                    .map_err(|e| e.to_string())
            })
            .await;
            match res {
                Ok(Ok(None)) => removed.push(format!("- {key} ({})", human_bytes(rm.freed_bytes))),
                Ok(Ok(Some(why))) => kept.push(format!("- {key}: removed; {why}")),
                Ok(Err(e)) => kept.push(format!("- {key}: finishing the removal: {e}")),
                Err(e) => kept.push(format!("- {key}: finishing the removal: {e}")),
            }
        }
        if !removed.is_empty() {
            let _ = writeln!(body, "Removed, merged and clean:\n{}", removed.join("\n"));
        }
        if !kept.is_empty() {
            let _ = writeln!(body, "Kept:\n{}", kept.join("\n"));
        }
    }
}
