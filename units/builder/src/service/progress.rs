//! A driver's snapshots include internal admission changes. Publish
//! only the transitions visible to a reader following a build.
use super::*;
use crate::build::StepStatus;
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;

#[derive(Default)]
struct ProgressRate {
    ordinary: VecDeque<Instant>,
}

impl ProgressRate {
    fn allows(&mut self, now: Instant, limit: usize) -> bool {
        while self
            .ordinary
            .front()
            .is_some_and(|sent| now - *sent >= Duration::from_secs(60))
        {
            self.ordinary.pop_front();
        }
        if self.ordinary.len() >= limit {
            return false;
        }
        self.ordinary.push_back(now);
        true
    }
}

fn steps_done(summary: &Summary) -> usize {
    summary
        .steps
        .iter()
        .filter(|step| step.status != StepStatus::Running)
        .count()
}

#[derive(Default)]
struct Updates {
    running: BTreeSet<String>,
    observed: Option<usize>,
    announced: Option<usize>,
    rate: ProgressRate,
    seq: u64,
}

struct Update {
    done: usize,
    started: Vec<String>,
    changed: bool,
}

impl Updates {
    fn observe(&mut self, summary: &Summary, packing: bool) -> Update {
        let done = steps_done(summary);
        let running: BTreeSet<_> = summary
            .steps
            .iter()
            .filter(|row| row.status == StepStatus::Running)
            .map(|row| row.name.clone())
            .collect();
        let mut started: Vec<_> = running.difference(&self.running).cloned().collect();
        if packing && !running.contains("pack") {
            started.push("pack".into());
        }
        self.running = running;
        let changed = self.observed.replace(done) != Some(done) || !started.is_empty();
        Update {
            done,
            started,
            changed,
        }
    }

    fn drafts(
        &mut self,
        update: Update,
        progress: &Progress,
        summary: &Summary,
        limit: usize,
    ) -> Vec<Draft> {
        let steps = if update.started.is_empty() {
            let first = self.announced.is_none();
            if self.announced == Some(update.done)
                || (!first && !self.rate.allows(Instant::now(), limit))
            {
                return Vec::new();
            }
            vec![None]
        } else {
            update.started.into_iter().map(Some).collect()
        };
        // Compare the next snapshot to the last announced count, even if the driver
        // already reported the current count while its budget was exhausted.
        self.announced = Some(update.done);
        steps
            .into_iter()
            .map(|step| {
                let id = format!("{}-{}", progress.id, self.seq);
                self.seq += 1;
                let body = progress.body(summary, step);
                Draft::new("evt.builder.progress", body)
                    .id(id)
                    .about(progress.about.clone())
            })
            .collect()
    }
}

struct Progress {
    id: String,
    work: String,
    platform: String,
    archive: Option<String>,
    about: About,
    task: Option<Value>,
    total: usize,
    usual: Option<u64>,
}

impl Progress {
    fn new(r: &Value, platform: String, total: usize, usual: Option<u64>) -> Result<Self> {
        let work = field(r, "id")?.to_owned();
        // Keep the IDs of starts on different hosts distinct.
        let id = match former_hosts(r).count() {
            0 => format!("progress-{work}"),
            n => format!("progress-{work}-moved-{n}"),
        };
        Ok(Self {
            id,
            work,
            platform,
            archive: r["main_plan"]["archive"].as_str().map(str::to_owned),
            total,
            usual,
            about: change(r),
            task: task_issue(r)
                .filter(|&issue| issue > 0)
                .map(|issue| json!({"repo":r["repo"],"issue":issue})),
        })
    }

