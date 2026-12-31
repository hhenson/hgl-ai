use super::*;
use std::{collections::VecDeque, time::Duration};
use tokio::{sync::watch, time::Instant};

/// Dropping preparation interrupts hub retries. A blocking local copy keeps
/// its progress sender until it stops using the files that cleanup removes.
pub(super) async fn stop_fetch(fetch: &Cancel, mut updates: tokio::sync::watch::Receiver<Value>) {
    fetch.cancel();
    while updates.changed().await.is_ok() {}
}

#[tokio::test(start_paused = true)]
async fn cleanup_waits_for_the_cancelled_local_copy_to_release_its_sender() {
    let fetch = Cancel::default();
    let (copy, updates) = tokio::sync::watch::channel(Value::Null);
    copy.send_replace(json!({"file":1,"files":2}));
    let stopping = stop_fetch(&fetch, updates);
    tokio::pin!(stopping);
    assert!(futures::poll!(&mut stopping).is_pending());
    assert!(fetch.is_cancelled());
    drop(copy);
    stopping.await;
}

/// Publish the latest file and byte counts at most once a second. Preparation
/// never waits for this. Its next revision clears the last report.
pub(super) async fn fetching(
    h: &dyn Hub,
    id: &str,
    claim: (&str, usize),
    mut updates: tokio::sync::watch::Receiver<Value>,
) {
    let clock = h.clock();
    let current = |r: &Value| r["status"] == "running" && rescue::claim(r) == claim;
    while updates.changed().await.is_ok() {
        let now = updates.borrow_and_update().clone();
        match amend(h, id, |r| {
            if !current(r) {
                return Ok(false);
            }
            r["fetching"] = now.clone();
            Ok(true)
        })
        .await
        {
            Ok(d) if !current(&d.value) => return,
            Ok(_) => {}
            Err(e) => tracing::warn!(%id,%e,"fetch progress not stated"),
        }
        clock
            .until(clock.now() + chrono::Duration::seconds(1))
            .await;
    }
}

/// One statement of progress until it is sent. The rest of its event is the
/// run's own and is added then, so a hub that is slow holds back no copies.
pub(super) struct Change {
    pub passed: u64,
    pub failed: u64,
    pub left: u64,
    pub suite: Option<String>,
}

/// Keep every boundary in order, with room for one trailing ordinary update.
pub(super) type Changes = Mutex<VecDeque<(Change, bool)>>;

pub(super) fn enqueue(send: &watch::Sender<Changes>, change: Change, immediate: bool) {
    send.send_modify(|queue| {
        let queue = queue.get_mut().unwrap();
        if queue.back().is_some_and(|(_, immediate)| !immediate) {
            queue.pop_back();
        }
        queue.push_back((change, immediate));
    });
}

