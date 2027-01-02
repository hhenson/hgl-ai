//! An end that reaches a run of the other tester of this host in a roll (hgl-ai#7289).
//! `ending` in the record of the run says that it is to end. Any tester looks for that before
//! it starts the run or saves a result, and the write itself makes an earlier write of a
//! result that is still under way fail. `doc.tester.end.RUN` then wakes the tester that has
//! the run, which watches for it once it has given the work up. It goes once the run has its
//! final record.
//!
//! The fence of a task orders a closure, a new opening and an end with the save of a result,
//! for all testers of the host. The steps of a run have a lock of their own, `.launch-RUN`, so
//! that they wait for nothing but an end of this run. An end holds it alone while it leaves
//! `.end-RUN` and writes to the hub. That file says that the write may have reached the hub, or
//! may still do so. An end that the hub refused for certain takes it away again.
//!
//! No step starts while the file is there or the lock is taken. It gives its cap back, which has
//! no time for the hub, and settles the matter before it asks for another: it reads the run, and
//! if that goes on writes it anew, so that the hub refuses what is still under way, and then
//! removes the file.
use super::*;
use crate::lock::FileLock;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// In the record of a run: who ends it.
const ENDING: &str = "ending";
const ENDS: &str = "doc.tester.end.";
/// Before the digest of the task in the name of its lock file, beside those of the runs.
const FENCE: &str = ".task-";
/// Before the ID of a run in the name of the lock that the start of its steps takes.
const LAUNCH: &str = ".launch-";
/// Before the ID of a run whose end is on the hub or can still get there.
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