    fn body(&self, summary: &Summary, step: Option<String>) -> Value {
        let total = summary.total_steps.map_or(self.total, |n| n as usize);
        let mut fields = vec![json!({"name":"steps","value":steps_done(summary),"total":total})];
        if let Some(step) = step {
            // The driver calls the archive pack even when the recipe skipped pack.
            let name = match step.as_str() {
                "pack" => self.archive.as_deref().unwrap_or("pack"),
                name => name,
            };
            fields.push(json!({"name":"step","value":name}));
        }
        fields.push(json!({"name":"elapsed_s","value":summary.wall_ms/1000,"unit":"s"}));
        if let Some(ms) = self.usual {
            fields.push(json!({"name":"usual_s","value":ms/1000,"unit":"s"}));
        }
        let mut body = json!({"work":{"kind":"build","id":self.work},"platform":self.platform,"fields":fields});
        if let Some(task) = &self.task {
            body["task"] = task.clone();
        }
        body
    }
}

pub(super) fn save_final_progress(
    r: &mut Value,
    platform: String,
    summary: &Summary,
) -> Result<()> {
    let total = r["total_steps"]
        .as_u64()
        .map_or(summary.steps.len(), |n| n as usize);
    let progress = Progress::new(r, platform, total, r["usual_ms"].as_u64())?;
    r["final_progress"] = progress.body(summary, None);
    Ok(())
}

/// The record of a pending build, while the build changes only what it states there.
pub(super) struct Row<'a> {
    pub(super) doc: &'a mut Doc,
    /// The last write failed, so the hub may have it or not.
    unsure: bool,
    /// The rank with which the build got its place, which the hub does not have yet.
    pub(super) granted: Option<Rank>,
}

impl Row<'_> {
    fn reread(&mut self, mut now: Doc) {
        if let Some(rank) = &self.granted {
            now.value["rank"] = json!(rank);
        }
        *self.doc = now;
        self.unsure = false;
    }
}

impl<'a> Row<'a> {
    pub(super) fn of(doc: &'a mut Doc) -> Self {
        Self {
            doc,
            unsure: false,
            granted: None,
        }
    }
}

/// The build has left the queue, or ended there.
pub(super) fn waits_no_more(r: &mut Value) {
    let r = r.as_object_mut().unwrap();
    r.remove("admission");
    r.remove("queue_position");
    r.remove("reason");
}

/// A build stopped with no summary of its own. The steps that ran then did not end, and
/// the count was of a plan that it did not finish.
pub(super) fn cut_short(r: &mut Value) {
    waits_no_more(r);
    deadline::clear(r);
    r.as_object_mut().unwrap().remove("total_steps");
    let steps = r.get_mut("steps").and_then(Value::as_array_mut);
    for step in steps.into_iter().flatten() {
        if step["status"] == "running" {
            step["status"] = "stopped".into();
        }
    }
}

/// A hub write stalled on the driver thread cannot hold the checkout past expiry.
fn report<T>(runtime: &tokio::runtime::Handle, write: impl Future<Output = T>) -> Result<T> {
    let stop = crate::exec::build_stop().stop;
    runtime.block_on(async {
        tokio::select! {
            biased;
            () = cancelled(&stop) => bail!("build stopped"),
            result = write => Ok(result),
        }
    })
}