async fn next_change(
    queued: &mut watch::Receiver<Changes>,
    last: Option<Instant>,
    rate: impl Fn() -> u32,
) -> Option<Change> {
    loop {
        let due = last.map(|last| {
            last + Duration::from_nanos(60_000_000_000_u64.div_ceil(u64::from(rate())))
        });
        let wait = {
            let state = queued.borrow_and_update();
            let mut queue = state.lock().unwrap();
            match (queue.front(), due) {
                (Some((_, false)), Some(due)) if due > Instant::now() => Some(due),
                (Some(_), _) => return queue.pop_front().map(|(change, _)| change),
                (None, _) => None,
            }
        };
        tokio::select! {
            biased;
            updated = queued.changed() => {
                if updated.is_err() {
                    return None;
                }
            }
            () = async {
                match wait {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
}

#[cfg(test)]
mod cadence {
    use super::*;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn ordinary_progress_folds_and_follows_the_live_rate() {
        let (send, mut queued) = watch::channel(Changes::default());
        let rate = Cell::new(crate::config::Figures::default().progress_per_minute);
        assert_eq!(rate.get(), 4);
        let update = |passed, immediate| {
            enqueue(
                &send,
                Change {
                    passed,
                    failed: 0,
                    left: 1,
                    suite: None,
                },
                immediate,
            );
        };
        update(1, true);
        assert_eq!(
            next_change(&mut queued, None, || rate.get())
                .await
                .unwrap()
                .passed,
            1
        );
        {
            let last = Some(Instant::now());
            update(2, false);
            let pending = next_change(&mut queued, last, || rate.get());
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());
            tokio::time::advance(Duration::from_secs(14)).await;
            update(3, false);
            assert!(futures::poll!(&mut pending).is_pending());
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(pending.await.unwrap().passed, 3);
        }

        let last = Some(Instant::now());
        update(4, false);
        let pending = next_change(&mut queued, last, || rate.get());
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        rate.set(12);
        tokio::time::advance(Duration::from_secs(5)).await;
        update(5, false);
        let std::task::Poll::Ready(Some(change)) = futures::poll!(&mut pending) else {
            panic!("the new rate should make the latest update eligible");
        };
        assert_eq!(change.passed, 5);
    }

    #[tokio::test(start_paused = true)]
    async fn suite_changes_and_final_counts_replace_pending_ordinary_progress() {
        let (send, mut queued) = watch::channel(Changes::default());
        let update = |passed, left, suite: Option<&str>, immediate| {
            enqueue(
                &send,
                Change {
                    passed,
                    failed: 0,
                    left,
                    suite: suite.map(str::to_owned),
                },
                immediate,
            );
        };
        update(1, 2, Some("first"), true);
        assert_eq!(
            next_change(&mut queued, None, || 4)
                .await
                .unwrap()
                .suite
                .as_deref(),
            Some("first")
        );

        let now = Instant::now();
        update(2, 2, Some("first"), false);
        update(3, 1, Some("second"), true);
        update(4, 1, Some("second"), false);
        update(5, 0, None, true);
        drop(send);
        let step = next_change(&mut queued, Some(now), || 4).await.unwrap();
        assert_eq!(
            (step.passed, step.left, step.suite.as_deref()),
            (3, 1, Some("second"))
        );
        let final_state = next_change(&mut queued, Some(now), || 4).await.unwrap();
        assert_eq!(
            (final_state.passed, final_state.left, final_state.suite),
            (5, 0, None)
        );
        assert_eq!(Instant::now(), now);
        assert!(next_change(&mut queued, Some(now), || 4).await.is_none());
    }
}

/// The rows of a run that goes on, as its record states them.
#[derive(Clone, PartialEq)]
struct Rows {
    steps: Value,
    waiting_jobs: Value,
    admission: Value,
    total: Option<u32>,
}

impl Rows {
    fn of(s: &Summary, roots: &[&std::path::Path]) -> Self {
        Self {
            steps: json!(crate::client::summary::shared_steps(&s.steps, roots)),
            waiting_jobs: json!(s.waiting_jobs),
            admission: json!(s.admission),
            total: s.total_steps,
        }
    }
}

#[test]
fn progress_projects_steps_without_visiting_failures() {
    use crate::client::summary::{FAILURE_VISITS, shared};

    let root = std::path::Path::new("/fixture/private");
    let roots = [root];
    let mut run: Summary = serde_json::from_value(json!({
        "v":1, "id":"20261218-000000-001102", "repo":"demo", "host":"lab1",
        "platform":"linux", "executor":"local", "status":"running",
        "started_at":"20261218T000000Z", "log_dir":root, "total_steps":2,
        "steps":[{
            "name":"suite", "status":"fail", "reason":"failed in /fixture/private/work",
            "log":"suite.log", "artifacts":["current.xml"],
            "first_attempt":{
                "reason":"failed in /fixture/private/previous", "wall_ms":15,
                "log_bytes":50, "errors":0, "warnings":0, "artifacts":["previous.xml"]
            }
        }, {"name":"other", "status":"running"}]
    }))
    .unwrap();
    let empty = Rows::of(&run, &roots);
    run.tests.failed = 200;
    run.tests.failures = (0..200)
        .map(|i| crate::build::TestFailure {
            step: "suite".into(),
            name: format!("case-{i}"),
            message: "a failure".into(),
            start: 0,
            end: 9,
            source: None,
        })
        .collect();
    FAILURE_VISITS.set(0);
    let progress = Rows::of(&run, &roots);
    assert!(progress == empty);
    assert_eq!(FAILURE_VISITS.get(), 0);
    run.status = crate::build::BuildStatus::Fail;
    let final_result = shared(&run, &roots);
    assert_eq!(FAILURE_VISITS.get(), 200);
    assert_eq!(final_result.tests.failures.len(), 20);
    assert_eq!(progress.steps, json!(final_result.steps));
    assert!(!progress.steps.to_string().contains("/fixture/private"));
    let suite = &progress.steps[0];
    assert!(suite["log"].is_null());
    assert!(suite["artifacts"].is_null());
    assert_eq!(suite["first_attempt"]["artifacts"], json!([]));
}

/// Keep the record's rows at the driver's last ones. While the hub is slow a
/// later state takes the place of an earlier one, and the program goes on.
async fn keep_rows(
    h: &dyn Hub,
    id: &str,
    claim: (&str, usize),
    mut rows: tokio::sync::watch::Receiver<Option<Rows>>,
) {
    let mut stated = None;
    while rows.changed().await.is_ok() {
        if *rows.borrow() == stated {
            continue;
        }
        let write = || async {
            let now = rows.borrow().clone();
            if let Some(now) = &now {
                amend(h, id, |r| {
                    ensure!(rescue::claim(r) == claim, "claim changed");
                    ensure!(r["status"] == "running", "ended");
                    for (field, jobs) in [
                        ("waiting_jobs", &now.waiting_jobs),
                        ("admission", &now.admission),
                    ] {
                        if jobs.is_null() || jobs == &json!({}) {
                            r.as_object_mut().unwrap().remove(field);
                        } else {
                            r[field] = jobs.clone();
                        }
                    }
                    r.as_object_mut().unwrap().remove("held_jobs");
                    r["steps"] = now.steps.clone();
                    r["total_steps"] = json!(now.total.unwrap_or_default());
                    ensure!(fit_rows(r)?, "the rows exceed the hub message limit");
                    Ok(true)
                })
                .await?;
            }
            Ok(now)
        };
        match retry_unreachable(h, id, write).await {
            Ok(now) => stated = now,
            Err(e) => tracing::warn!(%id, %e, "steps not stated"),
        }
    }
}

/// The passes that this host has of the tests of `r`, by whichever recipe.
pub(super) fn passes<'a>(r: &Value, runs: impl Iterator<Item = &'a Value>) -> Vec<&'a Value> {
    // What runs. A record that cannot tell is like no other.
    let scope = |v: &Value| {
        let named = plan::selectors(v).ok()?.map(BTreeSet::from_iter);
        let trigger = match &v["worktree_trigger"] {
            Value::Null => json!("full"),
            trigger => trigger.clone(),
        };
        let left_out = v["test_plan"].clone();
        Some((named, plan::times(&v["times"]).ok()?, trigger, left_out))
    };
    let Some(own) = scope(r) else {
        return Vec::new();
    };
    let like = |v: &&Value| {
        let same = ["host", "repo", "unit", "platform", "arch", "kind"];
        v["status"] == "pass"
            && v["reused"].is_null()
            && v["replaced"].is_null()
            && same.iter().all(|k| v[k] == r[k])
            // A role's own tests can have one name and differ in each build.
            && (r["purpose"] != "custom" || v["build"] == r["build"])
            && scope(v).as_ref() == Some(&own)
    };
    runs.filter(like).collect()
}

/// The median time of those of `passes` that followed `recipe`.
pub(super) fn median_ms(passes: &[&Value], recipe: Option<u64>) -> Option<u64> {
    let mut times: Vec<_> = passes
        .iter()
        .filter(|v| v["recipe_rev"].as_u64() == recipe)
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).copied()
}

