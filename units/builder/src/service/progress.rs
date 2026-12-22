//! A driver's snapshots include internal admission changes. Publish
//! only the transitions visible to a reader following a build.
use super::*;
use crate::build::StepStatus;

impl Worker {
    pub(super) async fn execute(
        &self,
        h: Bus,
        r: &Value,
        job: Prepared,
        cancel: Cancel,
    ) -> Result<Summary> {
        let lane = self.lane.clone();
        let usual = usual_ms(h.as_ref(), r).await?;
        let id = field(r, "id")?.to_owned();
        let runtime = tokio::runtime::Handle::current();
        let task = task_issue(r)
            .filter(|&issue| issue > 0)
            .map(|issue| json!({"repo":r["repo"],"issue":issue}));
        let about = change(r);
        lane.remember_log(&id, &job.opts.log_dir)?;
        let run = move || {
            let total = job.recipe.steps.len()
                + usize::from(!job.recipe.steps.iter().any(|s| s.name == "pack"));
            let mut running = BTreeSet::new();
            let mut last_done = None;
            let mut seq = 0;
            let mut progress = |s: &Summary| {
                let done = s
                    .steps
                    .iter()
                    .filter(|row| row.status != StepStatus::Running)
                    .count();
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
                if last_done != Some(done) {
                    changes.insert(0, None);
                }
                running = now;
                last_done = Some(done);
                for step in changes {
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
                    let p =
                        Draft::new("evt.builder.progress", body).id(format!("progress-{id}-{seq}"));
                    let p = p.about(about.clone());
                    seq += 1;
                    // Nothing acts on progress. A lost owner is stopped by its fence.
                    if let Err(e) = runtime.block_on(h.publish(p)) {
                        tracing::warn!(%id,%e,"could not publish progress");
                    }
                }
            };
            lane.execute_job(&job, &cancel, &mut progress)
        };
        tokio::task::spawn_blocking(run).await?
    }
}
async fn usual_ms(h: &dyn Hub, r: &Value) -> Result<Option<u64>> {
    let rows = records(h).await?;
    let mut times: Vec<_> = rows
        .iter()
        .filter(|v| {
            v["unit"] == r["unit"]
                && v["repo"] == r["repo"]
                && v["host"] == r["host"]
                && v["platform"] == r["platform"]
                && v["arch"] == r["arch"]
                && v["recipe_rev"] == r["recipe_rev"]
                && v["status"] == "pass"
                && v["reused"].is_null()
                && v["replaced"].is_null()
                && v["without"].is_null()
        })
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    Ok(times.get(times.len() / 2).copied())
}
