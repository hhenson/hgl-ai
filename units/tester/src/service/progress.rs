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
#[derive(Clone, PartialEq)]
pub(super) struct Change {
    pub passed: u64,
    pub failed: u64,
    pub left: u64,
    pub suite: Option<String>,
}

impl Change {
    fn of(summary: &Summary, left: u64, suite: Option<String>) -> Self {
        Self {
            passed: summary.tests.passed,
            failed: summary.tests.failed,
            left,
            suite,
        }
    }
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

/// Turn driver snapshots into progress, preserving suite boundaries.
struct Snapshots {
    send: watch::Sender<Changes>,
    running: BTreeSet<String>,
    previous_left: Option<u64>,
    last: Option<Change>,
    times: u64,
}

impl Snapshots {
    fn new(send: watch::Sender<Changes>, times: u32) -> Self {
        Self {
            send,
            running: BTreeSet::new(),
            previous_left: None,
            last: None,
            times: u64::from(times),
        }
    }

    fn update(&mut self, summary: &Summary) -> bool {
        let running: BTreeSet<_> = summary
            .steps
            .iter()
            .filter(|row| row.status == StepStatus::Running)
            .map(|row| row.name.clone())
            .collect();
        let done = summary
            .steps
            .iter()
            .filter(|row| row.status != StepStatus::Running)
            .count();
        let left = (summary.total_steps.unwrap_or_default() as usize).saturating_sub(done) as u64
            * self.times;
        let mut suites = Vec::new();
        if self.previous_left.is_none() {
            suites.push(None);
        }
        suites.extend(
            self.running
                .difference(&running)
                .map(|_| running.first().cloned()),
        );
        let started = running.difference(&self.running).next().is_some();
        suites.extend(
            running
                .difference(&self.running)
                .map(|name| Some(name.clone())),
        );
        // A suite can end without starting and change only the count.
        let immediate = !suites.is_empty() || self.previous_left != Some(left);
        if suites.is_empty() {
            suites.push(running.first().cloned());
        }
        for suite in suites {
            self.push(Change::of(summary, left, suite), immediate);
        }
        self.previous_left = Some(left);
        self.running = running;
        started
    }

    /// State the final counts, unless the last statement already has them.
    fn finish(&mut self, summary: &Summary) {
        let change = Change::of(summary, 0, None);
        if self.last.as_ref() != Some(&change) {
            self.push(change, true);
            return;
        }
        // One that still waits for the rate limit goes out now.
        self.send.send_if_modified(|queue| {
            let back = queue.get_mut().unwrap().back_mut();
            back.is_some_and(|(_, immediate)| !std::mem::replace(immediate, true))
        });
    }

