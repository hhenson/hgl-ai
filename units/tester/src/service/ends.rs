//! An end that reaches a run of the other tester of this host in a roll (hgl-ai#7289).
//! `ending` in the record of the run says that it is to end. Any tester looks for that before
//! it starts the run or saves a result, and the write itself makes an earlier write of a
//! result that is still under way fail. `doc.tester.end.RUN` then wakes the tester that has
//! the run, which watches for it once it has given the work up. It goes once the run has its
//! final record.
//!
//! The fence of a task orders all testers of the host: a closure, a new opening and an
//! end on one side, the start of a step and the save of a result on the other.
use super::*;
use crate::lock::FileLock;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// In the record of a run: who ends it.
const ENDING: &str = "ending";
const ENDS: &str = "doc.tester.end.";
/// Before the digest of the task in the name of its lock file, beside those of the runs.
const FENCE: &str = ".task-";

/// The lock of a task. The file goes with it.
pub(super) struct Fence {
    path: PathBuf,
    lock: FileLock,
}

impl Drop for Fence {
    fn drop(&mut self) {
        // While it is held: whoever has the file open finds that it is gone, and looks again.
        if self.lock.is_at(&self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// What the fence of `r` is for: its task, or the run alone where it has none.
fn fenced_by(r: &Value) -> Value {
    task(r).unwrap_or_else(|| r["id"].clone())
}

/// Remove the lock files that a kill left.
pub(super) fn sweep(dir: &Path) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(FENCE)
            && let path = entry.path()
            && let Some(lock) = FileLock::try_lock_existing(&path)?
        {
            drop(Fence { path, lock });
        }
    }
    Ok(())
}

/// Whether the run `r` is to end.
pub(super) fn asked(r: &Value) -> bool {
    !r[ENDING].is_null()
}

/// The run `id` has its final record, so nobody has to end it any more.
pub(super) async fn clear(h: &dyn Hub, id: &str) -> Result<()> {
    let Some(d) = h.doc_get(&format!("{ENDS}{id}")).await? else {
        return Ok(());
    };
    match h.doc_delete(&d.name, d.revision).await {
        // Another tester did it.
        Ok(()) | Err(HubError::Conflict { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Remove what is left of ends whose runs have their final record: a tester from before
/// hgl-ai#7289 does not do it for its own.
pub(super) async fn clear_left(h: &dyn Hub) -> Result<()> {
    for name in h.doc_keys(ENDS).await? {
        let id = name.strip_prefix(ENDS).unwrap_or(&name);
        let run = h.doc_get(&key(id)).await?;
        if run.is_some_and(|d| !pending(&d.value)) {
            clear(h, id).await?;
        }
    }
    Ok(())
}

impl Worker {
    /// The fence of the task `of`. Take it before `intake`, and never wait for a run with it.
    pub(super) async fn fence(&self, of: &Value) -> Result<Fence> {
        let name = hex::encode(Sha256::digest(of.to_string()));
        let path = self.lane.live.dir().join(format!("{FENCE}{name}"));
        loop {
            let lock = match FileLock::try_lock(&path)? {
                Some(lock) => lock,
                None => FileLock::wait(path.clone()).await?,
            };
            // Else its last holder removed the file that this one had open.
            if lock.is_at(&path) {
                return Ok(Fence { path, lock });
            }
        }
    }

    pub(super) async fn fence_run(&self, r: &Value) -> Result<Fence> {
        self.fence(&fenced_by(r)).await
    }

    /// Ask the tester that has the run `id` to end it. The caller holds its fence. A run
    /// that has its result keeps it.
    async fn ask_end(&self, h: &dyn Hub, id: &str, by: &str) -> Result<()> {
        let d = amend(h, id, |r| {
            let owed = pending(r) && self.owns(r) && !asked(r);
            if owed {
                r[ENDING] = by.into();
            }
            Ok(owed)
        })
        .await?;
        if !pending(&d.value) || !self.owns(&d.value) {
            return Ok(());
        }
        let ask = json!({"id":id,"by":by});
        match h.doc_create(&format!("{ENDS}{id}"), ask).await {
            Ok(_) | Err(HubError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The same for the lander's `cancel`, which waits for nothing.
    pub(super) async fn cancel_beside(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let _fence = self.fence_run(r).await?;
        self.ask_end(h, field(r, "id")?, "cancel").await
    }

    /// The task of the run `id`, which an earlier tester has, is over. The caller holds
    /// the fence of the task. The mark holds also once the task is open again.
    pub(super) async fn close_beside(&self, h: &dyn Hub, id: &str) -> Result<()> {
        if self.owns(&get(h, id).await?.value) {
            publish::mark(h, id, "closed").await?;
            self.ask_end(h, id, "closed").await?;
        }
        Ok(())
    }

    /// `override end`, by the request `m`, of a run that an earlier tester has. True: that
    /// one still has to end it. The kit then gives the request again.
    pub(super) async fn end_waits(&self, h: &dyn Hub, m: &Message) -> Result<bool> {
        let id = field(&m.body["item"], "id")?;
        if !self.is_beside(id) {
            return Ok(false);
        }
        retry_unreachable(h, id, || async {
            let r = get(h, id).await?.value;
            if !pending(&r) || !self.owns(&r) {
                return Ok(false);
            }
            // What it was before this request, for the answer that comes later.
            override_before(h, &m.env.id, &r).await?;
            let _fence = self.fence_run(&r).await?;
            self.ask_end(h, id, &m.env.id).await?;
            Ok(pending(&get(h, id).await?.value))
        })
        .await
    }

    /// From now on another tester takes the requests and events. End each run that is left
    /// here once that one asks for it.
    pub(super) fn watch_ends(&self, h: &Bus) {
        for (id, (cancel, mut done)) in self.active.lock().unwrap().clone() {
            let h = h.clone();
            self.finishing.lock().unwrap().spawn(async move {
                let ended = async {
                    while let Err(e) = visible_run(h.as_ref(), &format!("{ENDS}{id}")).await {
                        tracing::warn!(%id, %e, "looking again for an end");
                        beside::pause(h.clock().as_ref()).await;
                    }
                };
                tokio::select! {
                    _ = done.wait_for(|done| *done) => {}
                    () = ended => {
                        tracing::info!(%id, "the next tester ends this run");
                        cancel.cancel();
                    }
                }
            });
        }
    }

    /// Have each step of the run `r` look, just before it starts, whether the run goes on.
    pub(super) fn guard_launches(&self, h: &Bus, r: &Value, cancel: &Cancel) {
        let (worker, h, r) = (self.clone(), h.clone(), r.clone());
        let runtime = tokio::runtime::Handle::current();
        cancel.set_permit(move |step| {
            let permit = runtime.block_on(worker.launch_permit(h.as_ref(), &r, step))?;
            Some(Box::new(permit) as crate::exec::Permitted)
        });
    }

    /// The fence of the run `r`, to be held until the step can be stopped. `None`: the run
    /// is over, or `step` is stopped. While the hub does not say which, the step waits.
    pub(super) async fn launch_permit(
        &self,
        h: &dyn Hub,
        r: &Value,
        step: &Cancel,
    ) -> Option<Fence> {
        let look = || async {
            let fence = self.fence_run(r).await?;
            // Until this tester gives the work up, each end comes through this process.
            let goes_on = !*self.stop.borrow() || self.goes_on(h, r).await?;
            Ok(Some(goes_on.then_some(fence)))
        };
        let permit = async {
            match look().await {
                Ok(permit) => permit.flatten(),
                Err(e) => {
                    let id = r["id"].as_str().unwrap_or_default();
                    tracing::warn!(%id, %e, "a step waits: does its run go on?");
                    let clock = h.clock();
                    let start = clock.now();
                    retry_on_clock(clock, start, id, std::future::pending(), look).await
                }
            }
        };
        tokio::select! {
            biased;
            () = cancelled(step) => None,
            permit = permit => permit,
        }
    }

    async fn goes_on(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let id = field(r, "id")?;
        let now = get(h, id).await?.value;
        if !pending(&now) || !self.current(&now) || now["closed"] == true || asked(&now) {
            return Ok(false);
        }
        match task(r) {
            Some(t) => Ok(!closing::is_closed(h, &t).await?),
            None => Ok(true),
        }
    }
}