/// Remove the lock files that a kill left, and those of runs that are not in `held`.
pub(super) fn sweep(dir: &Path, held: &BTreeSet<String>) -> std::io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let of_run = name
            .strip_prefix(ENDED)
            .or(name.strip_prefix(LAUNCH))
            .or(name.strip_prefix(crate::live::BESIDE))
            .or(name.strip_prefix(crate::live::DONE));
        if let Some(id) = of_run {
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

/// Tell the tester that has the run `id` that it is to end. That one can finish while this
/// writes, and then nobody else removes the document.
///
/// This writes also where the run is over by now: an earlier try without an answer can still
/// reach the hub, which refuses it only once the name was written and removed after it.
async fn wake(h: &dyn Hub, id: &str, by: &str) -> Result<()> {
    let ask = json!({"id":id,"by":by});
    match h.doc_create(&format!("{ENDS}{id}"), ask).await {
        Ok(_) | Err(HubError::Conflict { .. }) => {}
        Err(e) => return Err(e.into()),
    }
    match pending(&get(h, id).await?.value) {
        true => Ok(()),
        false => clear(h, id).await,
    }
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
        let Some(lock) = FileLock::try_shared(&self.worker.launch_file(&self.id))? else {
            return Ok(None);
        };
        let ends = self.worker.may_end(&self.id)?;
        Ok((!ends).then(|| Box::new(lock) as Box<dyn Send>))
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
    /// The caller holds its fence. A run that has its result keeps it. Whether it has to end.
    async fn ask_end(&self, h: &dyn Hub, id: &str, by: &str, closed: bool) -> Result<bool> {
        let r = get(h, id).await?.value;
        if !self.owns(&r) {
            return Ok(false);
        }
        // What stands needs nothing that can fail.
        if pending(&r) && asked(&r) && (!closed || r["closed"] == true) {
            self.tell(h, id, by).await;
            return Ok(true);
        }
        // Held until the hub has answered, so that no step starts in between.
        let launches = match pending(&r) {
            true => Some(
                self.stop_launches(id)
                    .await
                    .context("cannot stop its steps")?,
            ),
            false => None,
        };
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
        .await;
        let ends = match &d {
            Ok(d) => pending(&d.value) && self.owns(&d.value),
            // This write can still reach the hub.
            Err(e) => unreachable(e),
        };
        if let Some((_lock, true)) = &launches
            && !ends
            && let Err(e) = std::fs::remove_file(self.end_file(id))
        {
            tracing::warn!(%id, %e, "its next step asks the hub first");
        }
        drop(launches);
        d?;
        if ends {
            self.tell(h, id, by).await;
        }
        Ok(ends)
    }

    /// The run `id` ends from here on, also if nobody is woken yet.
    async fn tell(&self, h: &dyn Hub, id: &str, by: &str) {
        if let Err(e) = wake(h, id, by).await {
            tracing::warn!(%id, %e, "the other tester hears of this end later");
            self.wake_later(id.into(), by.into());
        }
    }

    /// Wake the tester that has the run `id` until it is done, once for all who ask for it.
    /// The next start goes on with it where this one ends before.
    pub(super) fn wake_later(&self, id: String, by: String) {
        let Some(h) = self.serving.lock().unwrap().clone() else {
            return;
        };
        if !self.waking.lock().unwrap().insert(id.clone()) {
            return;
        }
        let waking = self.waking.clone();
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
            waking.lock().unwrap().remove(&id);
        });
    }

    fn end_file(&self, id: &str) -> PathBuf {
        self.lane.live.dir().join(format!("{ENDED}{id}"))
    }

    pub(super) fn launch_file(&self, id: &str) -> PathBuf {
        self.lane.live.dir().join(format!("{LAUNCH}{id}"))
    }

    /// Whether an end of the run `id` is on the hub or can still get there.
    fn may_end(&self, id: &str) -> std::io::Result<bool> {
        self.end_file(id).try_exists()
    }

    /// No step of the run `id` starts from now on, until one has settled what comes of this.
    /// Nor is it settled while the lock is held. Whether no earlier end is open.
    async fn stop_launches(&self, id: &str) -> std::io::Result<(FileLock, bool)> {
        let path = self.launch_file(id);
        let lock = match FileLock::try_lock(&path)? {
            Some(lock) => lock,
            None => FileLock::wait(path).await?,
        };
        let first = !self.may_end(id)?;
        std::fs::write(self.end_file(id), b"")?;
        Ok((lock, first))
    }

    /// The run `id` has its final record, and none of its steps is left here.
    pub(super) async fn forget_end(&self, h: &dyn Hub, id: &str) -> Result<()> {
        for file in [self.end_file(id), self.launch_file(id)] {
            if let Err(e) = std::fs::remove_file(file)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%id, %e, "a file of its steps is left for the next start");
            }
        }
        clear(h, id).await
    }

    /// The same for the lander's `cancel`.
    pub(super) async fn cancel_beside(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let _fence = self.fence_run(r).await?;
        self.ask_end(h, field(r, "id")?, "cancel", false)
            .await
            .map(drop)
    }

    /// Whether the end of the run `id` may be on the hub, or get there, although it failed
    /// with `e`.
    pub(super) fn may_stand(&self, id: &str, e: &anyhow::Error) -> bool {
        unreachable(e) || self.may_end(id).unwrap_or(true)
    }

    /// The task of the run `id`, which an earlier tester has, is over. The caller holds
    /// the fence of the task. The mark holds also once the task is open again.
    pub(super) async fn close_beside(&self, h: &dyn Hub, id: &str) -> Result<()> {
        self.ask_end(h, id, "closed", true).await.map(drop)
    }

    /// `override end`, by the request `m`, of a run that an earlier tester has. True: that
    /// one still has to end it. The kit then gives the request again.
    pub(super) async fn end_waits(&self, h: &dyn Hub, m: &Message) -> Result<bool> {
        let id = field(&m.body["item"], "id")?;
        if !self.is_beside(id) {
            return Ok(false);
        }
        let waits = retry_unreachable(h, id, || async {
            let r = get(h, id).await?.value;
            if !pending(&r) || !self.owns(&r) {
                return Ok(false);
            }
            // This request has done its part, and nothing may refuse it any more.
            if r[ENDING] == m.env.id {
                self.tell(h, id, &m.env.id).await;
                return Ok(true);
            }
            // What it was before this request, for the answer that comes later.
            override_before(h, &m.env.id, &r).await?;
            let _fence = self.fence_run(&r).await?;
            // No other read after it: one that fails would refuse an end that stands.
            self.ask_end(h, id, &m.env.id, false).await
        })
        .await;
        match waits {
            // An end can be on the hub, this one or another, so this is no refusal yet.
            Err(e) if self.may_stand(id, &e) => {
                tracing::warn!(%id, %e, "it is not known yet whether this run ends");
                Ok(true)
            }
            known => known,
        }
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
        let clock = h.clock();
        let start = clock.now();
        let look = || async { self.look(h, r).await.map(Some) };
        let goes_on = async {
            match look().await {
                Ok(goes_on) => goes_on.unwrap_or(false),
                Err(e) => {
                    let id = r["id"].as_str().unwrap_or_default();
                    tracing::warn!(%id, %e, "a step waits: does its run go on?");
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

    async fn look(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        let id = field(r, "id")?;
        let path = self.launch_file(id);
        // The steps of this run hold it together. An end, or what settles one, has it alone.
        let ends = FileLock::try_shared(&path)?.is_none() || self.may_end(id)?;
        if ends {
            let _lock = FileLock::wait(path).await?;
            if self.may_end(id)? {
                return self.settle_end(h, r, id).await;
            }
        }
        // Until this tester gives the work up, each end comes through this process.
        if !*self.stop.borrow() {
            return Ok(true);
        }
        let now = get(h, id).await?.value;
        Ok(self.goes_on(&now) && self.is_wanted(h, r).await?)
    }

    /// Find out what came of an end of the run `r`. The caller holds the lock of its steps.
    async fn settle_end(&self, h: &dyn Hub, r: &Value, id: &str) -> Result<bool> {
        // The same value again: a write that got no answer is of an earlier revision, so the
        // hub has it by now, which this finds, or refuses it from here on.
        let now = amend(h, id, |now| Ok(self.goes_on(now))).await?.value;
        let goes_on = self.goes_on(&now) && self.is_wanted(h, r).await?;
        if goes_on {
            std::fs::remove_file(self.end_file(id))?;
        }
        Ok(goes_on)
    }

    fn goes_on(&self, now: &Value) -> bool {
        pending(now) && self.current(now) && now["closed"] != true && !asked(now)
    }

    /// Whether the task of `r` is open and the lander has saved no reason to cancel the run.
    async fn is_wanted(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        if cancel::reason(h, r).await?.is_some() {
            return Ok(false);
        }
        match task(r) {
            Some(t) => Ok(!closing::is_closed(h, &t).await?),
            None => Ok(true),
        }
    }
}
