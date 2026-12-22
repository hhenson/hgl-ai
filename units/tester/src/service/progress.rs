use super::*;

/// One statement of progress until it is sent. The rest of its event is the
/// run's own and is added then, so a hub that is slow holds back no copies.
pub(super) struct Change {
    pub passed: u64,
    pub failed: u64,
    pub left: u64,
    pub suite: Option<String>,
}

impl Worker {
    pub(super) async fn execute(
        &self,
        h: Bus,
        r: &Value,
        job: lane::Prepared,
        cancel: Cancel,
    ) -> Result<Summary> {
        let (send, queued) = tokio::sync::mpsc::unbounded_channel();
        let (over, stop) = tokio::sync::watch::channel(false);
        let wait = chrono::Duration::seconds(self.lane.figures().progress_wait_seconds.into());
        let telling = tokio::spawn(tell(h, r.clone(), queued, stop, wait));
        let result = tokio::task::spawn_blocking(move || {
            let mut running = BTreeSet::<String>::new();
            let mut first = true;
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
                if first {
                    changes.push(None)
                }
                changes.extend(running.difference(&now).map(|_| now.first().cloned()));
                changes.extend(now.difference(&running).map(|v| Some(v.clone())));
                for suite in changes {
                    first = false;
                    // Only an end or a closure stops the program.
                    let _ = send.send(Change {
                        passed: s.tests.passed,
                        failed: s.tests.failed,
                        left,
                        suite,
                    });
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
        .await;
        // No progress may follow the run's end, nor hold it back for long.
        over.send_replace(true);
        let _ = telling.await;
        result?
    }
}

/// Send a run's progress in order, each under its own id. The hub's absence
/// says nothing about the tests, so it delays these events and nothing else.
/// After the program's end what is left has `wait` in all, then it is dropped.
async fn tell(
    h: Bus,
    r: Value,
    mut queued: tokio::sync::mpsc::UnboundedReceiver<Change>,
    over: tokio::sync::watch::Receiver<bool>,
    wait: chrono::Duration,
) {
    let id = r["id"].as_str().unwrap_or_default();
    let ended = || {
        let mut over = over.clone();
        async move { drop(over.wait_for(|over| *over).await) }
    };
    let late = async {
        ended().await;
        let clock = h.clock();
        clock.until(clock.now() + wait).await;
    };
    let send_all = async {
        let mut seq = 0;
        while let Some(change) = queued.recv().await {
            let draft = publish::progress(&r, seq, &change);
            seq += 1;
            let send = || async {
                h.publish(draft.clone()).await?;
                Ok(())
            };
            let sent = tokio::select! {
                biased;
                _ = ended() => None,
                sent = retry_unreachable(h.as_ref(), id, send) => Some(sent),
            };
            let sent = match sent {
                Some(sent) => sent,
                None => send().await,
            };
            if let Err(e) = sent {
                tracing::warn!(%id, %e, "progress not published");
                if *over.borrow() {
                    return;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = send_all => {}
        _ = late => tracing::warn!(%id, "progress dropped: the hub did not take it in time"),
    }
}

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::{cut::Cut, examples::Examples};
    use hgl_ai_kit::testing::player::Player;

    const PROGRESS: &str = "evt.tester.progress";

    /// A run whose program has ended before any of its progress was sent.
    struct Ended {
        p: Player,
        hub: Arc<Cut>,
        _over: tokio::sync::watch::Sender<bool>,
    }

    impl Ended {
        fn new(wait: i64) -> (Self, impl Future<Output = ()>) {
            let e = Examples::new();
            let p = Player::new(&e.roots()).unwrap();
            let (good, _) = p.contracts.examples("doc.tester.run.v2").unwrap();
            let run = good.into_iter().next().unwrap().value;
            let hub = Cut::new(p.connect("tester"));
            let (send, queued) = tokio::sync::mpsc::unbounded_channel();
            for left in (0..3).rev() {
                let suite = Some("unit".into());
                let (passed, failed) = (0, 0);
                let change = Change {
                    passed,
                    failed,
                    left,
                    suite,
                };
                assert!(send.send(change).is_ok());
            }
            let (over, stop) = tokio::sync::watch::channel(true);
            let wait = chrono::Duration::seconds(wait);
            let telling = tell(hub.clone(), run, queued, stop, wait);
            (
                Self {
                    p,
                    hub,
                    _over: over,
                },
                telling,
            )
        }
        fn sent(&self) -> usize {
            let stored = self.p.hub.stored();
            let sent = stored.iter().filter_map(|m| m.decode().ok());
            sent.filter(|m| m.env.kind == PROGRESS).count()
        }
    }

    #[tokio::test]
    async fn progress_left_at_the_end_is_sent_unless_the_hub_refuses_it() {
        let (run, telling) = Ended::new(0);
        telling.await;
        assert_eq!(run.sent(), 3);
        // One attempt each, and none after the first that fails.
        let (run, telling) = Ended::new(5);
        run.p.hub.cut(PROGRESS, 0);
        telling.await;
        assert_eq!(run.sent(), 0);
    }

    #[tokio::test]
    async fn a_hub_that_never_answers_holds_an_ended_run_for_the_set_wait() {
        let (run, telling) = Ended::new(5);
        run.hub.stall_publish(PROGRESS);
        tokio::pin!(telling);
        tokio::select! {
            biased;
            _ = &mut telling => panic!("dropped before its wait"),
            _ = run.hub.publish_stalled.notified() => {}
        }
        run.p.clock.advance(chrono::Duration::seconds(4));
        assert!(futures::poll!(&mut telling).is_pending());
        run.p.clock.advance(chrono::Duration::seconds(1));
        telling.await;
        assert_eq!(run.sent(), 0);
    }
}