    fn push(&mut self, change: Change, immediate: bool) {
        self.last = Some(change.clone());
        enqueue(&self.send, change, immediate);
    }
}

pub(super) async fn next_change(
    queued: &mut watch::Receiver<Changes>,
    last: Option<Instant>,
    rate: &mut watch::Receiver<u32>,
) -> Option<Change> {
    loop {
        let per_minute = *rate.borrow_and_update();
        let due = last.map(|last| {
            last + Duration::from_nanos(60_000_000_000_u64.div_ceil(u64::from(per_minute)))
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
            Ok(()) = rate.changed(), if wait.is_some() => {}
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

    #[tokio::test(start_paused = true)]
    async fn ordinary_progress_folds_and_follows_the_live_rate() {
        let (send, mut queued) = watch::channel(Changes::default());
        let (set_rate, mut rate) =
            watch::channel(crate::config::Figures::default().progress_per_minute);
        assert_eq!(*rate.borrow(), 4);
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
            next_change(&mut queued, None, &mut rate)
                .await
                .unwrap()
                .passed,
            1
        );
        {
            let last = Some(Instant::now());
            update(2, false);
            let pending = next_change(&mut queued, last, &mut rate);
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
        let pending = next_change(&mut queued, last, &mut rate);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        tokio::time::advance(Duration::from_secs(5)).await;
        set_rate.send_replace(12);
        let std::task::Poll::Ready(Some(change)) = futures::poll!(&mut pending) else {
            panic!("the new rate should make the latest update eligible");
        };
        assert_eq!(change.passed, 4);
    }

    #[tokio::test(start_paused = true)]
    async fn suite_changes_and_final_counts_replace_pending_ordinary_progress() {
        let (send, mut queued) = watch::channel(Changes::default());
        let (_set_rate, mut rate) = watch::channel(4);
        let mut snapshots = Snapshots::new(send, 1);
        let mut summary: Summary = serde_json::from_value(json!({
            "v":1, "id":"20261218-000000-001102", "repo":"demo", "host":"lab1",
            "platform":"linux", "executor":"local", "status":"running",
            "started_at":"20261218T000000Z", "log_dir":"logs", "total_steps":2,
            "steps":[]
        }))
        .unwrap();

        snapshots.update(&summary);
        let first = next_change(&mut queued, None, &mut rate).await.unwrap();
        assert_eq!(
            (first.passed, first.failed, first.left, first.suite),
            (0, 0, 2, None)
        );
        let now = Instant::now();

        summary
            .steps
            .push(crate::build::StepSummary::new("first", StepStatus::Running));
        snapshots.update(&summary);
        let started = next_change(&mut queued, Some(now), &mut rate)
            .await
            .unwrap();
        assert_eq!(started.suite.as_deref(), Some("first"));
        summary.tests.passed = 1;
        snapshots.update(&summary);
        {
            let pending = next_change(&mut queued, Some(now), &mut rate);
            tokio::pin!(pending);
            assert!(futures::poll!(&mut pending).is_pending());

            summary.tests.passed = 3;
            summary.tests.failed = 1;
            summary.steps[0].status = StepStatus::Fail;
            snapshots.update(&summary);
            let ended = pending.await.unwrap();
            assert_eq!(
                (ended.passed, ended.failed, ended.left, ended.suite),
                (3, 1, 1, None)
            );
        }

        summary.tests.passed = 4;
        snapshots.update(&summary);
        let pending = next_change(&mut queued, Some(now), &mut rate);
        tokio::pin!(pending);
        assert!(futures::poll!(&mut pending).is_pending());
        summary.tests.passed = 5;
        summary.tests.failed = 2;
        summary.status = crate::build::BuildStatus::Fail;
        snapshots.finish(&summary);
        drop(snapshots);
        let final_state = pending.await.unwrap();
        assert_eq!(
            (
                final_state.passed,
                final_state.failed,
                final_state.left,
                final_state.suite
            ),
            (5, 2, 0, None)
        );
        assert_eq!(Instant::now(), now);
    }

    #[test]
    fn final_counts_are_stated_once() {
        // With `pending`, an ordinary update with the final counts still waits.
        for pending in [false, true] {
            let (send, queued) = watch::channel(Changes::default());
            let mut snapshots = Snapshots::new(send, 1);
            let mut summary: Summary = serde_json::from_value(json!({
                "v":1, "id":"20261218-000000-001102", "repo":"demo", "host":"lab1",
                "platform":"linux", "executor":"local", "status":"running",
                "started_at":"20261218T000000Z", "log_dir":"logs", "total_steps":1,
                "steps":[{"name":"only", "status":"running"}]
            }))
            .unwrap();
            snapshots.update(&summary);
            summary.steps[0].status = StepStatus::Pass;
            summary.tests.passed = 1;
            snapshots.update(&summary);
            if pending {
                summary.tests.passed = 2;
                snapshots.update(&summary);
            }
            let stated = || {
                let state = queued.borrow();
                let queue = state.lock().unwrap();
                let row = |(c, immediate): &(Change, bool)| (c.passed, c.left, *immediate);
                queue.iter().map(row).collect::<Vec<_>>()
            };
            let mut expected = stated();
            assert_eq!(expected.last(), Some(&(summary.tests.passed, 0, !pending)));
            snapshots.finish(&summary);
            expected.last_mut().unwrap().2 = true;
            assert_eq!(stated(), expected);
        }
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
    comparable_passes(r, runs, true)
}

/// Candidates whose packed selection can establish that the same steps ran.
pub(super) fn comparable_passes<'a>(
    r: &Value,
    runs: impl Iterator<Item = &'a Value>,
    same_plan: bool,
) -> Vec<&'a Value> {
    // What runs. A record that cannot tell is like no other.
    let scope = |v: &Value| {
        let named = plan::selectors(v).ok()?.map(BTreeSet::from_iter);
        let trigger = match &v["worktree_trigger"] {
            Value::Null => json!("full"),
            trigger => trigger.clone(),
        };
        let left_out = same_plan.then(|| v["test_plan"].clone());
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
            && v["retry_steps"] == r["retry_steps"]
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
fn usual_ms<'a>(
    r: &Value,
    recipe: Option<u64>,
    runs: impl Iterator<Item = &'a Value>,
) -> Option<u64> {
    median_ms(&passes(r, runs), recipe)
}

/// State the usual length once. It is for readers alone, so nothing waits for
/// it: a run that ends first goes without.
async fn state_usual(worker: &Worker, h: &dyn Hub, r: &Value, recipe: Option<u64>) {
    let id = r["id"].as_str().unwrap_or_default();
    let state = || async {
        let ms = {
            let saved = worker.history(h).await?;
            usual_ms(r, recipe, saved.values().map(|d| &d.value))
        };
        if let Some(ms) = ms {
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
        let telling = tell(h.clone(), r.clone(), queued, stop, self.lane.clone());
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
        self.guard_launches(&h, r, &cancel)?;
        let running = tokio::task::spawn_blocking(move || {
            let mut snapshots = Snapshots::new(send, job.opts.times);
            let mut progress = |s: &Summary| {
                let _ = crate::store::write_status(&job.opts.log_dir, s);
                rows.send_replace(Some(own.with_roots(|roots| Rows::of(s, roots))));
                if snapshots.update(s) {
                    line.send_modify(|line| line.starts += 1);
                }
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
            snapshots.finish(&d.summary);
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
            tokio::join!(rows, state_usual(self, record.as_ref(), r, recipe));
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
        let mut rate = lane.progress_rate();
        while let Some(change) = next_change(&mut queued, last, &mut rate).await {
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
    let of = |r: &Value, runs: &[Value]| usual_ms(r, Some(7), runs.iter());
    assert_eq!(of(&run, &[]), None);
    let partial = pass(12, &|v| v["retry_steps"] = json!(["last"]));
    assert_eq!(of(&run, std::slice::from_ref(&partial)), None);
    assert_eq!(of(&partial, std::slice::from_ref(&run)), None);
    assert_eq!(of(&partial, std::slice::from_ref(&partial)), Some(12));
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

#[tokio::test(start_paused = true)]
async fn execution_reads_only_its_own_run_to_state_the_actual_recipe_time() {
    let e = crate::examples::Examples::new();
    let p = hgl_ai_kit::testing::player::Player::new(&e.roots()).unwrap();
    let h = p.connect("tester");
    let cut = crate::cut::Cut::new(h.clone());
    let run = json!({"id":"20261218-181500-000001","host":"test-a","repo":"demo",
        "unit":"builder","platform":"linux","arch":"x86_64","kind":"release",
        "status":"running","asked":{"event":{}}});
    let id = field(&run, "id").unwrap();
    h.doc_create(&key(id), run.clone()).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cfg = json!({"host":"test-a","root":dir.path()});
    let worker = Worker::new(Lane::new(serde_json::from_value(cfg).unwrap()).unwrap());
    worker.history(cut.as_ref()).await.unwrap();
    for n in 0..10 {
        let mut pass = run.clone();
        let old = format!("20261217-181500-{n:06}");
        pass["id"] = old.clone().into();
        pass["status"] = "pass".into();
        pass["recipe_rev"] = n.into();
        pass["wall_ms"] = (100 + n).into();
        h.doc_create(&key(&old), pass).await.unwrap();
    }
    state_usual(&worker, cut.as_ref(), &run, Some(7)).await;
    assert_eq!(cut.holds.load(Ordering::SeqCst), 1);
    assert_eq!(get(h.as_ref(), id).await.unwrap().value["usual_ms"], 107);
    assert_eq!(cut.reads.load(Ordering::SeqCst), 1);
}
