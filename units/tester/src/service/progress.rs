use super::*;
impl Worker {
    pub(super) async fn execute(
        &self,
        h: Bus,
        r: &Value,
        job: lane::Prepared,
        cancel: Cancel,
    ) -> Result<Summary> {
        let r = r.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let mut running = BTreeSet::<String>::new();
            let mut seq = 0;
            let times = u64::from(job.opts.times);
            let mut progress = |s: &Summary| {
                let _ = crate::store::write_status(&job.opts.log_dir, s);
                let done = s
                    .steps
                    .iter()
                    .filter(|row| row.status != StepStatus::Running)
                    .count();
                let now: BTreeSet<_> = s
                    .steps
                    .iter()
                    .filter(|row| row.status == StepStatus::Running)
                    .map(|row| row.name.clone())
                    .collect();
                let left = (s.total_steps.unwrap_or_default() as usize).saturating_sub(done) as u64
                    * times;
                let mut changes = Vec::new();
                if seq == 0 {
                    changes.push(None)
                }
                changes.extend(
                    running
                        .difference(&now)
                        .map(|_| now.first().map(String::as_str)),
                );
                changes.extend(now.difference(&running).map(|v| Some(v.as_str())));
                for suite in changes {
                    let p = publish::progress(&r, seq, s.tests.passed, s.tests.failed, left, suite);
                    seq += 1;
                    if runtime.block_on(h.publish(p)).is_err() {
                        cancel.cancel()
                    }
                }
                running = now;
            };
            let d = crate::driver::drive(
                &job.exec,
                &job.ws,
                &job.recipe,
                &job.meta,
                &job.opts,
                &cancel,
                &mut progress,
            );
            if d.unreachable {
                // The scheduler stops publishing progress on supervision
                // loss. Index its last snapshot locally, without creating
                // a final result that recovery could publish as a verdict.
                if let Err(e) = crate::store::write_status(&job.opts.log_dir, &d.summary) {
                    tracing::warn!(%e, id = %d.summary.id, "could not index partial test logs");
                }
                bail!("test supervision failed");
            }
            if let Err(e) = crate::store::write_final(&job.opts.log_dir, &d.summary) {
                // A local storage failure must not replace a completed outcome
                // while the hub can still accept it.
                tracing::warn!(%e, id = %d.summary.id, "could not persist local test result");
            }
            Ok(d.summary)
        })
        .await?
    }
}
