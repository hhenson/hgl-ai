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
    fn allows(&mut self, now: Instant, limit: usize, immediate: bool) -> bool {
        if immediate {
            return true;
        }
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

/// The record of a pending build, while the build changes only what it states there.
pub(super) struct Row<'a> {
    pub(super) doc: &'a mut Doc,
    /// The last write failed, so the hub may have it or not.
    unsure: bool,
}

impl<'a> Row<'a> {
    pub(super) fn of(doc: &'a mut Doc) -> Self {
        Self { doc, unsure: false }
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
        let mut row = Row::of(doc);
        self.state(h, &mut row, |r| deadline::progress(h, r, phase))
            .await;
        self.settle_done(h, &id, &mut row).await
    }
    /// After a write that failed, read what the hub has. A successor's record is not ours.
    pub(super) async fn settle(&self, h: &dyn Hub, row: &mut Row<'_>) -> Result<()> {
        if row.unsure {
            *row.doc = self.stated(h, &row.doc.name).await?;
            row.unsure = false;
        }
        Ok(())
    }
    /// [`Self::settle`] for a build whose work is done: its result is kept for as long as
    /// the hub is away.
    pub(super) async fn settle_done(&self, h: &dyn Hub, id: &str, row: &mut Row<'_>) -> Result<()> {
        if row.unsure {
            let now = self.insist(h, id, || self.stated(h, &row.doc.name)).await?;
            *row.doc = now;
            row.unsure = false;
        }
        Ok(())
    }
    /// The record `name` of a pending build of this worker, as the hub has it.
    async fn stated(&self, h: &dyn Hub, name: &str) -> Result<Doc> {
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
        cancel: Cancel,
    ) -> Result<Summary> {
        let r = &d.value;
        let lane = self.lane.clone();
        let history = self.history(h.as_ref()).await?;
        let usual = median(history.values().map(|doc| &doc.value), r, true);
        drop(history);
        deadline::usual(usual);
        let writing = self.writing(r)?;
        let id = field(r, "id")?.to_owned();
        // The hub drops a message with an ID that a former host of the build has used.
        let progress_id = match former_hosts(r).count() {
            0 => format!("progress-{id}"),
            n => format!("progress-{id}-moved-{n}"),
        };
        let runtime = tokio::runtime::Handle::current();
        let task = task_issue(r)
            .filter(|&issue| issue > 0)
            .map(|issue| json!({"repo":r["repo"],"issue":issue}));
        let about = change(r);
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
            let total = job.recipe.steps.len()
                + usize::from(!job.recipe.steps.iter().any(|s| s.name == "pack"));
            let mut running = BTreeSet::new();
            let mut last_done = None;
            let mut seq = 0;
            let mut rate = ProgressRate::default();
            let mut publish = |s: &Summary, done, step: Option<String>, immediate| {
                if !rate.allows(
                    Instant::now(),
                    lane.cfg.waits.get().progress_per_minute,
                    immediate,
                ) {
                    return;
                }
                let total = s.total_steps.map_or(total, |n| n as usize);
                let mut fields = vec![json!({"name":"steps","value":done,"total":total})];
                if let Some(step) = step {
                    fields.push(json!({"name":"step","value":step}));
                }
                fields.push(json!({"name":"elapsed_s","value":s.wall_ms/1000,"unit":"s"}));
                if let Some(ms) = usual {
                    fields.push(json!({"name":"usual_s","value":ms/1000,"unit":"s"}));
                }
                let mut body = json!({"work":{"kind":"build","id":id},"platform":lane.platform(),"fields":fields});
                if let Some(t) = &task {
                    body["task"] = t.clone();
                }
                let p = Draft::new("evt.builder.progress", body);
                let p = p.id(format!("{progress_id}-{seq}"));
                let p = p.about(about.clone());
                seq += 1;
                // Nothing acts on progress. A lost owner is stopped by its fence.
                if let Ok(Err(e)) = report(&runtime, h.publish(p)) {
                    tracing::warn!(%id,%e,"could not publish progress");
                }
            };
            let mut progress = |s: &Summary, packing: bool| {
                let done = steps_done(s);
                let first = last_done.is_none();
                if let Err(e) = crate::store::write_status(&job.opts.log_dir, s) {
                    tracing::error!(%id,%e,"could not save running status");
                    cancel.cancel();
                    return;
                }
                let now: BTreeSet<_> = s
                    .steps
                    .iter()
                    .filter(|row| row.status == StepStatus::Running)
                    .map(|s| s.name.clone())
                    .collect();
                let mut changes: Vec<_> = now.difference(&running).cloned().map(Some).collect();
                if packing && !now.contains("pack") {
                    changes.push(Some("pack".into()));
                }
                if last_done != Some(done) {
                    changes.insert(0, None);
                }
                running = now;
                last_done = Some(done);
                if packing
                    || (!changes.is_empty() && !s.steps.is_empty())
                    || s.admission.is_some()
                    || row.doc.value.get("admission").is_some()
                {
                    let shown = crate::summary::portable(s);
                    let changed = !changes.is_empty();
                    let stated = worker.state(h.as_ref(), &mut row, |r| {
                        if changed || packing {
                            let phase = if packing || running.contains("pack") {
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
                // A step announcement carries the latest counter too.
                if changes.iter().any(Option::is_some) {
                    changes.retain(Option::is_some);
                }
                for step in changes {
                    let immediate = first || step.is_some();
                    publish(s, done, step, immediate);
                }
            };
            let result = lane.execute_with_progress(&job, &cancel, &mut progress);
            if let Ok(summary) = &result {
                report(&runtime, worker.settle_done(h.as_ref(), &id, &mut row))??;
                publish(summary, steps_done(summary), None, true);
            } else if let Some(crate::lane::Unsupervised(last)) =
                result.as_ref().err().and_then(|e| e.downcast_ref())
            {
                if report(&runtime, worker.owns(h.as_ref(), &id)).ok() == Some(Some(true)) {
                    publish(last, steps_done(last), None, true);
                }
            }
            let summary = result?;
            Ok((summary, doc))
        };
        let (summary, doc) = self.blocking(writing, run).await??;
        *d = doc;
        Ok(summary)
    }
}
/// Median pass of this unit here, restricted to this recipe once it is known.
pub(super) fn median<'a>(
    rows: impl Iterator<Item = &'a Value>,
    r: &Value,
    exact: bool,
) -> Option<u64> {
    let mut times: Vec<_> = rows
        .filter(|v| {
            v["unit"] == r["unit"]
                && v["repo"] == r["repo"]
                && v["host"] == r["host"]
                && v["platform"] == r["platform"]
                && v["arch"] == r["arch"]
                && (!exact || v["recipe_rev"] == r["recipe_rev"])
                && v["status"] == "pass"
                && v["reused"].is_null()
                && v["replaced"].is_null()
                && v["without"].is_null()
        })
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn counter_updates_use_the_live_budget_and_transitions_bypass_it() {
        let mut rate = ProgressRate::default();
        let limit = crate::waits::Waits::default().progress_per_minute;
        let mut sent = Vec::new();
        for counter in 0..=101 {
            if counter != 0 {
                tokio::time::advance(Duration::from_millis(500)).await;
            }
            if rate.allows(Instant::now(), limit, matches!(counter, 0 | 101)) {
                sent.push(counter);
            }
        }
        assert_eq!(sent, [0, 1, 2, 3, 4, 101]);
        let now = Instant::now();
        assert!(!rate.allows(now, limit, false));
        assert!(rate.allows(now, 0, true)); // A step change bypasses the budget.
        assert!(rate.allows(now, limit + 1, false));
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(rate.allows(Instant::now(), limit, false));
    }
}