/// How long a run like `r` usually takes: the median of the passes that this
/// host has of the same tests, by the recipe that `r` is about to follow.
fn usual_ms(r: &Value, recipe: Option<u64>, runs: &[Value]) -> Option<u64> {
    median_ms(&passes(r, runs.iter()), recipe)
}

/// State the usual length once. It is for readers alone, so nothing waits for
/// it: a run that ends first goes without.
async fn state_usual(h: &dyn Hub, r: &Value, recipe: Option<u64>) {
    let id = r["id"].as_str().unwrap_or_default();
    let state = || async {
        if let Some(ms) = usual_ms(r, recipe, &records(h).await?) {
            advance(h, id, rescue::claim(r), |r| r["usual_ms"] = ms.into()).await?;
        }
        Ok(())
    };
    if let Err(e) = retry_unreachable(h, id, state).await {
        tracing::warn!(%id, %e, "usual length not stated");
    }
}

impl Worker {
    pub(super) async fn execute(
        &self,
        h: Bus,
        r: &Value,
        job: lane::Prepared,
        cancel: Cancel,
    ) -> Result<Summary> {
        let (send, queued) = watch::channel(Changes::default());
        let (over, stop) = tokio::sync::watch::channel(false);
        let id = field(r, "id")?;
        let record = h.clone();
        let telling = tell(h, r.clone(), queued, stop, self.lane.clone());
        let lost = cancel.clone();
        let telling = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = cancelled(&lost) => {}
                _ = telling => {}
            }
        });
        let recipe = job.meta.recipe_rev;
        let (rows, stated) = tokio::sync::watch::channel(None);
        let own = self.lane.clone();
        let line = self.line.clone();
        let running = tokio::task::spawn_blocking(move || {
            let mut running = BTreeSet::<String>::new();
            let mut first = true;
            let mut stated = 0;
            let times = u64::from(job.opts.times);
            let mut progress = |s: &Summary| {
                let _ = crate::store::write_status(&job.opts.log_dir, s);
                rows.send_replace(Some(own.with_roots(|roots| Rows::of(s, roots))));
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
                if now.difference(&running).next().is_some() {
                    line.send_modify(|line| line.starts += 1);
                }
                changes.extend(now.difference(&running).map(|v| Some(v.clone())));
                // Suites that end without a start change the count alone.
                if changes.is_empty() && left != stated {
                    changes.push(now.first().cloned());
                }
                stated = left;
                let immediate = !changes.is_empty();
                if !immediate {
                    changes.push(now.first().cloned());
                }
                for suite in changes {
                    enqueue(
                        &send,
                        Change {
                            passed: s.tests.passed,
                            failed: s.tests.failed,
                            left,
                            suite,
                        },
                        immediate,
                    );
                }
                first = false;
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
            enqueue(
                &send,
                Change {
                    passed: d.summary.tests.passed,
                    failed: d.summary.tests.failed,
                    left: 0,
                    suite: None,
                },
                true,
            );
            if let Err(e) = crate::store::write_final(&job.opts.log_dir, &d.summary) {
                // A local storage failure must not replace a completed outcome
                // while the hub can still accept it.
                tracing::warn!(%e, id = %d.summary.id, "could not persist local test result");
            }
            Ok(d.summary)
        });
        // The result has every row, so its write need not wait for these.
        let stating = async {
            let rows = keep_rows(record.as_ref(), id, rescue::claim(r), stated);
            tokio::join!(rows, state_usual(record.as_ref(), r, recipe));
        };
        let result = line::beside(running, stating).await;
        // No progress may follow the run's end, nor hold it back for long.
        over.send_replace(true);
        let _ = telling.await;
        result?
    }
}

