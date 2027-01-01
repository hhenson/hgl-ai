//! An end that reaches a run of the other tester of this host in a roll (hgl-ai#7289).
//! `ending` in the record of the run says that it is to end. Any tester looks for that before
//! it starts the run or saves a result, and the write itself makes an earlier write of a
//! result that is still under way fail. `doc.tester.end.RUN` then wakes the tester that has
//! the run, which watches for it once it has given the work up. It goes once the run has its
//! final record.
//!
//! The fence of a task orders a closure, a new opening and an end with the save of a result,
//! for all testers of the host. It can be held while the hub is slow, so the start of a step
//! has a lock of its own, `.launch`, which nobody holds for long. Under it an end leaves
//! `.end-RUN`, before it writes to the hub, and a step starts only where that is not there.
use super::*;
use crate::lock::FileLock;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// In the record of a run: who ends it.
const ENDING: &str = "ending";
const ENDS: &str = "doc.tester.end.";
/// Before the digest of the task in the name of its lock file, beside those of the runs.
const FENCE: &str = ".task-";
const LAUNCH: &str = ".launch";
/// Before the ID of a run that may start no step any more.
const ENDED: &str = ".end-";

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

/// Remove the lock files that a kill left, and the marks of runs that are not in `held`.
pub(super) fn sweep(dir: &Path, held: &BTreeSet<String>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(id) = name.strip_prefix(ENDED) {
            if !held.contains(id) {
                std::fs::remove_file(entry.path())?;
            }
        } else if name.starts_with(FENCE)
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

/// Tell the tester that has the run `id`, if its record still says that it is to end. That
/// one can finish while this writes, and then nobody else removes the document.
async fn wake(h: &dyn Hub, id: &str, by: &str) -> Result<()> {
    if pending(&get(h, id).await?.value) {
        let ask = json!({"id":id,"by":by});
        match h.doc_create(&format!("{ENDS}{id}"), ask).await {
            Ok(_) | Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e.into()),
        }
        if pending(&get(h, id).await?.value) {
            return Ok(());
        }
    }
    clear(h, id).await
}

/// How the steps of a run ask whether they may start.
struct Steps {
    worker: Worker,
    h: Bus,
    r: Value,
    id: String,
    runtime: tokio::runtime::Handle,
}

impl crate::exec::Launches for Steps {
    fn goes_on(&self, step: &Cancel) -> bool {
        let look = self.worker.may_start(self.h.as_ref(), &self.r, step);
        self.runtime.block_on(look)
    }
    fn hold(&self) -> std::io::Result<Option<Box<dyn Send>>> {
        let held = self.worker.hold_launch(&self.id)?;
        Ok(held.map(|lock| Box::new(lock) as Box<dyn Send>))
    }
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

    /// Ask the tester that has the run `id` to end it, where `closed` as its task is over.
    /// The caller holds its fence. A run that has its result keeps it.
    async fn ask_end(&self, h: &dyn Hub, id: &str, by: &str, closed: bool) -> Result<()> {
        let r = get(h, id).await?.value;
        if !self.owns(&r) {
            return Ok(());
        }
        // First, so that no step starts once the end is on the hub, whatever stops this
        // tester in between. Where it fails nothing has ended, and the caller is told.
        if pending(&r) {
            let stopped = self.stop_launches(id).await;
            stopped.context("cannot keep the steps of this run from starting")?;
        }
        let d = amend(h, id, |r| {
            let close = closed && self.owns(r) && r["closed"] != true;
            if close {
                r["closed"] = true.into();
            }
            let end = pending(r) && self.owns(r) && !asked(r);
            if end {
                r[ENDING] = by.into();
            }
            Ok(close || end)
        })
        .await?;
        if !pending(&d.value) || !self.owns(&d.value) {
            return Ok(());
        }
        // From here on the run ends, also if nobody is woken yet.
        if let Err(e) = wake(h, id, by).await {
            tracing::warn!(%id, %e, "the other tester hears of this end later");
            self.wake_later(id.into(), by.into());
        }
        Ok(())
    }

    /// Wake the tester that has the run `id` until it is done. The next start goes on with
    /// it where this one ends before.
    pub(super) fn wake_later(&self, id: String, by: String) {
        let Some(h) = self.serving.lock().unwrap().clone() else {
            return;
        };
        let mut stop = self.stop.subscribe();
        let clock = h.clock();
        let start = clock.now();
        self.retries.lock().unwrap().spawn(async move {
            let stopped = async {
                let _ = stop.wait_for(|s| *s).await;
            };
            retry_on_clock(clock, start, &id, stopped, || async {
                wake(h.as_ref(), &id, &by).await.map(Some)
            })
            .await;
        });
    }

    fn end_file(&self, id: &str) -> PathBuf {
        self.lane.live.dir().join(format!("{ENDED}{id}"))
    }

    /// No step of the run `id` starts on this host from now on.
    async fn stop_launches(&self, id: &str) -> std::io::Result<()> {
        let path = self.lane.live.dir().join(LAUNCH);
        let _lock = match FileLock::try_lock(&path)? {
            Some(lock) => lock,
            None => FileLock::wait(path).await?,
        };
        std::fs::write(self.end_file(id), b"")
    }

    /// Hold off [`Self::stop_launches`] while a step of the run `id` starts. `None`: it
    /// may not start.
    pub(super) fn hold_launch(&self, id: &str) -> std::io::Result<Option<FileLock>> {
        let lock = FileLock::lock(&self.lane.live.dir().join(LAUNCH))?;
        Ok((!self.end_file(id).try_exists()?).then_some(lock))
    }

    /// The run `id` has its final record, and none of its steps is left here.
    pub(super) async fn forget_end(&self, h: &dyn Hub, id: &str) -> Result<()> {
        if let Err(e) = std::fs::remove_file(self.end_file(id))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%id, %e, "the mark of an end is left for the next start");
        }
        clear(h, id).await
    }

    /// The same for the lander's `cancel`, which is sent once. So a write without an answer
    /// is tried again here, and the fence is free meanwhile.
    pub(super) async fn cancel_beside(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let id = field(r, "id")?;
        retry_unreachable(h, id, || async {
            let _fence = self.fence_run(r).await?;
            self.ask_end(h, id, "cancel", false).await
        })
        .await
    }

    /// The task of the run `id`, which an earlier tester has, is over. The caller holds
    /// the fence of the task. The mark holds also once the task is open again.
    pub(super) async fn close_beside(&self, h: &dyn Hub, id: &str) -> Result<()> {
        self.ask_end(h, id, "closed", true).await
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
            self.ask_end(h, id, &m.env.id, false).await?;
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

    /// Have each step of the run `r` look, before it starts, whether the run goes on.
    pub(super) fn guard_launches(&self, h: &Bus, r: &Value, cancel: &Cancel) -> Result<()> {
        cancel.set_launches(Steps {
            worker: self.clone(),
            h: h.clone(),
            r: r.clone(),
            id: field(r, "id")?.into(),
            runtime: tokio::runtime::Handle::current(),
        });
        Ok(())
    }

    /// Whether the run `r` goes on. False too where `step` is stopped. While the hub does not
    /// say, this waits.
    pub(super) async fn may_start(&self, h: &dyn Hub, r: &Value, step: &Cancel) -> bool {
        // Until this tester gives the work up, each end comes through this process.
        let look = || async { Ok(Some(!*self.stop.borrow() || self.goes_on(h, r).await?)) };
        let goes_on = async {
            match look().await {
                Ok(goes_on) => goes_on.unwrap_or(false),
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
            () = cancelled(step) => false,
            goes_on = goes_on => goes_on,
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