impl Worker {
    pub(super) async fn phase(&self, h: &dyn Hub, doc: &mut Doc, phase: &str) -> Result<()> {
        let id = field(&doc.value, "id")?.to_owned();
        let final_progress = doc.value.get("final_progress").cloned();
        let mut row = Row::of(doc);
        self.state(h, &mut row, |r| deadline::progress(h, r, phase))
            .await;
        self.settle_done(h, &id, &mut row).await?;
        if let Some(progress) = final_progress {
            row.doc.value["final_progress"] = progress;
        }
        Ok(())
    }
    /// After a write that failed, read what the hub has. A successor's record is not ours.
    pub(super) async fn settle(&self, h: &dyn Hub, row: &mut Row<'_>) -> Result<()> {
        if row.unsure {
            let now = self.stated(h, &row.doc.name).await?;
            row.reread(now);
        }
        Ok(())
    }
    /// [`Self::settle`] for a build whose work is done: its result is kept for as long as
    /// the hub is away.
    pub(super) async fn settle_done(&self, h: &dyn Hub, id: &str, row: &mut Row<'_>) -> Result<()> {
        if row.unsure {
            let now = self.insist(h, id, || self.stated(h, &row.doc.name)).await?;
            row.reread(now);
        }
        Ok(())
    }
    /// The record `name` of a pending build of this worker, as the hub has it.
    pub(super) async fn stated(&self, h: &dyn Hub, name: &str) -> Result<Doc> {
        let now = h.doc_get(name).await?.context("lost build record")?;
        self.check_owner(&now.value)?;
        ensure!(pending(&now.value), "the build has ended");
        Ok(now)
    }
    /// State `change` in the record. Nothing acts on it, so a failed write ends no build:
    /// `false`, and the next one says it.
    pub(super) async fn state(
        &self,
        h: &dyn Hub,
        row: &mut Row<'_>,
        change: impl FnOnce(&mut Value),
    ) -> bool {
        let wrote = async {
            self.settle(h, row).await?;
            let mut next = row.doc.clone();
            change(&mut next.value);
            if next.value != row.doc.value {
                row.unsure = true;
                self.save(h, &mut next).await?;
                *row.doc = next;
                row.unsure = false;
            }
            anyhow::Ok(())
        };
        if let Err(error) = wrote.await {
            tracing::warn!(name = %row.doc.name, %error, "could not state a build's progress");
            return false;
        }
        true
    }
    pub(super) async fn execute(
        &self,
        h: Bus,
        d: &mut Doc,
        job: Prepared,
        usual: Option<u64>,
        cancel: Cancel,
    ) -> Result<Summary> {
        let r = &d.value;
        let lane = self.lane.clone();
        deadline::usual(usual);
        let writing = self.writing(r)?;
        let id = field(r, "id")?.to_owned();
        let total = job.recipe.steps.len()
            + usize::from(!job.recipe.steps.iter().any(|s| s.name == "pack"));
        let progress = Progress::new(r, lane.platform(), total, usual)?;
        let runtime = tokio::runtime::Handle::current();
        let (worker, mut doc) = (self.clone(), d.clone());
        let run = move || -> Result<(Summary, Doc)> {
            lane.remember_log_at(&id, &job.opts.log_dir, Some(&job.ws.src))?;
            let mut row = Row::of(&mut doc);
            let expect = |r: &mut Value| {
                if let Some(ms) = usual {
                    r["usual_ms"] = ms.into();
                }
            };
            report(&runtime, worker.state(h.as_ref(), &mut row, expect))?;
            let mut updates = Updates::default();
            let mut snapshot = |s: &Summary, packing: bool, finishing: bool| {
                if let Err(e) = crate::store::write_status(&job.opts.log_dir, s) {
                    tracing::error!(%id,%e,"could not save running status");
                    cancel.cancel();
                    return;
                }
                let update = updates.observe(s, packing);
                if packing
                    || (update.changed && !s.steps.is_empty())
                    || s.admission.is_some()
                    || row.doc.value.get("admission").is_some()
                {
                    let shown = crate::summary::portable_with(s, lane.artifacts_listed.get());
                    let stated = worker.state(h.as_ref(), &mut row, |r| {
                        if update.changed || packing {
                            let phase = if packing || updates.running.contains("pack") {
                                "pack"
                            } else {
                                "steps"
                            };
                            deadline::progress(h.as_ref(), r, phase);
                        }
                        if let Some(wait) = &shown.admission {
                            r["admission"] = json!(wait);
                        } else {
                            r.as_object_mut().unwrap().remove("admission");
                        }
                        r["steps"] = json!(shown.steps);
                        fixed::normalize(r);
                        if let Some(total) = shown.total_steps {
                            r["total_steps"] = json!(total);
                        }
                        // Its own write may have failed.
                        expect(r);
                    });
                    let Ok(stated) = report(&runtime, stated) else {
                        return;
                    };
                    // A peer can have the build since this host was away. Then nothing more
                    // of it is told here, and it need not run on. While the hub does not say
                    // whose it is, it runs on and tells nothing.
                    if !stated {
                        match report(&runtime, worker.owns(h.as_ref(), &id)) {
                            Ok(Some(true)) => {}
                            Ok(Some(false)) => {
                                cancel.cancel();
                                return;
                            }
                            Ok(None) | Err(_) => return,
                        }
                    }
                }
                // The result publisher sends the final snapshot before the result.
                if !finishing {
                    let limit = lane.cfg.waits.get().progress_per_minute;
                    for event in updates.drafts(update, &progress, s, limit) {
                        if let Ok(Err(e)) = report(&runtime, h.publish(event)) {
                            tracing::warn!(%id,%e,"could not publish progress");
                        }
                    }
                }
            };
            let summary = lane.execute_with_progress(&job, &cancel, &mut snapshot)?;
            report(&runtime, worker.settle_done(h.as_ref(), &id, &mut row))??;
            row.doc.value["final_progress"] = progress.body(&summary, None);
            Ok((summary, doc))
        };
        let (summary, doc) = self.blocking(writing, run).await??;
        *d = doc;
        Ok(summary)
    }
}
/// The passes here of the unit of `r`, of each recipe.
pub(super) fn passes(history: &hgl_ai_kit::HeldDocs, r: &Value) -> Vec<Arc<Doc>> {
    let passes = history.values().filter(|doc| timed(&doc.value, r));
    passes.cloned().collect()
}