/// Send a run's progress in order, each under its own id. The hub's absence
/// says nothing about the tests, so it delays these events and nothing else.
/// After the program's end what is left has the wait then in force in all,
/// and is dropped.
pub(super) async fn tell(
    h: Bus,
    r: Value,
    mut queued: watch::Receiver<Changes>,
    over: tokio::sync::watch::Receiver<bool>,
    lane: Arc<Lane>,
) {
    let id = r["id"].as_str().unwrap_or_default();
    let ended = || {
        let mut over = over.clone();
        async move { drop(over.wait_for(|over| *over).await) }
    };
    let late = async {
        ended().await;
        let clock = h.clock();
        let wait = chrono::Duration::seconds(lane.figures().progress_wait_seconds.into());
        clock.until(clock.now() + wait).await;
    };
    let send_all = async {
        let mut seq = 0;
        let mut last = None;
        while let Some(change) =
            next_change(&mut queued, last, || lane.figures().progress_per_minute).await
        {
            let draft = publish::progress(&r, seq, &change);
            seq += 1;
            let send = || async {
                if h.host().is_some() {
                    let current = get(h.as_ref(), id).await?.value;
                    if rescue::claim(&current) != rescue::claim(&r) || !pending(&current) {
                        return Ok(false);
                    }
                }
                h.publish(draft.clone()).await?;
                Ok(true)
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
            last = Some(Instant::now());
            if matches!(sent, Ok(false)) {
                return;
            }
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

#[test]
fn the_usual_length_is_the_median_of_the_passes_of_the_same_tests() {
    let run = json!({"host":"test-a","repo":"demo","unit":"builder","platform":"linux",
        "arch":"x86_64","kind":"release","purpose":"gate","worktree_trigger":"full","build":"b1",
        "asked":{"event":{}}});
    let pass = |ms: u64, change: &dyn Fn(&mut Value)| {
        let mut v = run.clone();
        v["status"] = "pass".into();
        v["recipe_rev"] = 7.into();
        v["wall_ms"] = ms.into();
        change(&mut v);
        v
    };
    let of = |r: &Value, runs: &[Value]| usual_ms(r, Some(7), runs);
    assert_eq!(of(&run, &[]), None);
    // The purpose and the build do not change what a whole recipe runs.
    let mut runs = vec![
        pass(900, &|_| {}),
        pass(100, &|v| v["purpose"] = "artifact".into()),
        pass(300, &|v| v["build"] = "b2".into()),
    ];
    let others: [&dyn Fn(&mut Value); 11] = [
        &|v| v["status"] = "fail".into(),
        &|v| v["reused"] = json!({"from":"x"}),
        &|v| v["replaced"] = json!({"by":"x"}),
        &|v| v["recipe_rev"] = 8.into(),
        &|v| v["host"] = "test-b".into(),
        &|v| v["unit"] = "tester".into(),
        &|v| v["times"] = 2.into(),
        &|v| v["worktree_trigger"] = "nightly".into(),
        &|v| v["test_plan"] = json!([{"name":"unit","selection":"unrelated"}]),
        &|v| v["asked"]["event"]["steps"] = json!(["unit"]),
        &|v| v["asked"]["event"]["steps"] = "unreadable".into(),
    ];
    for other in others {
        let other = pass(1, other);
        assert_eq!(of(&run, std::slice::from_ref(&other)), None, "{other}");
        runs.push(other);
    }
    assert_eq!(of(&run, &runs), Some(300));
    // The names of a role's own tests say nothing beyond their build.
    let custom = |v: &mut Value| {
        v["kind"] = "custom".into();
        v["purpose"] = "custom".into();
        v["asked"]["event"]["steps"] = json!(["probe"]);
    };
    let mut probe = run.clone();
    custom(&mut probe);
    let here = pass(50, &custom);
    let mut elsewhere = here.clone();
    elsewhere["build"] = "b2".into();
    assert_eq!(of(&probe, &[elsewhere]), None);
    assert_eq!(of(&probe, &[here]), Some(50));
}

crate::integration_items!("src_service_progress.rs");
