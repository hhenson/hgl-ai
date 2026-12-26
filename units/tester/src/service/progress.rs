use super::*;

/// One statement of progress until it is sent. The rest of its event is the
/// run's own and is added then, so a hub that is slow holds back no copies.
pub(super) struct Change {
    pub passed: u64,
    pub failed: u64,
    pub left: u64,
    pub suite: Option<String>,
}

/// The rows of a run that goes on, as its record states them.
#[derive(Clone, PartialEq)]
struct Rows {
    steps: Value,
    waiting_jobs: Value,
    held_jobs: Value,
    total: Option<u32>,
}

impl Rows {
    fn of(s: &Summary, roots: &[&std::path::Path]) -> Self {
        Self {
            steps: json!(crate::client::summary::shared_steps(&s.steps, roots)),
            waiting_jobs: json!(s.waiting_jobs),
            held_jobs: json!(s.held_jobs),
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
    for (row, field) in [
        (&progress.steps[0], "log"),
        (&progress.steps[0], "artifacts"),
        (&progress.steps[0]["first_attempt"], "artifacts"),
    ] {
        assert!(row[field].is_null());
    }
}

/// Keep the record's rows at the driver's last ones. While the hub is slow a
/// later state takes the place of an earlier one, and the program goes on.
async fn keep_rows(h: &dyn Hub, id: &str, mut rows: tokio::sync::watch::Receiver<Option<Rows>>) {
    let mut stated = None;
    while rows.changed().await.is_ok() {
        if *rows.borrow() == stated {
            continue;
        }
        let write = || async {
            let now = rows.borrow().clone();
            if let Some(now) = &now {
                amend(h, id, |r| {
                    ensure!(r["status"] == "running", "ended");
                    for (field, jobs) in [
                        ("waiting_jobs", &now.waiting_jobs),
                        ("held_jobs", &now.held_jobs),
                    ] {
                        if jobs == &json!({}) {
                            r.as_object_mut().unwrap().remove(field);
                        } else {
                            r[field] = jobs.clone();
                        }
                    }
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

/// How long a run like `r` usually takes: the median of the passes that this
/// host has of the same tests, by the recipe that `r` is about to follow.
fn usual_ms(r: &Value, recipe: Option<u64>, runs: &[Value]) -> Option<u64> {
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
    let own = scope(r)?;
    let like = |v: &&Value| {
        let same = ["host", "repo", "unit", "platform", "arch", "kind"];
        v["status"] == "pass"
            && v["reused"].is_null()
            && v["replaced"].is_null()
            && v["recipe_rev"].as_u64() == recipe
            && same.iter().all(|k| v[k] == r[k])
            // A role's own tests can have one name and differ in each build.
            && (r["purpose"] != "custom" || v["build"] == r["build"])
            && scope(v).as_ref() == Some(&own)
    };
    let mut times: Vec<_> = runs
        .iter()
        .filter(like)
        .filter_map(|v| v["wall_ms"].as_u64())
        .collect();
    times.sort_unstable();
    times.get(times.len() / 2).copied()
}

/// State the usual length once. It is for readers alone, so nothing waits for
/// it: a run that ends first goes without.
async fn state_usual(h: &dyn Hub, r: &Value, recipe: Option<u64>) {
    let id = r["id"].as_str().unwrap_or_default();
    let state = || async {
        if let Some(ms) = usual_ms(r, recipe, &records(h).await?) {
            advance(h, id, |r| r["usual_ms"] = ms.into()).await?;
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
        let (send, queued) = tokio::sync::mpsc::unbounded_channel();
        let (over, stop) = tokio::sync::watch::channel(false);
        let id = field(r, "id")?;
        let record = h.clone();
        let telling = tokio::spawn(tell(h, r.clone(), queued, stop, self.lane.clone()));
        let recipe = job.meta.recipe_rev;
        let (rows, stated) = tokio::sync::watch::channel(None);
        let own = self.lane.clone();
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
                changes.extend(now.difference(&running).map(|v| Some(v.clone())));
                // Suites that end without a start change the count alone.
                if changes.is_empty() && left != stated {
                    changes.push(now.first().cloned());
                }
                stated = left;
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
        });
        // The result has every row, so its write need not wait for these.
        let stating = async {
            let rows = keep_rows(record.as_ref(), id, stated);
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
async fn tell(
    h: Bus,
    r: Value,
    mut queued: tokio::sync::mpsc::UnboundedReceiver<Change>,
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

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::{cut::Cut, examples::Examples};
    use hgl_ai_kit::testing::player::Player;
    use std::path::{Path, PathBuf};

    const PROGRESS: &str = "evt.tester.progress";

    /// A run with three events of progress that were not sent yet.
    struct Run {
        p: Player,
        hub: Arc<Cut>,
        over: tokio::sync::watch::Sender<bool>,
        dir: tempfile::TempDir,
    }

    fn host_file(dir: &Path, wait: u32) -> PathBuf {
        let path = dir.join("host.toml");
        let text = format!("[tester]\nhost='test-a'\nroot={dir:?}\nprogress_wait_seconds={wait}\n");
        std::fs::write(&path, text).unwrap();
        path
    }

    impl Run {
        fn new(wait: u32, over: bool) -> (Self, impl Future<Output = ()>) {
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
            let (over, stop) = tokio::sync::watch::channel(over);
            let dir = tempfile::tempdir().unwrap();
            let path = host_file(dir.path(), wait);
            let mut cfg: lane::Settings = hgl_ai_kit::settings::load_from(&path, "tester").unwrap();
            cfg.host_file = Some(path);
            let lane = Arc::new(Lane::new(cfg).unwrap());
            let telling = tell(hub.clone(), run, queued, stop, lane);
            (Self { p, hub, over, dir }, telling)
        }
        fn sent(&self) -> usize {
            let stored = self.p.hub.stored();
            let sent = stored.iter().filter_map(|m| m.decode().ok());
            sent.filter(|m| m.env.kind == PROGRESS).count()
        }
    }

    #[tokio::test]
    async fn progress_left_at_the_end_is_sent_unless_the_hub_refuses_it() {
        let (run, telling) = Run::new(0, true);
        telling.await;
        assert_eq!(run.sent(), 3);
        // One attempt each, and none after the first that fails.
        let (run, telling) = Run::new(5, true);
        run.p.hub.cut(PROGRESS, 0);
        telling.await;
        assert_eq!(run.sent(), 0);
    }

    #[tokio::test]
    async fn a_hub_that_never_answers_holds_an_ended_run_for_the_set_wait() {
        let (run, telling) = Run::new(5, true);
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

    #[tokio::test]
    async fn the_wait_is_the_one_in_force_when_the_program_ends() {
        let (run, telling) = Run::new(600, false);
        run.hub.stall_publish(PROGRESS);
        tokio::pin!(telling);
        assert!(futures::poll!(&mut telling).is_pending());
        host_file(run.dir.path(), 5);
        run.over.send_replace(true);
        assert!(futures::poll!(&mut telling).is_pending());
        run.p.clock.advance(chrono::Duration::seconds(5));
        assert!(futures::poll!(&mut telling).is_ready());
        assert_eq!(run.sent(), 0);
    }
}