/// Whether `v` is a pass whose time tells something of `r`.
fn timed(v: &Value, r: &Value) -> bool {
    ["unit", "repo", "host", "platform", "arch"]
        .iter()
        .all(|k| v[*k] == r[*k])
        && v["status"] == "pass"
        && ["reused", "replaced", "without"]
            .iter()
            .all(|k| v[*k].is_null())
}

/// Median pass of this unit here, restricted to this recipe once it is known.
pub(super) fn median<'a>(
    rows: impl Iterator<Item = &'a Value>,
    r: &Value,
    exact: bool,
) -> Option<u64> {
    let mut times: Vec<_> = rows
        .filter(|v| timed(v, r) && (!exact || v["recipe_rev"] == r["recipe_rev"]))
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn snapshots_fold_counters_and_announce_steps_with_a_full_budget() {
        let row = json!({"id":"20261218-000000-a1b2c3"});
        let mut snapshot: Summary = serde_json::from_value(json!({
            "v":1,"id":row["id"],"repo":"demo","host":"host-a",
            "platform":"linux","executor":"local",
            "status":"running","started_at":"20261218T000000Z","log_dir":"","steps":[]
        }))
        .unwrap();
        let mut updates = Updates::default();
        let progress = Progress::new(&row, "linux-x86_64".into(), 101, None).unwrap();
        let limit = crate::waits::Waits::default().progress_per_minute;
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let hub = memory.connect("builder");
        for counter in 0..=100 {
            if counter != 0 {
                let step = StepSummary::new(format!("step-{counter}"), StepStatus::Pass);
                snapshot.steps.push(step);
                tokio::time::advance(Duration::from_millis(500)).await;
            }
            let update = updates.observe(&snapshot, false);
            for event in updates.drafts(update, &progress, &snapshot, limit) {
                hub.publish(event).await.unwrap();
            }
        }
        let events = memory.stored();
        assert_eq!(events.len(), limit + 1);
        assert_eq!(events[0].decode().unwrap().body["fields"][0]["value"], 0);

        tokio::time::advance(Duration::from_secs(11)).await;
        let update = updates.observe(&snapshot, false);
        let folded = updates.drafts(update, &progress, &snapshot, limit);
        for event in folded {
            hub.publish(event).await.unwrap();
        }
        snapshot
            .steps
            .push(StepSummary::new("pack", StepStatus::Running));
        let update = updates.observe(&snapshot, true);
        let step = updates.drafts(update, &progress, &snapshot, 0);
        for event in step {
            hub.publish(event).await.unwrap();
        }
        let events = memory.stored();
        assert_eq!(events.len(), limit + 3);
        let folded = events[limit + 1].decode().unwrap();
        let step = events[limit + 2].decode().unwrap();
        assert_eq!(folded.body["fields"][0]["value"], 100);
        assert_eq!(
            step.body["fields"][1],
            json!({"name":"step","value":"pack"})
        );
    }
}
