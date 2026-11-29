//! Live tests against a real `nats-server -js` on a free loopback port with a temporary
//! store; GitHub is scripted. Skipped, with the reason printed, when `nats-server` is not on
//! `PATH`.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_bus::{Bus, ProvisionOptions};
use hgl_ai_proto::{Kind, Note, Seat};

use crate::backlog::Backlog;
use crate::coord::{self, CoordOpts};
use crate::exec::fake::FakeGh;
use crate::lock::LandLock;
use crate::table::Table;
use crate::testutil::{empty_intake, fixture, intake_node, settings, without_receipts};
use crate::{Error, land, state, store};

struct Hub {
    child: Child,
    _dir: tempfile::TempDir,
    url: String,
}

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn on_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn hub() -> Option<Hub> {
    let Some(bin) = on_path("nats-server") else {
        eprintln!("skipped: nats-server is not on PATH");
        return None;
    };
    let dir = tempfile::tempdir().unwrap();
    let child = Command::new(bin)
        .args(["-js", "-a", "127.0.0.1", "-p", "-1"])
        .arg("-sd")
        .arg(dir.path().join("store"))
        .arg("--ports_file_dir")
        .arg(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ports = dir.path().join(format!("nats-server_{}.ports", child.id()));
    let mut h = Hub {
        child,
        _dir: dir,
        url: String::new(),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    h.url = loop {
        let found = std::fs::read_to_string(&ports)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["nats"][0].as_str().map(String::from));
        if let Some(u) = found {
            break u;
        }
        assert!(
            Instant::now() < deadline,
            "nats-server did not report its port"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    Some(h)
}

async fn bus(h: &Hub) -> Bus {
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    b.provision().await.unwrap();
    b
}

#[tokio::test]
async fn compare_and_set_writers() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let r1 = store::put_latest(&b, "hold", "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let r2 = store::put_latest(&b, "hold", "2100-01-01T01:00:00Z")
        .await
        .unwrap();
    assert!(r2 > r1);
    assert!(
        !store::clear_if(&b, "hold", "2100-01-01T00:00:00Z")
            .await
            .unwrap(),
        "renewed by another writer"
    );
    assert!(
        store::clear_if(&b, "hold", "2100-01-01T01:00:00Z")
            .await
            .unwrap()
    );
    assert!(b.state_get("hold").await.unwrap().is_none());
    for i in 0..5 {
        store::append_bounded(&b, "landed.log", &format!("line {i}"), 3)
            .await
            .unwrap();
    }
    assert_eq!(
        b.state_get("landed.log").await.unwrap().unwrap().value,
        "line 2\nline 3\nline 4\n"
    );
}

#[tokio::test]
async fn a_round_writes_the_table_alerts_and_hold() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    store::put_latest(&b, state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();

    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let t = Table::parse(&b.state_get(state::KEY_PRS).await.unwrap().unwrap().value);
    assert_eq!(t.rows.len(), 6);
    assert_eq!(t.rate.as_ref().map(|r| r.remaining), Some(4945));
    assert!(b.state_get(state::KEY_HOLD).await.unwrap().is_none());
    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let firsts: Vec<String> = got
        .iter()
        .map(|d| d.note.body.lines().next().unwrap_or("").to_string())
        .collect();
    assert_eq!(got.len(), 2, "{firsts:?}");
    assert!(
        got.iter()
            .all(|d| d.note.kind == Kind::Note && d.note.sender.as_str() == "coord")
    );
    assert!(
        firsts[0].starts_with("[coord] Alert: alpha#11"),
        "{firsts:?}"
    );
    for d in &got {
        d.ack().await.unwrap();
    }

    // The allowance runs low: the round writes `hold`; the backlog round and the next round
    // do not run.
    let low = fixture("coord-batch.json")
        .replace("\"remaining\": 4945", "\"remaining\": 40")
        .replace("2026-01-05T12:55:49Z", "2100-01-01T00:00:00Z");
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &low);
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        b.state_get(state::KEY_HOLD).await.unwrap().unwrap().value,
        "2100-01-01T00:00:00Z"
    );
    assert!(!gh.calls().iter().any(|c| c.contains("query Backlog")));
    assert!(
        b.state_get(state::KEY_BACKLOG).await.unwrap().is_some(),
        "from the first run"
    );
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &low);
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(
        !gh.calls().iter().any(|c| c.contains("graphql")),
        "no round under a hold"
    );
}

/// A backlog round writes `backlog` and one `HGL_METRICS` sample per repository for the day;
/// the next round rewrites the same keys.
#[tokio::test]
async fn a_backlog_round_writes_the_queue_and_the_day() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let both = || {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(3).to_string())
            .on("graphql", &fixture("coord-batch.json"))
    };
    coord::run(&both(), &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let text = b
        .state_get(state::KEY_BACKLOG)
        .await
        .unwrap()
        .unwrap()
        .value;
    let got = Backlog::parse(&text);
    let want = Backlog::parse(&fixture("backlog-batch.backlog"));
    assert_eq!(got.queue, want.queue);
    assert_eq!((&got.open, &got.labels), (&want.open, &want.labels));
    let day = chrono::Utc::now().format("%Y%m%d").to_string();
    let m = b.metrics().await.unwrap();
    let keys: Vec<String> = m.iter().map(|m| m.key()).collect();
    assert_eq!(
        keys,
        ["alpha", "beta", "gamma"].map(|r| format!("{r}.{day}"))
    );
    assert_eq!((m[0].open, m[0].opened, m[0].closed), (9, 2, 1));
    assert_eq!(m[0].labels.get("good first issue"), Some(&2));
    assert_eq!(m[0].taken_at, got.read);

    // The next round rewrites the day's samples.
    let more = fixture("backlog-batch.json").replace("\"totalCount\": 9", "\"totalCount\": 10");
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &more)
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    let m = b.metrics().await.unwrap();
    assert_eq!(m.len(), 3);
    assert_eq!(m[0].open, 10);
    let text = b
        .state_get(state::KEY_BACKLOG)
        .await
        .unwrap()
        .unwrap()
        .value;
    assert!(text.contains("# open alpha 10\n"), "{text}");

    // Under a hold neither round runs.
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = both();
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(!gh.calls().iter().any(|c| c.contains("graphql")));
}

#[tokio::test]
async fn a_landing_is_recorded() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let sub = "{\"type\":\"submodule\",\"sha\":\"5555555555555555555555555555555555555555\"}";
    let gh = FakeGh::default()
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"cccccccccccccccccccccccccccccccccccccccc\"}}",
        )
        .on("contents/", sub);
    let merge = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";
    land::record(&gh, &s, &b, "alpha", 7, merge, None)
        .await
        .unwrap();
    land::record(&gh, &s, &b, "alpha", 8, merge, None)
        .await
        .unwrap();
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[1].ends_with(&format!(" alpha #8 {merge}")), "{log}");
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.starts_with("updated "), "{main}");
    assert!(main.contains("alpha main cccccccccccccccccccccccccccccccccccccccc\n"));
    assert!(main.contains("hgl-project pins hgl_spec 5555555555555555555555555555555555555555\n"));
}

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";

fn locked(r: Result<LandLock, Error>) -> String {
    match r {
        Err(Error::Locked(m)) => m,
        Err(e) => panic!("not Locked: {e}"),
        Ok(l) => panic!("acquired {}", l.name()),
    }
}

/// The landing lock is the hub's, so two connections (two hosts) exclude each other; it is
/// released after a landing however the landing ends.
#[tokio::test]
async fn the_landing_lock_excludes_across_connections() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let one = LandLock::acquire(&a, "alpha", "build-1 pid 1 (land alpha#7)", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(one.name(), "lock.land.alpha");
    let m = locked(LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await);
    assert!(
        m.contains("lock.land.alpha is held by build-1 pid 1 (land alpha#7)"),
        "{m}"
    );
    // Another repository's lock is free.
    LandLock::acquire(&b, "beta", "build-2", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
    // A waiter gets it once the holder releases.
    let waiter = tokio::spawn(async move {
        let l = LandLock::acquire(&b, "alpha", "build-2", Duration::from_secs(20)).await;
        (l.map(|l| l.name().to_string()), b)
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    one.release().await;
    let (got, b) = waiter.await.unwrap();
    assert_eq!(got.unwrap(), "lock.land.alpha");

    // The waiter's guard was dropped without `release`: the lease still goes.
    let end = Instant::now() + Duration::from_secs(10);
    let again = loop {
        match LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO).await {
            Ok(l) => break l,
            Err(Error::Locked(_)) if Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{e}"),
        }
    };

    // `merge-if-clean` is refused before any GitHub call while another landing holds it.
    let s = settings();
    let gh = FakeGh::default();
    let o = land::LandOpts::default();
    let r = land::merge_once(
        &gh,
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &land::LandOpts {
            lock_wait: Duration::ZERO,
            ..o.clone()
        },
    )
    .await;
    assert!(matches!(r, Err(Error::Locked(_))), "{:?}", r.err());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    again.release().await;

    // A landing that fails part way releases the lock before it returns.
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(matches!(r, Err(Error::Command { .. })), "{:?}", r.err());
    assert!(!gh.calls().is_empty());
    LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO)
        .await
        .expect("released after the failed landing")
        .release()
        .await;
}

/// A held lock is refreshed in the background, so it outlives the bucket's `max_age`.
#[tokio::test]
async fn a_held_landing_lock_is_refreshed() {
    let Some(h) = hub() else { return };
    let a = Bus::connect_url(&h.url, None).await.unwrap();
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    let held = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "build-1",
        Duration::ZERO,
        Duration::from_millis(200),
    )
    .await
    .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        locked(LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    held.release().await;
    LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
}

/// `merge-async`'s answer for a merge done at once.
const MERGED_ASYNC: &str = "{\"status\":\"merged\",\"details\":{\"message\":\"merged\"}}";

/// A scripted GitHub under which the gate merges `alpha#7` at `HEAD`.
fn mergeable() -> FakeGh {
    FakeGh::default()
        .on("pulls/7/merge-async", MERGED_ASYNC)
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on(
            "Accept: application/vnd.github.v3.diff",
            &fixture("pr.diff"),
        )
        .on("pulls/7", &fixture("pr-open.json"))
        .on("issues/7/comments", &fixture("comments-clean.json"))
        .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
        .on("check-runs", "{\"check_runs\":[]}")
        .on("/status?per_page", "{\"statuses\":[]}")
        .on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        )
        .on(
            "graphql",
            "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"nodes\":[]}}}}}",
        )
}

/// A landing lock that expired and was taken by another holder stops the landing before
/// the merge, and after a merge before `landed.log` and `main` (exit 3 at the command line).
#[tokio::test]
async fn a_lost_landing_lock_stops_the_landing() {
    let Some(h) = hub() else { return };
    let a = Bus::connect_url(&h.url, None).await.unwrap();
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    // Never refreshed in the background: it expires after the bucket's max_age.
    let held = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "build-1",
        Duration::ZERO,
        Duration::from_secs(3600),
    )
    .await
    .unwrap();
    held.confirm("the test").await.expect("still ours");
    let end = Instant::now() + Duration::from_secs(20);
    let other = loop {
        match LandLock::acquire(&b, "alpha", "build-2", Duration::ZERO).await {
            Ok(l) => break l,
            Err(Error::Locked(_)) if Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => panic!("{e}"),
        }
    };
    let lost = |r: Result<(), Error>| match r {
        Err(Error::LeaseLost(m)) => m,
        Err(e) => panic!("not LeaseLost: {e}"),
        Ok(()) => panic!("confirmed a lost lease"),
    };
    let m = lost(held.confirm("merging alpha #7").await);
    assert_eq!(
        m,
        "the landing lock lock.land.alpha is no longer ours (it expired or another holder took it); stopped before merging alpha #7"
    );

    // The gate would merge; the lost lock stops it before the merge call.
    let s = without_receipts(settings(), &["alpha"]);
    let gh = mergeable();
    let o = land::LandOpts::default();
    let r = land::merge_locked(&gh, &s, &a, "alpha", 7, HEAD, &o, &held).await;
    assert!(
        matches!(&r, Err(Error::LeaseLost(m)) if m.ends_with("stopped before merging alpha #7")),
        "{:?}",
        r.err()
    );
    assert!(gh.calls().iter().any(|c| c.contains("pulls/7")));
    assert!(
        !gh.calls().iter().any(|c| c.contains("/merge")),
        "{:?}",
        gh.calls()
    );

    // Merged already: nothing is recorded under a lost lock.
    let gh = mergeable().on("contents/", "{}");
    let m = crate::gate::LandedMerge::for_test(HEAD, "01e99ea5e46457bac035ca8a2699b6b6575b32ed");
    let merged = crate::gate::Outcome::landed(crate::gate::Kind::Merged, "merged".into(), &m);
    let mut p = crate::progress::Progress::intent(HEAD);
    let mut lines = Vec::new();
    let r = land::after_merge(
        &gh, &s, &a, "alpha", 7, &merged, &m, &o, &held, &mut p, &mut lines,
    )
    .await;
    match r {
        Err(Error::LeaseLost(m)) => assert!(
            m.ends_with(
                "stopped before writing landed.log: alpha #7 is merged at 01e99ea5; landed.log, main and the landed notes are not written"
            ),
            "{m}"
        ),
        other => panic!("{:?}", other.err()),
    }
    assert!(a.state_get(state::KEY_LANDED).await.unwrap().is_none());
    assert!(a.state_get(state::KEY_MAIN).await.unwrap().is_none());
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    held.release().await;
    // The release of a lost lock leaves the new holder's lease alone.
    locked(LandLock::acquire(&a, "alpha", "build-1", Duration::ZERO).await);
    other.release().await;
}

/// A hold that outlasts the landing's time stops it without running the gate (exit 3).
#[tokio::test]
async fn a_hold_at_the_deadline_stops_the_landing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let s = settings();
    let gh = FakeGh::default();
    let o = land::LandOpts {
        timeout: Duration::from_millis(300),
        interval: Duration::from_millis(100),
        ..land::LandOpts::default()
    };
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Hold);
    assert!(!l.outcome.satisfied());
    assert_eq!(
        l.outcome.line,
        "alpha #7: hold still active at the deadline (hold until 2100-01-01T00:00:00Z) HOLD"
    );
    assert!(l.after.is_empty());
    assert!(gh.calls().is_empty(), "no gate call: {:?}", gh.calls());
    // The lock was released.
    LandLock::acquire(&b, "alpha", "build-1", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
}

/// A JetStream API request over the plain NATS protocol (the hub here has no auth), for a
/// test to change the hub under the code it tests. Returns the reply's payload.
fn js_api(url: &str, subject: &str, payload: &str) -> String {
    use std::io::{BufRead, BufReader, Write};
    let addr = url.trim_start_matches("nats://");
    let stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut w = stream.try_clone().unwrap();
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(line.starts_with("INFO"), "{line}");
    write!(
        w,
        "CONNECT {{\"verbose\":false,\"pedantic\":false}}\r\nSUB _INBOX.t 1\r\nPUB {subject} _INBOX.t {}\r\n{payload}\r\nPING\r\n",
        payload.len()
    )
    .unwrap();
    loop {
        line.clear();
        r.read_line(&mut line).unwrap();
        if line.starts_with("MSG _INBOX.t") {
            line.clear();
            r.read_line(&mut line).unwrap();
            return line.trim().to_string();
        }
        assert!(!line.starts_with("-ERR"), "{line}");
    }
}

#[tokio::test]
async fn intake_suppresses_handled_items_and_only_announces_a_later_reopen() {
    use chrono::{TimeDelta, Utc};
    use hgl_ai_proto::{TaskKey, TreeRecord};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    b.tree_put(&TreeRecord {
        host: "host".into(),
        seat: Seat::new("w1").unwrap(),
        task: TaskKey {
            repo: "beta".into(),
            issue: 30,
        },
        review: false,
        path: "work".into(),
        branch: Some("codex/q30-fleet".into()),
        created_at: hgl_ai_proto::utc_now_stamp(),
        size_bytes: 0,
        families: Vec::new(),
        class: None,
        class_seq: None,
        seq: None,
        handoff_seq: None,
    })
    .await
    .unwrap();
    let recent = Utc::now() - TimeDelta::minutes(1);
    let old = recent - TimeDelta::days(3);
    let mut handoff = hgl_ai_proto::Note::new(
        s.controller.clone(),
        Seat::new("w2").unwrap(),
        Kind::Assign,
        "Assigned before the bridge registered its tree",
    );
    handoff.repo = Some("alpha".into());
    handoff.issue = 26;
    b.send(&handoff).await.unwrap();
    let mut labelled = intake_node(22, recent, recent);
    labelled["labels"]["nodes"] = json!([{ "name": "codex-priority" }]);
    let mut assigned = intake_node(23, recent, recent);
    assigned["assignees"]["totalCount"] = json!(1);
    let mut external = intake_node(24, old, recent);
    external["timelineItems"]["nodes"] = json!([{ "id": "reopen-24", "createdAt": recent }]);
    external["labels"]["nodes"] = json!([{ "name": "spec-refine" }]);
    let mut routed = intake_node(25, recent, recent);
    routed["reviewRequests"] = json!({ "totalCount": 1 });
    let mut fleet = intake_node(31, recent, recent);
    fleet["headRefName"] = json!("codex/q30-fleet");
    let mut fork = intake_node(32, recent, recent);
    fork["headRefName"] = json!("codex/q30-fleet");
    fork["isCrossRepository"] = json!(true);

    let mut response = empty_intake(3);
    response["data"]["r0"]["items"]["nodes"] = json!([
        intake_node(21, recent, recent),
        labelled,
        assigned,
        intake_node(26, recent, recent)
    ]);
    response["data"]["r1"]["items"]["nodes"] = json!([external, routed]);
    response["data"]["r2"]["items"]["nodes"] = json!([intake_node(30, recent, recent)]);
    response["data"]["r3"]["items"]["nodes"] = json!([fleet, fork]);
    let fake = |response: &serde_json::Value| {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &response.to_string())
            .on("graphql", &fixture("coord-batch.json"))
    };
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let triage = Seat::new("triage").unwrap();
    let notes = || b.read_notes(std::slice::from_ref(&triage), 1, 20, Duration::ZERO);

    let state = || async {
        let entry = b.state_get(crate::intake::KEY).await.unwrap().unwrap();
        serde_json::from_str::<serde_json::Value>(&entry.value).unwrap()
    };
    coord::run(&fake(&response), &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    let actual = notes().await.unwrap();
    assert_eq!(actual.len(), 1);
    let note = &actual[0].note;
    let body = note.body.as_str();
    assert_eq!(note.kind, Kind::Note);
    assert_eq!(note.sender, s.coord_seat);
    assert_eq!(body.lines().count(), 5, "{body}");
    assert!(body.contains("alpha#21 [new issue]"), "{body}");
    assert!(body.contains("alpha#24 [reopened PR] by contributor [spec-refine] [external, controller routes review to another model family]"), "{body}");
    assert!(body.contains("beta#31 [new PR] by contributor —"), "{body}");
    assert!(
        body.contains("beta#32 [new PR] by contributor [external"),
        "{body}"
    );
    assert!(state().await["pending"].is_null());

    // A restart with the same events is silent. A later reopen of an already
    // announced item gets its own notification, even within the scan overlap.
    coord::run(&fake(&response), &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(notes().await.unwrap().len(), 1);
    response["data"]["r0"]["items"]["nodes"][0]["timelineItems"]["nodes"] =
        json!([{ "id": "reopen-21", "createdAt": recent + TimeDelta::seconds(1) }]);
    coord::run(&fake(&response), &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    let actual = notes().await.unwrap();
    assert_eq!(actual.len(), 2);
    assert_eq!(actual[1].note.body.lines().count(), 2);
    assert!(actual[1].note.body.contains("alpha#21 [reopened issue]"));
}

#[tokio::test]
async fn intake_retries_pending_delivery_and_checks_history_after_the_duplicate_window() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let triage = Seat::new("triage").unwrap();
    let mut note = hgl_ai_proto::Note::new(
        Seat::new("coord").unwrap(),
        triage.clone(),
        Kind::Note,
        "[coord] Intake (ROLE-3)\n- alpha#21",
    );
    let cursor = |note: &hgl_ai_proto::Note| serde_json::json!({ "through": null, "seen": {}, "pending": note });
    b.state_create(crate::intake::KEY, &cursor(&note).to_string())
        .await
        .unwrap();
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    let round = crate::intake::Round::load(Some(&b), chrono::Utc::now())
        .await
        .unwrap();
    assert!(round.from().is_none(), "retry before starting a new scan");
    assert!(round.retry(&b).await.is_err(), "the stream was deleted");
    b.provision().await.unwrap();
    let round = crate::intake::Round::load(Some(&b), chrono::Utc::now())
        .await
        .unwrap();
    round.retry(&b).await.unwrap();

    let entry = b.state_get(crate::intake::KEY).await.unwrap().unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&entry.value).unwrap()["pending"].is_null());
    note.created_at = "20260101T000000Z".into();
    b.state_update(
        crate::intake::KEY,
        &cursor(&note).to_string(),
        entry.revision,
    )
    .await
    .unwrap();
    // Publish with another ID so JetStream's current duplicate cache cannot
    // mask a duplicate send from recovery.
    b.send_with_id(&note, "published-before-restart")
        .await
        .unwrap();
    let round = crate::intake::Round::load(Some(&b), chrono::Utc::now())
        .await
        .unwrap();
    round.retry(&b).await.unwrap();
    let notes = b
        .read_notes(&[triage], 1, 20, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    let entry = b.state_get(crate::intake::KEY).await.unwrap().unwrap();
    assert!(serde_json::from_str::<serde_json::Value>(&entry.value).unwrap()["pending"].is_null());
}

/// Alerts from consecutive failed rounds survive a restart, even after the table advances.
#[tokio::test]
async fn alerts_from_consecutive_failed_rounds_survive_a_restart() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    store::put_latest(&b, state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let prs = fixture("coord-batch.json");
    let gh = |prs: &str| {
        FakeGh::default()
            .on("auth status", "")
            .on("query Backlog", &fixture("backlog-batch.json"))
            .on("query Intake", &empty_intake(3).to_string())
            .on("graphql", prs)
    };
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    let first = prs.replace("\"state\": \"FAILURE\"", "\"state\": \"SUCCESS\"");
    let mut ids = Vec::new();
    for (snapshot, expected) in [(&first, vec![11]), (&prs, vec![11, 12])] {
        let r = coord::run(&gh(snapshot), &s, Some(&b), &o, &mut Vec::new()).await;
        assert!(r.is_err(), "the sends failed");
        let t = Table::parse(&b.state_get(state::KEY_PRS).await.unwrap().unwrap().value);
        assert_eq!(t.rows.len(), 6);
        let kept = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap().value;
        let kept: Vec<hgl_ai_proto::Note> = serde_json::from_str(&kept).unwrap();
        assert_eq!(kept.iter().map(|n| n.issue).collect::<Vec<_>>(), expected);
        let stored_ids: Vec<_> = kept.iter().map(hgl_ai_proto::Note::msg_id).collect();
        assert!(stored_ids.starts_with(&ids), "the retry keeps the same ID");
        ids = stored_ids;
    }

    // The stream is back; a new run (a restarted service) sends them.
    b.provision().await.unwrap();
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();
    let offline = FakeGh::default()
        .on("auth status", "")
        .fail("graphql", "gh: Server Error (HTTP 502)");
    assert!(
        coord::run(&offline, &s, Some(&b), &o, &mut Vec::new())
            .await
            .is_err()
    );
    let got = inbox.fetch(10, Duration::from_secs(5)).await.unwrap();
    let firsts: Vec<String> = got
        .iter()
        .map(|d| d.note.body.lines().next().unwrap_or("").to_string())
        .collect();
    assert_eq!(got.len(), 2, "{firsts:?}");
    assert_eq!(got.iter().map(|d| d.note.msg_id()).collect::<Vec<_>>(), ids);
    assert!(
        firsts[0].starts_with("[coord] Alert: alpha#11"),
        "{firsts:?}"
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
    for d in &got {
        d.ack().await.unwrap();
    }
    // After recovery, an unchanged round sends nothing.
    coord::run(&gh(&prs), &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert!(
        inbox
            .fetch(10, Duration::from_millis(300))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_table_waits_for_a_durable_alert_queue() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let previous = fixture("coord-prev.prs");
    store::put_latest(&b, state::KEY_PRS, &previous)
        .await
        .unwrap();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let o = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let controller = Seat::new("controller").unwrap();
    let mut inbox = b.inbox(&controller).await.unwrap();

    // Keep the table writable while the stream refuses the alert queue subject.
    let info = js_api(&h.url, "$JS.API.STREAM.INFO.KV_HGL_STATE", "");
    let info: serde_json::Value = serde_json::from_str(&info).unwrap();
    let mut config = info["config"].clone();
    config["subjects"] = serde_json::json!(["$KV.HGL_STATE.prs", "$KV.HGL_STATE.hold"]);
    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.KV_HGL_STATE",
        &config.to_string(),
    );
    assert!(!reply.contains("\"error\""), "{reply}");

    let r = coord::run(&gh, &s, Some(&b), &o, &mut Vec::new()).await;
    assert!(r.is_err(), "writing the alert queue should fail");
    assert_eq!(
        b.state_get(state::KEY_PRS).await.unwrap().unwrap().value,
        previous
    );
    assert!(
        inbox
            .fetch(10, Duration::from_millis(300))
            .await
            .unwrap()
            .is_empty()
    );

    let reply = js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.KV_HGL_STATE",
        &info["config"].to_string(),
    );
    assert!(!reply.contains("\"error\""), "{reply}");
    coord::run(&gh, &s, Some(&b), &o, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        inbox.fetch(10, Duration::from_secs(2)).await.unwrap().len(),
        2
    );
}

#[tokio::test]
async fn an_overflowing_alert_queue_drops_the_oldest_and_drains_during_hold() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let previous = fixture("coord-prev.prs");
    b.state_create(state::KEY_PRS, &previous).await.unwrap();
    let large = "\"é".repeat(130_000);
    let legacy: Vec<_> = (1..=2)
        .map(|issue| {
            let mut note = Note::new(
                s.coord_seat.clone(),
                s.controller.clone(),
                Kind::Note,
                &large,
            );
            note.issue = issue;
            note
        })
        .collect();
    let saved = serde_json::to_string(&legacy).unwrap();
    b.state_create(coord::KEY_UNSENT, &saved).await.unwrap();
    let url = "https://github.com/o/alpha/pull/12";
    let prs = fixture("coord-batch.json").replace(
        &format!("\"{url}\""),
        &format!("\"{url}/{}\"", "x".repeat(12_000)),
    );
    let gh = FakeGh::default().on("auth status", "").on("graphql", &prs);
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");

    assert!(
        coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
            .await
            .is_err()
    );
    let current = b.state_get(state::KEY_PRS).await.unwrap().unwrap().value;
    assert_ne!(
        previous, current,
        "the bounded queue lets the table advance"
    );
    let entry = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    assert!(entry.value.len() <= hgl_ai_bus::MAX_VALUE_BYTES);
    let kept: Vec<Note> = serde_json::from_str(&entry.value).unwrap();
    assert_eq!(
        kept.iter().map(|n| n.issue).collect::<Vec<_>>(),
        [2, 11, 12, 0]
    );
    assert!(kept[3].body.contains("dropped 1 oldest"));

    b.provision().await.unwrap();
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let held = FakeGh::default().on("auth status", "");
    coord::run(&held, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(held.calls().len(), 1, "hold suppressed all GitHub reads");
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got.into_iter().map(|d| d.note).collect::<Vec<_>>(), kept);
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn an_invalid_alert_becomes_a_durable_dead_letter_after_five_failures() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let mut invalid = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "bad alert",
    );
    invalid.v = 0;
    invalid.repo = Some("alpha".to_string());
    invalid.issue = 11;
    let good = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "good alert",
    );
    b.state_create(
        coord::KEY_UNSENT,
        &serde_json::to_string(&[invalid, good.clone()]).unwrap(),
    )
    .await
    .unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = FakeGh::default().on("auth status", "");
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    for _ in 0..5 {
        let error = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Bus(hgl_ai_bus::BusError::Proto(_))));
    }
    let entry = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    let queued: Vec<Note> = serde_json::from_str(&entry.value).unwrap();
    let [report] = queued.as_slice() else {
        panic!("expected just the dead letter")
    };
    assert_eq!(report.issue, 11);
    assert!(report.body.starts_with("[coord] Dead letter:"));
    assert!(report.body.contains("unsupported version 0"));
    assert!(report.body.contains("bad alert"));

    let signed_out = FakeGh::default().fail("auth status", "bad credentials");
    let error = coord::run(&signed_out, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Auth(_)));
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(
        got.into_iter().map(|d| d.note).collect::<Vec<_>>(),
        [good, report.clone()]
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn alert_report_failures_drop_invalid_reports_and_retry_transient_failures() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let invalid = Note::new(
        s.coord_seat.clone(),
        Seat::owner(),
        Kind::Note,
        "[coord] Invalid report recipient",
    );
    let valid = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        "[coord] Dead letter: pending report",
    );
    let report = |note: &Note| {
        let mut value = serde_json::to_value(note).unwrap();
        value["report"] = true.into();
        value
    };
    let saved = serde_json::json!([report(&invalid), report(&valid)]);
    b.state_create(coord::KEY_UNSENT, &saved.to_string())
        .await
        .unwrap();
    b.state_create(state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let reply = js_api(&h.url, "$JS.API.STREAM.DELETE.HGL_NOTES", "");
    assert!(reply.contains("\"success\":true"), "{reply}");
    let gh = FakeGh::default().on("auth status", "");
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };

    let result = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new()).await;
    assert!(matches!(
        result,
        Err(Error::Bus(hgl_ai_bus::BusError::Proto(_)))
    ));
    let kept = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    let queued: Vec<Note> = serde_json::from_str(&kept.value).unwrap();
    assert_eq!(queued.as_slice(), std::slice::from_ref(&valid));

    let result = coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new()).await;
    assert!(matches!(
        result,
        Err(Error::Bus(hgl_ai_bus::BusError::Nats(_)))
    ));
    let retried = b.state_get(coord::KEY_UNSENT).await.unwrap().unwrap();
    assert_eq!(retried.revision, kept.revision);

    b.provision().await.unwrap();
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    let got = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(got.into_iter().map(|d| d.note).collect::<Vec<_>>(), [valid]);
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

#[tokio::test]
async fn malformed_alert_state_is_replaced_before_advancing_the_table() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    b.state_create(coord::KEY_UNSENT, "{").await.unwrap();
    b.state_create(state::KEY_PRS, &fixture("coord-prev.prs"))
        .await
        .unwrap();
    let mut s = settings();
    s.repos = ["alpha", "beta", "gamma"].map(String::from).to_vec();
    let gh = FakeGh::default()
        .on("auth status", "")
        .on("query Backlog", &fixture("backlog-batch.json"))
        .on("query Intake", &empty_intake(3).to_string())
        .on("graphql", &fixture("coord-batch.json"));
    let opts = CoordOpts {
        once: true,
        dry_run: false,
        interval: coord::MIN_INTERVAL,
    };
    let mut inbox = b.inbox(&s.controller).await.unwrap();
    coord::run(&gh, &s, Some(&b), &opts, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(
        inbox.fetch(10, Duration::from_secs(2)).await.unwrap().len(),
        2
    );
    assert!(b.state_get(coord::KEY_UNSENT).await.unwrap().is_none());
}

const MERGE: &str = "01e99ea5e46457bac035ca8a2699b6b6575b32ed";

async fn register_pr_author(b: &Bus, repo: &str) {
    let tree = hgl_ai_proto::TreeRecord {
        host: "build-1".into(),
        seat: Seat::new("w1").unwrap(),
        task: hgl_ai_proto::TaskKey {
            repo: repo.into(),
            issue: 980,
        },
        review: false,
        path: format!("/w/w1/{repo}-980"),
        branch: Some("codex/980-format-patterns".into()),
        created_at: "20260101T000000Z".into(),
        size_bytes: 0,
        families: vec![hgl_ai_proto::Family::Gpt],
        class: None,
        class_seq: None,
        seq: None,
        handoff_seq: None,
    };
    b.tree_put(&tree).await.unwrap();
}

/// The hub as a landing of `alpha#7` (issue 980) finds it: the author's tree with its
/// family, and a clean review receipt from another family among the controller's notes
/// (with notes that are not one for it around it).
async fn authored_and_reviewed(b: &Bus) {
    register_pr_author(b, "alpha").await;
    let controller = Seat::new("controller").unwrap();
    let note = |kind: Kind, from: &str, pr: u64, body: &str| {
        let mut n =
            hgl_ai_proto::Note::new(Seat::new(from).unwrap(), controller.clone(), kind, body);
        n.repo = Some("alpha".into());
        n.issue = pr;
        if kind.needs_head() {
            n.head = Some(HEAD.into());
        }
        n
    };
    let r = fixture("receipt.json");
    for n in [
        note(
            Kind::Receipt,
            "desk",
            7,
            "[desk] Sets: alpha#7 at 1f461fa7 on main 0a0a0a0a, exit 0: x",
        ),
        note(Kind::Receipt, "r1", 8, &r.replace("\"pr\": 7", "\"pr\": 8")),
        note(Kind::Ready, "w1", 7, "[codex] Ready: alpha#7"),
        note(
            Kind::Receipt,
            "r1",
            7,
            &format!("[claude] Receipt:\n```json\n{r}```\n"),
        ),
    ] {
        b.send(&n).await.unwrap();
    }
    let seen = crate::gate::receipts(b, &settings(), "alpha", 7)
        .await
        .unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].sender, "r1");
}

/// Everything the gate and the steps after the merge read, for `alpha#7` at `HEAD`; the
/// pull request reads `open` once (the gate), then `merged`. `after` goes first, so it can
/// fail a call once.
fn landing_gh(after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    entry_reads_gh(2, after)
}

/// [`landing_gh`] for `merge-if-clean`, whose one attempt reads the pull request open once
/// (the entry read the gate decides on) before the merge request.
fn merge_once_gh(after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    entry_reads_gh(1, after)
}

/// The pull request read open `open` times, then merged. `land` reads it twice before its
/// first merge request: the entry read, then the entry read again after the table.
fn entry_reads_gh(open: usize, after: impl FnOnce(FakeGh) -> FakeGh) -> FakeGh {
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let mut gh = FakeGh::default()
        .on("pulls/7/merge-async", MERGED_ASYNC)
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on(
            "Accept: application/vnd.github.v3.diff",
            &fixture("pr.diff"),
        )
        .on("issues/7/comments", &fixture("comments-clean.json"))
        .on("compare/", "{\"ahead_by\":0,\"files\":[]}")
        .on("check-runs", "{\"check_runs\":[]}")
        .on("/status?per_page", "{\"statuses\":[]}")
        .on(
            "graphql",
            "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"nodes\":[]}}}}}",
        );
    for _ in 0..open {
        gh = gh.once("pulls/7", &fixture("pr-open.json"));
    }
    after(gh)
        .once("git/ref/heads/main", main)
        .on("pulls/7", &fixture("pr-merged.json"))
        .on("git/ref/heads/main", main)
}

async fn landed_notes(b: &Bus) -> Vec<(String, u64)> {
    let all = b
        .read_notes(
            &[Seat::new("w1").unwrap(), Seat::broadcast()],
            1,
            100,
            Duration::ZERO,
        )
        .await
        .unwrap();
    all.into_iter()
        .filter(|n| n.note.kind == Kind::Landed)
        .map(|n| (n.note.recipient.to_string(), n.note.issue))
        .collect()
}

fn posts(gh: &FakeGh, what: &str) -> usize {
    gh.calls()
        .iter()
        .filter(|c| c.contains(what) && (c.contains("-X POST") || c.contains("-X PUT")))
        .count()
}

/// An accepted `merge-async` still pending at the deadline (#21): not refused, the landing
/// record is kept and the lock released; a later run that finds the pull request merged
/// finishes the landing.
#[tokio::test]
async fn a_merge_still_pending_keeps_its_record() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts {
        timeout: Duration::from_millis(50),
        ..land::LandOpts::default()
    };
    let pending =
        "{\"status\":\"pending\",\"details\":{\"uuid\":\"u-1\",\"merge_method\":\"merge\"}}";
    let gh = mergeable()
        .once("pulls/7/merge-async --input", pending)
        .on("merge-async/u-1", pending);
    // The rules above go first: `mergeable` answers the merge as done.
    gh.rules.lock().unwrap().rotate_right(2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Wait,
        "{}",
        l.outcome.line
    );
    assert!(
        l.outcome.line.contains("merge accepted, not done yet"),
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.line.contains("refused"), "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None));
    // The lock is free again.
    LandLock::acquire(&b, "alpha", "other", Duration::ZERO)
        .await
        .unwrap()
        .release()
        .await;
    // GitHub merged it meanwhile: the next run finishes the landing without merging again.
    let gh = merge_once_gh(|g| g);
    gh.rules
        .lock()
        .unwrap()
        .retain(|r| r.0 != "pulls/7" || !r.2);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 0);
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

/// Carbon's check 4 (hgl-ai#7): the read right after the merge fails (one HTTP 502):
/// `PARTIAL`, naming every step after the merge as not done, not a bare error. The retry
/// finds the pull request merged and finishes its landing (`landed.log`, `main`, the notes,
/// the comment) instead of reporting it merged with nothing recorded; a third run finds it
/// landed and does nothing.
#[tokio::test]
async fn a_landing_cut_off_after_the_merge_is_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = landing_gh(|g| g.push_fail_once("pulls/7", "gh: Server Error (HTTP 502)"));
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert!(!l.outcome.satisfied(), "exit 3");
    assert!(
        l.outcome.line.starts_with(
            "alpha #7 is merged, but landed.log, main, the landed notes and the comment are not done ("
        ) && l.outcome.line.contains("HTTP 502")
            && l.outcome
                .line
                .ends_with("; run the same command again to finish PARTIAL"),
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "merged");
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None), "the intent");
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_none());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.satisfied());
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.trim_end().ends_with(&format!("alpha #7 {MERGE}")),
        "{log}"
    );
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(main.contains("alpha main 0a0a0a0a"), "{main}");
    assert_eq!(
        landed_notes(&b).await,
        [
            ("w1".to_string(), 980),
            ("all".into(), 980),
            ("all".into(), 7)
        ]
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "{:?}", l.after);
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none(),
        "done"
    );

    // Asked with an older head (the gate updated the branch before the merge): not
    // adopted (hgl-ai#123, confirm_merge). BLOCKED names the merged head, and asked with it
    // the landing is found finished, its line ending in its status word (r6 on #133).
    let older = "e".repeat(40);
    for again in [
        land::land(&gh, &s, &b, "alpha", 7, &older, &o)
            .await
            .unwrap(),
        land::merge_once(&gh, &s, &b, "alpha", 7, &older, &o)
            .await
            .unwrap(),
    ] {
        assert_eq!(
            again.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{}",
            again.outcome.line
        );
        assert!(
            again
                .outcome
                .line
                .contains(&format!("merged at {} into main", crate::short(HEAD))),
            "{}",
            again.outcome.line
        );
    }
    let again = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(again.outcome.kind(), crate::gate::Kind::AlreadyMerged);
    assert_eq!(again.outcome.head(), HEAD);
    assert_eq!(again.outcome.merge_commit(), Some(MERGE));
    assert!(
        again.outcome.line.ends_with(" MERGED")
            && again
                .outcome
                .line
                .contains(&format!("at {}", crate::short(HEAD))),
        "{}",
        again.outcome.line
    );
    let again = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(again.outcome.kind(), crate::gate::Kind::AlreadyMerged);
    assert!(
        again.after[0].starts_with("landed earlier"),
        "{:?}",
        again.after
    );
    assert_eq!(posts(&gh, "issues/7/comments"), 1, "no second comment");
    assert_eq!(landed_notes(&b).await.len(), 3);
}

/// `main` cannot be read after the merge (HTTP 502, three times): `PARTIAL` rather than a
/// `main` without the repository, naming the steps left; the retry finishes from where it
/// stopped, without a second `landed.log` line.
#[tokio::test]
async fn a_landing_that_could_not_read_main_resumes_there() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let main = "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}";
    let gh = landing_gh(|g| {
        // The gate's read of main answers; the three of the steps after the merge do not.
        g.once("git/ref/heads/main", main)
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
            .push_fail_once("git/ref/heads/main", "gh: Server Error (HTTP 502)")
    });
    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert_eq!(l.outcome.merge_commit(), Some(MERGE));
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but main, the landed notes and the comment are not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(l.after.is_empty(), "{:?}", l.after);
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "no partial main"
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.merge(), Some(MERGE));
    assert_eq!(rec.done, [crate::progress::LANDED_LOG]);
    assert!(landed_notes(&b).await.is_empty());

    let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &o).await.unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(b.state_get(state::KEY_MAIN).await.unwrap().is_some());
    assert_eq!(landed_notes(&b).await.len(), 3);
    assert_eq!(posts(&gh, "issues/7/comments"), 1);
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1);
}

/// hgl-ai#7: the comment cannot be posted after the merge (one HTTP 502) under
/// `merge-if-clean`: `PARTIAL`, naming only the comment, with the lines of the steps done;
/// the record keeps them done. The same command posts the comment, and sends no note again.
#[tokio::test]
async fn a_landing_whose_comment_failed_is_partial_and_finished_by_its_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let o = land::LandOpts::default();
    let gh = merge_once_gh(|g| {
        g.push_fail_once("issues/7/comments -f body", "gh: Server Error (HTTP 502)")
    });
    // Ahead of the rule that answers every comments call.
    {
        let mut rules = gh.rules.lock().unwrap();
        let i = rules
            .iter()
            .position(|r| r.0 == "issues/7/comments -f body")
            .unwrap();
        let r = rules.remove(i);
        rules.insert(0, r);
    }
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), crate::gate::Kind::Partial);
    assert!(!l.outcome.satisfied(), "exit 3");
    assert_eq!(l.outcome.merge_commit(), Some(MERGE));
    assert!(
        l.outcome.line.starts_with(&format!(
            "alpha #7 is merged at {}, but the comment is not done (",
            &MERGE[..8]
        )) && l.outcome.line.contains("HTTP 502"),
        "{}",
        l.outcome.line
    );
    assert!(
        l.after
            .iter()
            .any(|a| a.starts_with("sent landed for alpha-980 to w1")),
        "{:?}",
        l.after
    );
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the record is kept");
    assert_eq!(
        rec.done,
        [
            crate::progress::LANDED_LOG,
            crate::progress::MAIN,
            crate::progress::NOTES
        ]
    );
    assert_eq!(landed_notes(&b).await.len(), 3);

    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert_eq!(l.after, ["commented on alpha#7"]);
    assert_eq!(
        posts(&gh, "issues/7/comments"),
        2,
        "the failed post and one more"
    );
    assert_eq!(posts(&gh, "pulls/7/merge-async"), 1, "not merged again");
    assert_eq!(landed_notes(&b).await.len(), 3, "no note sent again");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none()
    );
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A commit on branch `branch` of the seed from `from`, writing `file`, pushed.
fn commit_on(seed: &std::path::Path, branch: &str, from: &str, file: &str, text: &str) -> String {
    git(seed, &["checkout", "--quiet", "-B", branch, from]);
    std::fs::write(seed.join(file), text).unwrap();
    git(seed, &["add", file]);
    git(
        seed,
        &["commit", "--quiet", "-m", &format!("{branch} {file}")],
    );
    git(seed, &["push", "--quiet", "--force", "origin", branch]);
    git(seed, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn evaluate_carries_only_past_merges_without_unresolved_findings() {
    use crate::gate::{Kind as GateKind, Opts, evaluate};
    use hgl_ai_proto::{Family, Note, ReviewReceipt, Verdict};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let repo = "hgl-ai";
    register_pr_author(&b, repo).await;

    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let commit = |file: &str| {
        std::fs::write(path.join(file), file).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "--quiet", "-m", file]);
        git(path, &["rev-parse", "HEAD"])
    };
    commit("base");
    git(path, &["switch", "-c", "pr"]);
    let reviewed = commit("pr");
    let update = |file: &str| {
        git(path, &["switch", "main"]);
        let main = commit(file);
        git(path, &["switch", "pr"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        (main, git(path, &["rev-parse", "HEAD"]))
    };
    let (_, middle) = update("main-first");
    let (main, head) = update("main-second");

    let mut s = settings();
    s.receipt_carry_url = path.to_str().unwrap().into();
    s.gates.entry(repo.into()).or_default().checks = vec!["lint".into()];
    let gh = FakeGh::default()
        .on("pulls/7/files", &fixture("pr-files.json"))
        .on("Accept: application/vnd.github.v3.diff", &fixture("pr.diff"))
        .on("pulls/7", &fixture("pr-open.json").replace(HEAD, &head))
        .on("git/ref/heads/main", &json!({"object": {"sha": main}}).to_string())
        .on("compare/", r#"{"ahead_by":0}"#)
        .on(
            "graphql",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[]}}}}}"#,
        )
        .on(
            "issues/7/comments",
            &fixture("comments-clean.json").replace(HEAD, &head).replace(&HEAD[..10], &head[..10]),
        )
        .on(
            &format!("git/commits/{head}"),
            &json!({"parents": [{"sha": middle}, {"sha": main}]}).to_string(),
        )
        .on(
            &format!("commits/{head}/check-runs"),
            r#"{"check_runs":[{"id":1,"name":"lint","status":"completed","conclusion":"success"}]}"#,
        )
        .on(&format!("commits/{head}/status?"), r#"{"statuses":[]}"#);
    let receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
    let send = async |sha: &str, family: Family, verdict: Verdict| {
        let mut receipt = receipt.clone();
        receipt.repo = repo.into();
        receipt.head = sha.into();
        receipt.main.clone_from(&main);
        receipt.family = family;
        receipt.verdict = verdict;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some(repo.into());
        note.issue = 7;
        note.head = Some(sha.into());
        b.send(&note).await.unwrap();
    };
    let run = async || {
        let pr = crate::gate::fetch_pr(&gh, &s, repo, 7).await.unwrap();
        evaluate(
            &gh,
            &s,
            Some(&b),
            repo,
            7,
            &head,
            pr,
            &Opts::default(),
            false,
            None,
            None,
        )
        .await
        .unwrap()
    };
    send(&reviewed, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {reviewed}")),
        "{}",
        o.line
    );

    send(&middle, Family::Claude, Verdict::Findings).await;
    send(&middle, Family::Gpt, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);

    send(&middle, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(
        o.line.contains(&format!("receipt carried from {middle}")),
        "{}",
        o.line
    );

    send(&head, Family::Claude, Verdict::Findings).await;
    send(&head, Family::Gpt, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind(), GateKind::Blocked, "{}", o.line);
    assert!(
        o.line.contains("receipts at the head have findings"),
        "{}",
        o.line
    );

    send(&head, Family::Claude, Verdict::Clean).await;
    let o = run().await;
    assert_eq!(o.kind(), GateKind::WouldMerge, "{}", o.line);
    assert!(o.line.contains("receipt r1/claude"), "{}", o.line);
}

/// Ask until the verdict is judged (pass, fail) or the gate build did not run.
async fn judged(
    b: &Bus,
    builds: &crate::builds::GateBuilds,
    name: &str,
    head: &str,
    main: &str,
) -> crate::builds::VerdictState {
    use crate::builds::{VerdictState, verdict_state};
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let st = verdict_state(Some(b), Some(builds), "demo", 7, name, head, main)
            .await
            .unwrap();
        match st {
            VerdictState::Building(_) => {}
            VerdictState::Missing(ref why) => panic!("nothing asked: {why:?}"),
            other => return other,
        }
        assert!(Instant::now() < deadline, "no verdict for {name}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A hub, an origin with `main` at m1 and a pull request head off it, the recipe, and a
/// local builder `lab1` (unless `builder` is false).
struct GateRig {
    h: Hub,
    b: Bus,
    _tmp: tempfile::TempDir,
    seed: std::path::PathBuf,
    m1: String,
    head: String,
    name: &'static str,
    stop: Option<tokio::sync::watch::Sender<bool>>,
    svc: Option<
        tokio::task::JoinHandle<std::result::Result<(), hgl_ai_build::service::ServiceError>>,
    >,
}

const GATE_RECIPE: &str = "repo = \"demo\"\n[[step]]\nname = \"check\"\nrun = \"test -f g.txt -o -f bad.txt && test ! -f bad.txt\"\nmemcap_gb = 1\ntime = \"2m\"\n";

impl GateRig {
    async fn start(builder: bool) -> Option<GateRig> {
        use hgl_ai_build::service::{self, Settings};
        use std::sync::Arc;
        let h = hub()?;
        let b = bus(&h).await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let bare = root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--quiet", "--bare", "-b", "main"]);
        git(&root, &["clone", "--quiet", bare.to_str().unwrap(), "seed"]);
        let seed = root.join("seed");
        git(&seed, &["checkout", "--quiet", "-b", "main"]);
        std::fs::write(seed.join("f.txt"), "one\n").unwrap();
        git(&seed, &["add", "f.txt"]);
        git(&seed, &["commit", "--quiet", "-m", "c0"]);
        git(&seed, &["push", "--quiet", "origin", "main"]);
        let m1 = git(&seed, &["rev-parse", "HEAD"]);
        let head = commit_on(&seed, "feature", &m1, "g.txt", "g\n");
        hgl_ai_build::store::recipe_put(&b, GATE_RECIPE, None)
            .await
            .unwrap();
        let name = hgl_ai_proto::build::Platform::current().unwrap().as_str();
        let (mut stop, mut svc) = (None, None);
        if builder {
            let mut cfg = hgl_ai_config::Config::new("lab1");
            cfg.paths.work_root = root.join("work").display().to_string();
            cfg.paths.data_dir = root.join("data").display().to_string();
            let lanes = service::lanes(&cfg, std::path::PathBuf::from("ssh")).unwrap();
            let origin = bare.display().to_string();
            let settings = Settings {
                clone_url: Arc::new(move |_| origin.clone()),
                toolchains: vec!["git".into()],
                heartbeat: Duration::from_millis(300),
                verdicts: true,
                pr_ended: None,
            };
            let svc_bus = Arc::new(Bus::connect_url(&h.url, None).await.unwrap());
            let (tx, rx) = tokio::sync::watch::channel(false);
            svc = Some(tokio::spawn(service::serve(svc_bus, lanes, settings, rx)));
            stop = Some(tx);
            let deadline = Instant::now() + Duration::from_secs(30);
            while b.builders().await.unwrap().is_empty() {
                assert!(Instant::now() < deadline, "the builder did not register");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        Some(GateRig {
            h,
            b,
            _tmp: tmp,
            seed,
            m1,
            head,
            name,
            stop,
            svc,
        })
    }

    async fn rev(&self) -> u64 {
        hgl_ai_build::store::recipe_get(&self.b, "demo", None)
            .await
            .unwrap()
            .unwrap()
            .revision
    }

    async fn key(&self, head: &str, main: &str) -> String {
        hgl_ai_proto::build::verdict_key("demo", 7, self.name, head, main, self.rev().await)
    }

    async fn state(
        &self,
        builds: Option<&crate::builds::GateBuilds>,
        head: &str,
        main: &str,
    ) -> crate::builds::VerdictState {
        crate::builds::verdict_state(Some(&self.b), builds, "demo", 7, self.name, head, main)
            .await
            .unwrap()
    }

    async fn stop(mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(true);
        }
        if let Some(svc) = self.svc.take() {
            tokio::time::timeout(Duration::from_secs(60), svc)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        drop(self.h);
    }
}

fn controller_builds() -> crate::builds::GateBuilds {
    crate::builds::GateBuilds::new(Seat::new("controller").unwrap(), "controller")
}

/// hgl-ai#6: the gate asks a builder for the local build verdict of the head merged onto
/// the `main` it saw, and reads the key of exactly that pair; a `main` that has moved is
/// another key, asked again; a build that fails or does not merge says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gate_builds_write_verdicts_and_a_moved_main_is_built_again() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let (b, head, m1, name) = (&r.b, r.head.clone(), r.m1.clone(), r.name);
    // Nothing there and nothing asked (a dry run): missing.
    assert_eq!(r.state(None, &head, &m1).await, VerdictState::Missing(None));
    let builds = controller_builds();
    let first = judged(b, &builds, name, &head, &m1).await;
    let VerdictState::Pass(v) = &first else {
        panic!("{first:?}")
    };
    assert!(v.starts_with(&format!("{head} {m1} pass ")), "{v}");
    assert!(v.ends_with(&format!(" lab1 r{}", r.rev().await)), "{v}");
    let k1 = r.key(&head, &m1).await;
    assert_eq!(&b.state_get(&k1).await.unwrap().unwrap().value, v);
    let id = hgl_ai_proto::build::VerdictValue::parse(v)
        .unwrap()
        .id
        .unwrap();
    let run = hgl_ai_build::store::run_get(b, &id).await.unwrap().unwrap();
    assert_eq!(
        run.base_sha.as_deref(),
        Some(m1.as_str()),
        "it built onto m1"
    );
    // Judged: not asked again.
    assert_eq!(r.state(Some(&builds), &head, &m1).await, first);
    // `build gate` by hand: the pull request's head on GitHub's `main`.
    let mut st = crate::testutil::settings();
    st.gates.entry("demo".into()).or_default().verdicts = vec![name.to_string()];
    let pr = fixture("pr-open.json").replace("1f461fa77bba922fe81383df4c475feb58b7c233", &head);
    let fake = FakeGh::default().on("pulls/7", &pr).on(
        "git/ref/heads/main",
        &format!("{{\"object\":{{\"sha\":\"{m1}\"}}}}"),
    );
    let (h0, m0, by_hand) = crate::builds::gate(&fake, &st, b, &builds, "demo", 7)
        .await
        .unwrap();
    assert_eq!((h0.as_str(), m0.as_str()), (head.as_str(), m1.as_str()));
    assert_eq!(by_hand, vec![(name.to_string(), first.clone())]);
    st.gates.get_mut("demo").unwrap().verdicts.clear();
    assert!(
        crate::builds::gate(&fake, &st, b, &builds, "demo", 7)
            .await
            .is_err()
    );
    // `main` moves: m2's key is empty, so the gate waits and asks; m1's pass stays its own.
    git(&r.seed, &["checkout", "--quiet", "main"]);
    std::fs::write(r.seed.join("h.txt"), "h\n").unwrap();
    git(&r.seed, &["add", "h.txt"]);
    git(&r.seed, &["commit", "--quiet", "-m", "c1"]);
    git(&r.seed, &["push", "--quiet", "origin", "main"]);
    let m2 = git(&r.seed, &["rev-parse", "HEAD"]);
    assert_eq!(r.state(None, &head, &m2).await, VerdictState::Missing(None));
    match r.state(Some(&builds), &head, &m2).await {
        VerdictState::Building(w) => assert!(w.starts_with("asked "), "{w}"),
        other => panic!("not asked again: {other:?}"),
    }
    let second = judged(b, &builds, name, &head, &m2).await;
    let VerdictState::Pass(v2) = &second else {
        panic!("{second:?}")
    };
    assert!(v2.starts_with(&format!("{head} {m2} pass ")), "{v2}");
    assert_eq!(&b.state_get(&k1).await.unwrap().unwrap().value, v);
    // A head whose build fails: fail, naming the step.
    let bad = commit_on(&r.seed, "feature", &m1, "bad.txt", "x\n");
    match judged(b, &builds, name, &bad, &m2).await {
        VerdictState::Fail(v) => {
            assert!(v.starts_with(&format!("{bad} {m2} fail ")), "{v}");
            assert!(v.ends_with("step check failed"), "{v}");
        }
        other => panic!("{other:?}"),
    }
    // A head that does not merge onto main: not run, and the gate is told why.
    let clash = commit_on(&r.seed, "feature", &m1, "h.txt", "clash\n");
    match judged(b, &builds, name, &clash, &m2).await {
        VerdictState::NotRun(why) => assert!(why.contains("does not merge"), "{why}"),
        other => panic!("{other:?}"),
    }
    r.stop().await;
}

/// The controller on #56: the gate needs the verdict of the current recipe. An update is
/// another key, asked again; the old revision's pass no longer counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recipe_update_asks_again() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(true).await else {
        return;
    };
    let builds = controller_builds();
    let VerdictState::Pass(old) = judged(&r.b, &builds, r.name, &r.head, &r.m1).await else {
        panic!("no first pass")
    };
    let r1 = r.rev().await;
    hgl_ai_build::store::recipe_put(&r.b, &format!("{GATE_RECIPE}# stricter\n"), None)
        .await
        .unwrap();
    let r2 = r.rev().await;
    assert!(r2 > r1);
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(None)
    );
    let VerdictState::Pass(new) = judged(&r.b, &builds, r.name, &r.head, &r.m1).await else {
        panic!("no pass under the new recipe")
    };
    assert!(old.ends_with(&format!(" r{r1}")) && new.ends_with(&format!(" r{r2}")));
    assert_ne!(old, new);
    r.stop().await;
}

use hgl_ai_proto::build::BuildJob;

/// r3 and r1 on #56: a `running` value whose builder is gone, or that ran past its bound,
/// never holds the gate: it is asked again of a live builder, once. While that replacement
/// is queued the old value is not judged again and nothing more is asked; a live one's
/// `running` is waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_running_with_a_queued_replacement_is_asked_once() {
    use crate::builds::VerdictState;
    // No builder serves: the replacement stays queued with `parked`, a record only.
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let platform = hgl_ai_proto::build::Platform::current().unwrap();
    let parked = hgl_ai_proto::build::BuilderRecord {
        label: "parked".into(),
        inbox: hgl_ai_proto::build::builder_inbox("parked").unwrap(),
        platform,
        arch: String::new(),
        executor: "local".into(),
        proxy: None,
        reachable: true,
        reason: None,
        state: "active".into(),
        slots: 1,
        busy: 1,
        free_gb: None,
        toolchains: Default::default(),
        updated_at: hgl_ai_proto::utc_now_stamp(),
    };
    r.b.builder_put(&parked).await.unwrap();
    let key = r.key(&r.head, &r.m1).await;
    for (label, until, why) in [
        (
            "ghost",
            "29991231T000000Z",
            "builder ghost of 20261127-120000-eeeeee is gone",
        ),
        (
            "parked",
            "20000101T000000Z",
            "20261127-120000-eeeeee on parked ran past its bound",
        ),
    ] {
        r.b.state_put(
            &key,
            &format!(
                "{} {} running 20261127-120000-eeeeee {label} r1 until={until}",
                r.head, r.m1
            ),
        )
        .await
        .unwrap();
        let builds = controller_builds();
        let VerdictState::Building(w) = r.state(Some(&builds), &r.head, &r.m1).await else {
            panic!("a lost build held the gate")
        };
        assert!(w.starts_with(why) && w.contains("; asked "), "{w}");
        let id = w
            .rsplit("; asked ")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .to_string();
        // Rounds later the old value is still there and the replacement still queued:
        // waited for, never asked again.
        for _ in 0..4 {
            assert_eq!(
                r.state(Some(&builds), &r.head, &r.m1).await,
                VerdictState::Building(format!("asked {id} of parked"))
            );
        }
        let queued = hgl_ai_build::store::run_get(&r.b, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(queued.status, hgl_ai_proto::build::BuildStatus::Queued);
    }
    // A live builder's bounded `running`: waited for, nothing asked.
    r.b.state_put(
        &key,
        &format!(
            "{} {} running 20261127-120000-ffffff parked r1 until=29991231T000000Z",
            r.head, r.m1
        ),
    )
    .await
    .unwrap();
    let builds = controller_builds();
    assert_eq!(
        r.state(Some(&builds), &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-ffffff on parked".into())
    );
    // r3's minor: that build, stopped and queued again, with `parked` now draining: lost,
    // and asked of another builder (here none is live).
    let job = BuildJob {
        v: hgl_ai_proto::build::BUILD_VERSION,
        id: "20261127-120000-ffffff".into(),
        repo: "demo".into(),
        head: r.head.clone(),
        base: Some(r.m1.clone()),
        issue: 7,
        steps: None,
        recipe_rev: None,
        keep_going: false,
        verdict: Some(r.name.into()),
        reply_to: hgl_ai_proto::build::reply_seat("20261127-120000-ffffff").unwrap(),
        notify: None,
        requester: "controller".into(),
    };
    let mut draining = parked.clone();
    draining.state = "draining".into();
    r.b.builder_put(&draining).await.unwrap();
    hgl_ai_build::store::run_put(&r.b, &hgl_ai_build::request::queued(&job, &draining))
        .await
        .unwrap();
    match r.state(Some(&controller_builds()), &r.head, &r.m1).await {
        VerdictState::Missing(Some(w)) => assert!(
            w.starts_with(
                "20261127-120000-ffffff is queued again with builder parked, which takes no jobs; no live"
            ),
            "{w}"
        ),
        other => panic!("a build queued with a draining builder held the gate: {other:?}"),
    }
    r.stop().await;
}

/// Ready order (WORK-6) from the hub: the latest `ready` note to the controller per
/// repository and head, other kinds and other seats' notes left out.
#[tokio::test]
async fn ready_notes_are_read_from_the_controllers_notes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let note = |kind: Kind, to: &str, head: &str, at: &str| {
        let mut n = hgl_ai_proto::Note::new(
            Seat::new("w1").unwrap(),
            Seat::new(to).unwrap(),
            kind,
            format!("[codex] {kind}: alpha#7 at {head} ({at})"),
        );
        n.repo = Some("alpha".into());
        n.issue = 7;
        n.head = Some(head.into());
        n.created_at = at.into();
        n
    };
    let other = "2222222222222222222222222222222222222222";
    for n in [
        note(Kind::Ready, "controller", HEAD, "20261128T090000Z"),
        note(Kind::Ready, "controller", HEAD, "20261128T100000Z"),
        note(Kind::Ready, "controller", other, "20261128T080000Z"),
        note(Kind::Blocked, "controller", HEAD, "20261128T110000Z"),
        note(Kind::Ready, "r1", HEAD, "20261128T120000Z"),
    ] {
        b.send(&n).await.unwrap();
    }
    let got = crate::candidates::read_ready_notes(&b, &settings())
        .await
        .unwrap();
    let at = |s| crate::table::parse_time(s).unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(
        got[&("alpha".to_string(), HEAD.to_string())],
        at("20261128T100000Z")
    );
    assert_eq!(
        got[&("alpha".to_string(), other.to_string())],
        at("20261128T080000Z")
    );
}

/// What GitHub shows for the wrapper's pins current at `cccccccc` (the compiler's `main`)
/// and pin pull request `n` merged at `merge`.
fn pins_current_gh(n: u64, merge: &str) -> FakeGh {
    let sha = |c: char| c.to_string().repeat(40);
    let sub = |c: char| format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", sha(c));
    let pr = fixture("pr-merged.json")
        .replace("\"number\": 7", &format!("\"number\": {n}"))
        .replace(MERGE, merge)
        .replace(HEAD, &sha('d'))
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    FakeGh::default()
        .on(&format!("hgl-project/pulls/{n}"), &pr)
        .on("hgl-compiler/pulls/7", &fixture("pr-merged.json"))
        .on(
            "git/ref/heads/main",
            &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", sha('c')),
        )
        .on("hgl-compiler/contents/spec/hgl_spec", &sub('5'))
        .on("hgl-compiler/contents/spec/hgl_core", &sub('6'))
        .on("hgl-project/contents/hgl-compiler", &sub('c'))
        .on("hgl-project/contents/hgl_spec", &sub('5'))
        .on("hgl-project/contents/hgl_core", &sub('6'))
}

/// hgl-ai#133: a compiler landing raised the pins, and the pin pull request's landing
/// stopped after its merge (its record holds the merge, nothing done); the compiler's
/// landing is `PARTIAL`. Its retry finds the pins current, and finishes the pin pull
/// request's landing (`landed.log`, `main`, the record) before its own, rather than delete
/// its own record and leave the pin landing's behind.
#[tokio::test]
async fn a_pin_landing_cut_off_after_its_merge_is_finished_by_the_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    // The compiler's landing: every step under the lock done, the pins left.
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::write(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    // The pin pull request's: merged, its `landed.log` write failed.
    let pin = crate::progress::Progress::recorded(&pin_head, Some(pin_merge));
    crate::progress::write(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();

    let gh = pins_current_gh(50, pin_merge);
    let o = land::LandOpts::default();
    let l = land::land(&gh, &s, &b, "hgl-compiler", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.satisfied(), "exit 0");
    assert!(
        l.after
            .iter()
            .any(|a| a.starts_with("hgl-project #50 was merged at 02e99ea5")),
        "{:?}",
        l.after
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.trim_end()
            .ends_with(&format!("hgl-project #50 {pin_merge}")),
        "{log}"
    );
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(
        main.contains(&format!("hgl-project pins hgl-compiler {}", "c".repeat(40))),
        "{main}"
    );
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_none(),
            "{repo} #{n} finished"
        );
    }
    assert_eq!(posts(&gh, "merge-async"), 0, "nothing merged");

    // Only the intent was recorded (the merge commit's write failed), and GitHub shows it
    // merged: `gh pins sync` finishes it too.
    let pin = crate::progress::Progress::intent(&pin_head);
    crate::progress::write(&b, "hgl-project", 51, &pin)
        .await
        .unwrap();
    // An intent whose pull request is not merged is the gate's, not resumed here.
    crate::progress::write(&b, "hgl-project", 52, &pin)
        .await
        .unwrap();
    let open = fixture("pr-open.json")
        .replace("\"number\": 7", "\"number\": 52")
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    // A wrapper pull request that is not a pin one, merged, its notes and comment left:
    // its own command finishes it, with them; the sync does not.
    let mut other = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    other.mark(crate::progress::LANDED_LOG);
    other.mark(crate::progress::MAIN);
    crate::progress::write(&b, "hgl-project", 53, &other)
        .await
        .unwrap();
    let merged = fixture("pr-merged.json").replace("\"number\": 7", "\"number\": 53");
    let gh = FakeGh::default()
        .on("hgl-project/pulls/52", &open)
        .on("hgl-project/pulls/53", &merged)
        .on("auth status", "");
    let gh = {
        let more = pins_current_gh(51, pin_merge);
        let r = std::mem::take(&mut *more.rules.lock().unwrap());
        gh.rules.lock().unwrap().extend(r);
        gh
    };
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Landed(o) if o.outcome().line.starts_with("hgl-project #51 is merged at 02e99ea5")),
        "{r:?}"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert!(
        log.trim_end()
            .ends_with(&format!("hgl-project #51 {pin_merge}")),
        "{log}"
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 51)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 52)
            .await
            .unwrap()
            .is_some(),
        "not merged: left"
    );
    assert_eq!(
        crate::progress::read(&b, "hgl-project", 53)
            .await
            .unwrap()
            .map(|p| p.done),
        Some(vec![
            crate::progress::LANDED_LOG.to_string(),
            crate::progress::MAIN.to_string()
        ]),
        "not a pin pull request: left"
    );
    assert!(!log.contains("hgl-project #53"), "{log}");
    assert_eq!(posts(&gh, "merge-async"), 0);
    // Current, with nothing left to finish.
    for n in [52, 53] {
        crate::progress::delete(&b, "hgl-project", n).await.unwrap();
    }
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Current(l) if l == "pins current at cccccccc"),
        "{r:?}"
    );
}

/// `tasks` with no task is never written empty (an empty create fails every round), and
/// a text left from a task that is gone is cleared.
#[tokio::test]
async fn tasks_without_a_task_write_nothing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut idx = crate::tasks::NotesIndex::default();
    let mut written = None;
    for _ in 0..2 {
        crate::tasks::keep(&b, &mut idx, &mut written)
            .await
            .unwrap();
    }
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());

    let mut n = hgl_ai_proto::Note::new(
        Seat::new("controller").unwrap(),
        Seat::new("w1").unwrap(),
        Kind::Assign,
        "x",
    );
    n.repo = Some("alpha".into());
    n.issue = 7;
    b.send(&n).await.unwrap();
    let tree: hgl_ai_proto::TreeRecord = serde_json::from_value(serde_json::json!({
        "host": "lab1", "seat": "w1", "task": {"repo": "alpha", "issue": 7},
        "path": "/w", "created_at": "20261128T000000Z",
    }))
    .unwrap();
    b.tree_put(&tree).await.unwrap();
    crate::tasks::keep(&b, &mut idx, &mut written)
        .await
        .unwrap();
    let held = b.state_get(state::KEY_TASKS).await.unwrap().unwrap().value;
    assert!(
        held.starts_with("alpha\t7\tassign\tcontroller\tw1\t"),
        "{held}"
    );

    b.tree_del(&tree.key()).await.unwrap();
    crate::tasks::keep(&b, &mut idx, &mut written)
        .await
        .unwrap();
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());
    // A new run (nothing written yet) finds nothing to clear.
    let mut written = None;
    crate::tasks::keep(&b, &mut idx, &mut written)
        .await
        .unwrap();
    assert!(b.state_get(state::KEY_TASKS).await.unwrap().is_none());
}

/// The new bucket takes precedence, with a fallback for legacy builders.
#[tokio::test]
async fn verdict_bucket_precedes_legacy_state() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let key = r.key(&r.head, &r.m1).await;
    let pass = format!("{} {} pass 20261127-120000-aaaaaa lab1 r1", r.head, r.m1);
    let fail = format!(
        "{} {} fail 20261127-120000-bbbbbb lab1 r1 failed",
        r.head, r.m1
    );
    r.b.state_put(&key, &pass).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Pass(pass.clone())
    );
    for nonfinal in [
        format!(
            "{} {} running 20261127-120000-cccccc lab1 r1 until=20990101-000000",
            r.head, r.m1
        ),
        format!(
            "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
            r.head, r.m1
        ),
        format!(
            "{} {} pass 20261127-120000-cccccc lab1 r1",
            "0".repeat(40),
            r.m1
        ),
    ] {
        r.b.verdict_put(&key, &nonfinal).await.unwrap();
        assert_eq!(
            r.state(None, &r.head, &r.m1).await,
            VerdictState::Pass(pass.clone())
        );
    }
    r.b.state_put(&key, &fail).await.unwrap();
    r.b.verdict_put(
        &key,
        &format!(
            "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
            r.head, r.m1
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Fail(fail.clone())
    );
    r.b.state_put(&key, &pass).await.unwrap();
    r.b.verdict_put(&key, &fail).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Fail(fail)
    );
    r.stop().await;
}

/// Mixed-version builders can update the legacy copy after the new copy was written.
#[tokio::test]
async fn verdict_uses_newer_matching_nonfinal_copy() {
    use crate::builds::VerdictState;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let key = r.key(&r.head, &r.m1).await;
    let running = |id: &str| {
        format!(
            "{} {} running {id} lab1 r1 until=29991231T000000Z",
            r.head, r.m1
        )
    };
    let old = running("20261127-120000-aaaaaa");
    let newer = running("20261127-120000-bbbbbb");
    r.b.verdict_put(&key, &old).await.unwrap();
    r.b.state_put(&key, &newer).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-bbbbbb on lab1".into())
    );
    let not_run = format!(
        "{} {} not-run 20261127-120000-cccccc lab1 r1 unavailable",
        r.head, r.m1
    );
    r.b.state_put(&key, &not_run).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(Some("not run: unavailable".into()))
    );
    r.b.verdict_put(&key, &old).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Building("building 20261127-120000-aaaaaa on lab1".into())
    );
    let wrong = format!(
        "{} {} running 20261127-120000-dddddd lab1 r1 until=29991231T000000Z",
        "0".repeat(40),
        r.m1
    );
    r.b.verdict_put(&key, &wrong).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(Some("not run: unavailable".into()))
    );
    r.b.state_put(&key, &wrong).await.unwrap();
    assert_eq!(
        r.state(None, &r.head, &r.m1).await,
        VerdictState::Missing(None)
    );
    r.stop().await;
}

#[tokio::test]
async fn bot_pass_continues_after_invalid_intents() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    store::put_latest(&b, "botreq.bad", "not json")
        .await
        .unwrap();
    let removed = serde_json::json!({"repo":"removed", "pr":7, "head":head}).to_string();
    store::put_latest(&b, "botreq.removed", &removed)
        .await
        .unwrap();
    let mismatched = serde_json::json!({"repo":"alpha", "pr":7, "head":head}).to_string();
    store::put_latest(&b, "botreq.mismatch", &mismatched)
        .await
        .unwrap();
    let now = hgl_ai_proto::utc_now_stamp();
    store::put_latest(
        &b,
        state::KEY_PRS,
        &format!("# read {now}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t20261128T000000Z\n"),
    )
    .await
    .unwrap();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("issues/7/comments", "[]")
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"));
    let results = bot_request::pass(&gh, &s, &b, true).await.unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results.iter().filter(|r| r.3.is_err()).count(), 3);
    assert!(
        results
            .iter()
            .any(|r| r.0 == "alpha" && matches!(r.3, Ok(Request::Needed)))
    );
    assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 3);
}

#[tokio::test]
async fn bot_request_repeated_passes_use_hub_lease_and_scripted_github() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let created = "2026-01-01T00:00:00Z";
    let comment = serde_json::json!([{"user":{"login":"owner"}, "created_at":created, "body":bot_request::body(head)}]).to_string();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"))
        .once("--paginate repos/owner/alpha/issues/7/comments", "[]")
        .on("--paginate repos/owner/alpha/issues/7/comments", &comment)
        .on(
            "-X POST",
            &serde_json::json!({"created_at":created}).to_string(),
        );
    let held = LandLock::acquire_named(&b, "lock.bot.alpha.7", "other", Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head).await,
        Err(Error::Locked(_))
    ));
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    held.release().await;
    let now = hgl_ai_proto::utc_now_stamp();
    store::put_latest(&b, state::KEY_PRS, &format!("# read {now}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t20261128T000000Z\nalpha\t8\t{head}\tdraft\tnone\t0\tpending\t20261128T000000Z\nalpha\t9\t{head}\topen\trequested\t0\tpending\t20261128T000000Z\n")).await.unwrap();
    let pass = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(pass.len(), 1);
    assert!(matches!(pass[0].3, Ok(Request::Posted)));
    let pass = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(pass.len(), 1);
    assert!(matches!(pass[0].3, Ok(Request::Already)));
    assert_eq!(
        gh.calls().iter().filter(|c| c.contains("-X POST")).count(),
        1
    );
    let log = b.state_get("decisions.log").await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1);
    assert!(log.contains(head));
}

#[tokio::test]
async fn bot_request_failure_never_records_a_post_and_retry_repairs_log() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("pulls/7/reviews", "[]")
        .on("pulls/7", &fixture("pr-open.json"))
        .on("--paginate", "[]")
        .fail("-X POST", "post failed");
    assert!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head)
            .await
            .is_err()
    );
    assert!(b.state_get("decisions.log").await.unwrap().is_none());
    assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 1);
    // The POST may have succeeded despite its failed response. By the next coordinator
    // round the bot is clean, or the PR has disappeared from the table altogether.
    store::put_latest(
        &b,
        state::KEY_PRS,
        &format!(
            "# read 20261128T000000Z\nalpha\t7\t{head}\topen\tclean\t0\tpass\t20261128T000000Z\n"
        ),
    )
    .await
    .unwrap();
    let comment = serde_json::json!([{"user":{"login":"owner"}, "created_at":"2026-01-01T00:00:00Z", "body":bot_request::body(head)}]).to_string();
    let gh = FakeGh::default()
        .on("api user", r#"{"login":"owner"}"#)
        .on("--paginate", &comment);
    let results = bot_request::pass(&gh, &s, &b, false).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].3, Ok(Request::Already)));
    assert!(b.state_keys("botreq.").await.unwrap().is_empty());
    assert!(
        bot_request::pass(&gh, &s, &b, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    assert!(
        b.state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .contains(head)
    );
}

#[tokio::test]
async fn coordinator_routes_first_findings_and_keeps_escalation_with_controller() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, Note, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord,
        Verdict, utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    let seat = |name| Seat::new(name).unwrap();
    let (r1, r2, r3, w1, w2) = (seat("r1"), seat("r2"), seat("r3"), seat("w1"), seat("w2"));
    s.review_pools.insert(
        "alpha".into(),
        ReviewPool {
            seats: vec![r1.clone(), r2.clone(), r3.clone()],
            manual: false,
        },
    );
    let h = HostRecord {
        host: "test".into(),
        seats: [
            (&r1, Family::Claude),
            (&r2, Family::Gemini),
            (&r3, Family::Gpt),
        ]
        .into_iter()
        .map(|(reviewer, family)| SeatRecord {
            seat: reviewer.clone(),
            role: Role::Reviewer,
            runtime: Runtime::Agy,
            family,
            model: family.to_string(),
        })
        .collect(),
        memcap_gb: 64,
        work_root_free_gb: 200,
        updated_at: utc_now_stamp(),
        accounts_capable: false,
    };
    b.host_put(&h).await.unwrap();

    let tree = |seat: &Seat, handoff| TreeRecord {
        host: "test".into(),
        seat: seat.clone(),
        task: TaskKey {
            repo: "alpha".into(),
            issue: 980,
        },
        review: false,
        path: "tree".into(),
        branch: Some("codex/q980-fix".into()),
        created_at: utc_now_stamp(),
        size_bytes: 0,
        families: vec![Family::Gpt],
        class: None,
        class_seq: None,
        seq: Some(handoff),
        handoff_seq: Some(handoff),
    };
    b.tree_put(&tree(&w1, 1)).await.unwrap();

    let note = |kind, from: &Seat, to: &Seat, issue, head: &str, body: &str| {
        let mut n = Note::new(from.clone(), to.clone(), kind, body);
        n.repo = Some("alpha".into());
        n.issue = issue;
        n.head = Some(head.into());
        n
    };
    let read = |head: &str| {
        let response = serde_json::json!({
            "data": {
                "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
                "r0": {"pullRequests": {"nodes": [
                    {"number": 7, "headRefOid": head, "headRefName": "codex/q980-fix", "baseRefName": "main"},
                    {"number": 8, "headRefOid": HEAD, "headRefName": "codex/q981-other", "baseRefName": "main"},
                    {"number": 9, "headRefOid": HEAD, "headRefName": "codex/q982-other", "baseRefName": "main"}
                ]}}
            }
        });
        crate::table::parse_batch(
            &response,
            &s.repos,
            &s.review_bot,
            &s.note_authors,
            &s.owner,
            &utc_now_stamp(),
        )
        .unwrap()
        .0
    };
    let ready = |from, head| {
        note(
            Kind::Ready,
            from,
            &s.coord_seat,
            980,
            head,
            "Ready to review",
        )
    };
    let receipt = |head: &str, verdict| {
        let body = serde_json::to_string(&ReviewReceipt {
            repo: "alpha".into(),
            pr: 7,
            head: head.into(),
            main: "a".repeat(40),
            reviewer: r2.clone(),
            family: Family::Gemini,
            model: "gemini-test".into(),
            verdict,
            evidence: "The retry loses a checkpoint.".into(),
            limitations: "Linux".into(),
        })
        .unwrap();
        note(Kind::Receipt, &r2, &s.coord_seat, 7, head, &body)
    };
    let no_gh = FakeGh::default();
    b.send(&note(Kind::Review, &s.controller, &r1, 8, HEAD, "Queued"))
        .await
        .unwrap();
    let first = b.send(&ready(&w1, HEAD)).await.unwrap();
    crate::routing::round(&no_gh, &s, &b, &read(HEAD))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            &[r1.clone(), r2.clone(), r3.clone(), s.controller.clone()],
            first.seq,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[0].note.recipient, r2,
        "same-family r3 is ineligible and r1 has queued work"
    );
    assert_eq!(notes[0].note.kind, Kind::Review);
    assert_eq!(notes[0].note.issue, 7);
    assert_eq!(notes[0].note.head.as_deref(), Some(HEAD));
    assert!(notes[1].note.body.contains("review by r2"));
    assert!(no_gh.calls().is_empty());

    // GitHub accepts the comment but loses its response, leaving a pending sendback.
    let sequence = b.send(&receipt(HEAD, Verdict::Findings)).await.unwrap().seq;
    let gh = FakeGh::default()
        .on("comments?per_page", "[]")
        .on("pulls/7", &fixture("pr-open.json"))
        .fail("-X POST", "connection reset after sending the request");
    assert!(
        crate::routing::round(&gh, &s, &b, &read(HEAD))
            .await
            .is_err()
    );
    let inputs = gh.inputs.lock().unwrap().clone();
    assert_eq!(inputs.len(), 1);
    let posted: serde_json::Value = serde_json::from_str(&inputs[0].1).unwrap();
    assert!(
        posted["body"]
            .as_str()
            .unwrap()
            .contains("The retry loses a checkpoint.")
    );
    let checkpoint = b.state_get("coord.routing").await.unwrap().unwrap().value;
    let mut moved = tree(&w2, first.seq + 10);
    moved.task.issue = 981; // The new tree matches by branch, using its own task key.
    b.tree_put(&moved).await.unwrap();

    let recovered = FakeGh::default()
        .on(
            "comments?per_page",
            &serde_json::json!([posted]).to_string(),
        )
        .on("pulls/7", &fixture("pr-open.json"));
    // The accepted comment is recoverable when the PR is still open at the same head,
    // even if the PR is missing from the batch.
    crate::routing::round(&recovered, &s, &b, &[])
        .await
        .unwrap();
    // Replaying after a lost checkpoint write recovers the already delivered recipient.
    b.state_put("coord.routing", &checkpoint).await.unwrap();
    crate::routing::round(&recovered, &s, &b, &read(HEAD))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            &[w1.clone(), w2.clone(), s.controller.clone()],
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 2);
    let sendback = &notes[0].note;
    assert_eq!((sendback.kind, &sendback.recipient), (Kind::Sendback, &w2));
    assert_eq!(sendback.task().as_ref(), Some(&moved.task));
    assert_eq!(sendback.head.as_deref(), Some(HEAD));
    assert_eq!(sendback.class, None);
    assert!(
        notes[1]
            .note
            .body
            .contains(&format!("alpha#7 at {HEAD} → sendback to w2"))
    );
    assert_eq!(
        recovered.calls().len(),
        2,
        "read the accepted comment and current PR once without posting again"
    );

    // The earlier reviewer gets the rerun even though r1 has less queued work now.
    b.send(&note(Kind::Review, &s.controller, &r2, 8, HEAD, "Queued"))
        .await
        .unwrap();
    b.send(&note(Kind::Review, &s.controller, &r2, 9, HEAD, "Queued"))
        .await
        .unwrap();
    let w3 = seat("w3");
    b.tree_del(&moved.key()).await.unwrap();
    b.tree_put(&tree(&w3, sequence + 10)).await.unwrap();
    let head = "b".repeat(40);
    let sequence = b.send(&ready(&w3, &head)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(&[r1, r2.clone()], sequence, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note.recipient, r2);
    assert!(!notes[0].note.body.contains("Earlier reviewed head"));

    let mut second = receipt(&head, Verdict::Findings);
    let sequence = b.send(&second).await.unwrap().seq;
    second.recipient = s.controller.clone();
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(&[s.controller.clone(), w2], sequence, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].note, second,
        "the controller judges repeat findings"
    );

    let mut wrong_family = receipt(&head, Verdict::Clean);
    let mut body = state::routed_receipt(&wrong_family).unwrap();
    body.family = Family::Claude;
    wrong_family.body = serde_json::to_string(&body).unwrap();
    let sequence = b.send(&wrong_family).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    wrong_family.recipient = s.controller.clone();
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note, wrong_family);

    let sequence = b.send(&receipt(&head, Verdict::Clean)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&head))
        .await
        .unwrap();
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            sequence,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].note.body.contains("landing candidate"));
    let receipts = crate::gate::receipts(&b, &s, "alpha", 7).await.unwrap();
    assert_eq!(
        receipts.len(),
        3,
        "the gate rejects the mismatched family and counts a forwarded receipt once"
    );
    assert!(
        receipts
            .iter()
            .any(|r| r.receipt.head == head && r.receipt.verdict == Verdict::Clean)
    );

    // The accepted comment is still present, but the PR has moved or closed since
    // the outbox entry was saved. Even a stale batch can say it is still current.
    let closed_head = "e".repeat(40);
    let closed = fixture("pr-open.json")
        .replace(HEAD, &closed_head)
        .replace("\"state\": \"open\"", "\"state\": \"closed\"");
    for (reviewed, current_pr) in [
        ("d".repeat(40), fixture("pr-open.json")),
        (closed_head, closed),
    ] {
        let mut findings = receipt(&reviewed, Verdict::Findings);
        let seq = b.send(&findings).await.unwrap().seq;
        let cursor = serde_json::json!({
            "after": seq - 1,
            "digest": [],
            "outbox": {
                "seq": seq,
                "action": {"Sendback": {"pr": 7, "issue": 980, "branch": "codex/q980-fix", "fallback": s.controller}},
                "line": null
            }
        });
        b.state_put("coord.routing", &cursor.to_string())
            .await
            .unwrap();
        let comments = serde_json::json!([{
            "body": format!("<!-- hgl-ai coordinator sendback {reviewed} {seq} -->\n"),
        }]);
        let gh = FakeGh::default()
            .on("comments?per_page", &comments.to_string())
            .on("pulls/7", &current_pr);
        crate::routing::round(&gh, &s, &b, &read(&reviewed))
            .await
            .unwrap();
        findings.recipient = s.controller.clone();
        let notes = b
            .read_notes(
                &[s.controller.clone(), w1.clone(), w3.clone()],
                seq,
                10,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].note, findings,
            "a stale sendback goes to the controller as the original receipt"
        );
        assert_eq!(gh.calls().len(), 2);
    }

    // An old outbox without a branch cannot rule out a branch-based handoff when
    // GitHub omits the PR from its batch. Forward the original findings in that case.
    let mut old = receipt(&"c".repeat(40), Verdict::Findings);
    let seq = b.send(&old).await.unwrap().seq;
    let cursor = serde_json::json!({
        "after": seq - 1,
        "digest": [],
        "outbox": {
            "seq": seq,
            "action": {"Sendback": {"pr": 7, "issue": 980, "to": w1, "fallback": s.controller}},
            "line": "alpha#7 → sendback to w1"
        }
    });
    b.state_put("coord.routing", &cursor.to_string())
        .await
        .unwrap();
    crate::routing::round(&no_gh, &s, &b, &[]).await.unwrap();
    old.recipient = s.controller.clone();
    let notes = b
        .read_notes(&[s.controller.clone(), w1, w3], seq, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note, old);
    assert!(no_gh.calls().is_empty());
}

/// hgl-ai#183: a `ready` or `receipt` at a head the pull request has left is dropped with
/// a digest line; a `ready` at a new head retargets the review still out to the same
/// reviewer; a batch older than the note forwards it; other repositories stay with the
/// controller.
#[tokio::test]
async fn coordinator_drops_superseded_heads_and_retargets_reviews() {
    use hgl_ai_config::ReviewPool;
    use hgl_ai_proto::{
        Family, HostRecord, ReviewReceipt, Role, Runtime, SeatRecord, TaskKey, TreeRecord, Verdict,
        utc_now_stamp,
    };

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into(), "hgl_core".into(), "beta".into()];
    let seat = |name| Seat::new(name).unwrap();
    let (r1, r2, w1) = (seat("r1"), seat("r2"), seat("w1"));
    let pool = ReviewPool {
        seats: vec![r1.clone(), r2.clone()],
        manual: false,
    };
    s.review_pools.insert("alpha".into(), pool.clone());
    s.review_pools.insert("hgl_core".into(), pool);
    let reviewers = HostRecord {
        host: "test".into(),
        seats: [(&r1, Family::Claude), (&r2, Family::Gemini)]
            .into_iter()
            .map(|(reviewer, family)| SeatRecord {
                seat: reviewer.clone(),
                role: Role::Reviewer,
                runtime: Runtime::Agy,
                family,
                model: family.to_string(),
            })
            .collect(),
        memcap_gb: 64,
        work_root_free_gb: 200,
        accounts_capable: false,
        updated_at: utc_now_stamp(),
    };
    b.host_put(&reviewers).await.unwrap();
    for repo in ["alpha", "hgl_core", "beta"] {
        b.tree_put(&TreeRecord {
            host: "test".into(),
            seat: w1.clone(),
            task: TaskKey {
                repo: repo.into(),
                issue: 980,
            },
            review: false,
            path: "tree".into(),
            branch: Some("codex/q980-fix".into()),
            created_at: utc_now_stamp(),
            size_bytes: 0,
            families: vec![Family::Gpt],
            class: None,
            class_seq: None,
            seq: Some(1),
            handoff_seq: Some(1),
        })
        .await
        .unwrap();
    }

    let (old, new, newer) = (HEAD.to_string(), "b".repeat(40), "c".repeat(40));
    let read = |head: &str| {
        let pulls = serde_json::json!({"pullRequests": {"nodes": [
            {"number": 7, "headRefOid": head, "headRefName": "codex/q980-fix", "baseRefName": "main"},
            {"number": 8, "headRefOid": HEAD, "headRefName": "codex/q981-other", "baseRefName": "main"}
        ]}});
        let response = serde_json::json!({"data": {
            "rateLimit": {"cost": 1, "remaining": 1000, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": pulls, "r1": pulls, "r2": pulls
        }});
        crate::table::parse_batch(
            &response,
            &s.repos,
            &s.review_bot,
            &s.note_authors,
            &s.owner,
            &utc_now_stamp(),
        )
        .unwrap()
        .0
    };
    let note = |kind, from: &Seat, repo: &str, issue, head: &str, body: &str| {
        let mut n = Note::new(from.clone(), s.coord_seat.clone(), kind, body);
        n.repo = Some(repo.into());
        n.issue = issue;
        n.head = Some(head.into());
        n
    };
    let ready = |repo, head| note(Kind::Ready, &w1, repo, 980, head, "Ready to review");
    let receipt = |head: &str| {
        let body = serde_json::to_string(&ReviewReceipt {
            repo: "alpha".into(),
            pr: 7,
            head: head.into(),
            main: "a".repeat(40),
            reviewer: r1.clone(),
            family: Family::Claude,
            model: "claude-test".into(),
            verdict: Verdict::Findings,
            evidence: "The retry loses a checkpoint.".into(),
            limitations: "Linux".into(),
        })
        .unwrap();
        note(Kind::Receipt, &r1, "alpha", 7, head, &body)
    };
    let at = |head: &str| {
        fixture("pr-open.json")
            .replace(HEAD, head)
            .replace("codex/980-format-patterns", "codex/q980-fix")
    };
    let everyone = [r1.clone(), r2.clone(), w1.clone(), s.controller.clone()];
    let after = |from| {
        let b = &b;
        let everyone = &everyone;
        async move {
            b.read_notes(everyone, from, 20, Duration::ZERO)
                .await
                .unwrap()
        }
    };
    let no_gh = FakeGh::default();

    // The first review goes to r1 (both idle; the lower seat).
    let first = b.send(&ready("alpha", &old)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&old))
        .await
        .unwrap();
    let notes = after(first).await;
    assert_eq!(notes.len(), 2);
    assert_eq!(
        (notes[0].note.kind, &notes[0].note.recipient),
        (Kind::Review, &r1)
    );

    // r1 now has more queued work than r2, but the review still out at the old head
    // follows the new head to r1.
    let queued = note(Kind::Review, &s.controller, "alpha", 8, HEAD, "Queued");
    let queued = Note {
        sender: s.controller.clone(),
        recipient: r1.clone(),
        ..queued
    };
    b.send(&queued).await.unwrap();
    let seq = b.send(&ready("alpha", &new)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&new))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    let review = &notes[0].note;
    assert_eq!((review.kind, &review.recipient), (Kind::Review, &r1));
    assert_eq!(review.head.as_deref(), Some(new.as_str()));
    assert!(
        review
            .body
            .contains(&format!("Replaces the review by r1 at {}", &old[..8])),
        "{}",
        review.body
    );
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {new} → review by r1, retargeted from r1 at {}",
        &old[..8]
    )));
    assert!(no_gh.calls().is_empty());

    // r1's receipt at the old head and a late ready there are dropped once GitHub
    // confirms the new head: only the digest reaches the controller, and no sendback.
    let gh = FakeGh::default().on("pulls/7", &at(&new));
    let seq = b.send(&receipt(&old)).await.unwrap().seq;
    let late = Note {
        body: "Ready again".into(),
        ..ready("alpha", &old)
    };
    assert!(!b.send(&late).await.unwrap().duplicate);
    crate::routing::round(&gh, &s, &b, &read(&new))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    let digest = &notes[0].note;
    assert_eq!(
        (digest.kind, &digest.recipient, digest.sender.as_str()),
        (Kind::Note, &s.controller, s.coord_seat.as_str())
    );
    for kind in ["receipt from r1", "ready from w1"] {
        assert!(
            digest.body.contains(&format!(
                "alpha#7 at {old} → dropped {kind}: superseded by {}",
                &new[..8]
            )),
            "{}",
            digest.body
        );
    }
    assert_eq!(gh.calls().len(), 2);

    // The dropped receipt does not answer the retargeted review: the next head still
    // retargets r1's review.
    let seq = b.send(&ready("alpha", &newer)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(notes[0].note.recipient, r1);
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {newer} → review by r1, retargeted from r1 at {}",
        &new[..8]
    )));

    // A batch read before the push: GitHub has the note's head, so the controller gets
    // the note as sent.
    let latest = "d".repeat(40);
    let gh = FakeGh::default().on("pulls/7", &at(&latest));
    let mut stale = ready("alpha", &latest);
    let seq = b.send(&stale).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    stale.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, stale);
    assert_eq!(gh.calls().len(), 1);

    // hgl_core (a pool, but never automatic) and beta (no pool): superseded notes go
    // to the controller unchanged, without reading GitHub.
    for repo in ["hgl_core", "beta"] {
        let mut late = Note {
            body: "Ready again".into(),
            ..ready(repo, &old)
        };
        let seq = b.send(&late).await.unwrap().seq;
        crate::routing::round(&no_gh, &s, &b, &read(&new))
            .await
            .unwrap();
        late.recipient = s.controller.clone();
        let notes = after(seq).await;
        assert_eq!(notes.len(), 1, "{repo}: {notes:?}");
        assert_eq!(notes[0].note, late);
    }
    // A seat without the branch's tree may be naming another pull request.
    let mut other = Note {
        sender: seat("w2"),
        ..ready("alpha", &old)
    };
    let seq = b.send(&other).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&new))
        .await
        .unwrap();
    other.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, other);
    assert!(no_gh.calls().is_empty());

    // r6: #7 closed and a replacement opened on its branch, which the batch still lacks.
    // GitHub has #7 closed at its old head: the replacement's ready goes to the
    // controller as sent.
    let closed = at(&newer).replace("\"state\": \"open\"", "\"state\": \"closed\"");
    assert_ne!(closed, at(&newer));
    let gh = FakeGh::default().on("pulls/7", &closed);
    let replaced = "e".repeat(40);
    let mut replacement = ready("alpha", &replaced);
    let seq = b.send(&replacement).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    replacement.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, replacement);
    assert_eq!(gh.calls().len(), 1);

    // r6: findings at the batch's head, but the sendback check finds a push: the receipt
    // is dropped as superseded, with no comment and nothing for the implementor.
    let gh = FakeGh::default()
        .on("comments?per_page", "[]")
        .on("pulls/7", &at(&latest));
    let seq = b.send(&receipt(&newer)).await.unwrap().seq;
    crate::routing::round(&gh, &s, &b, &read(&newer))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note.kind, Kind::Note);
    assert!(
        notes[0].note.body.contains(&format!(
            "alpha#7 at {newer} → dropped receipt from r1: superseded by {}",
            &latest[..8]
        )),
        "{}",
        notes[0].note.body
    );
    assert_eq!(posts(&gh, "comments"), 0);
    assert_eq!(gh.calls().len(), 2);

    // r6: the confirming read fails and leaves the drop in the outbox; the pool is then
    // removed. The replay forwards the receipt as sent, without reading GitHub.
    let failing = FakeGh::default().push_fail_once("pulls/7", "HTTP 502: Bad Gateway");
    let mut late = receipt(&new);
    let seq = b.send(&late).await.unwrap().seq;
    assert!(
        crate::routing::round(&failing, &s, &b, &read(&newer))
            .await
            .is_err()
    );
    assert!(after(seq).await.is_empty());
    let mut manual = s.clone();
    manual.review_pools.remove("alpha");
    let gh = FakeGh::default().on("pulls/7", &at(&latest));
    crate::routing::round(&gh, &manual, &b, &read(&newer))
        .await
        .unwrap();
    late.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, late);
    assert!(gh.calls().is_empty());

    // r6, second round: r1 answered head D, then the controller asked r1 again (main
    // moved) and r2 for a second opinion; r2 answers. r1's renewed request is still out,
    // since its only receipt came before the request: the next head retargets it to r1.
    let request = |to: &Seat, body: &str| Note {
        sender: s.controller.clone(),
        recipient: to.clone(),
        ..note(Kind::Review, &s.controller, "alpha", 7, &latest, body)
    };
    let answer = |by: &Seat, family, body: &str| {
        let receipt = ReviewReceipt {
            repo: "alpha".into(),
            pr: 7,
            head: latest.clone(),
            main: "a".repeat(40),
            reviewer: by.clone(),
            family,
            model: family.to_string(),
            verdict: Verdict::Clean,
            evidence: body.into(),
            limitations: String::new(),
        };
        Note {
            recipient: s.controller.clone(),
            ..note(
                Kind::Receipt,
                by,
                "alpha",
                7,
                &latest,
                &serde_json::to_string(&receipt).unwrap(),
            )
        }
    };
    for n in [
        request(&r1, "Review D"),
        answer(&r1, Family::Claude, "First look at D."),
        request(&r1, "Review D again on the new main"),
        request(&r2, "Second opinion on D"),
        answer(&r2, Family::Gemini, "Second opinion on D."),
    ] {
        assert!(!b.send(&n).await.unwrap().duplicate);
    }
    let renewed = "f".repeat(40);
    let seq = b.send(&ready("alpha", &renewed)).await.unwrap().seq;
    crate::routing::round(&no_gh, &s, &b, &read(&renewed))
        .await
        .unwrap();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert_eq!(
        (notes[0].note.kind, &notes[0].note.recipient),
        (Kind::Review, &r1)
    );
    assert!(notes[1].note.body.contains(&format!(
        "alpha#7 at {renewed} → review by r1, retargeted from r1 at {}",
        &latest[..8]
    )));

    // r6, second round: findings at the batch's head take the sendback path, whose head
    // check fails (HTTP 502) and leaves the sendback in the outbox. With the pool then
    // removed, the replay forwards the receipt as sent without reading GitHub, so a
    // second 502 cannot hold the cursor.
    let mut findings = receipt(&renewed);
    findings.body = findings.body.replace(
        "The retry loses a checkpoint.",
        "The replay loses a digest line.",
    );
    let failing = FakeGh::default()
        .on("comments?per_page", "[]")
        .push_fail_once("pulls/7", "HTTP 502: Bad Gateway");
    let seq = b.send(&findings).await.unwrap().seq;
    assert!(
        crate::routing::round(&failing, &s, &b, &read(&renewed))
            .await
            .is_err()
    );
    assert_eq!(failing.calls().len(), 2, "{:?}", failing.calls());
    assert!(after(seq).await.is_empty());
    let down = FakeGh::default()
        .fail("comments", "HTTP 502: Bad Gateway")
        .fail("pulls/7", "HTTP 502: Bad Gateway");
    crate::routing::round(&down, &manual, &b, &read(&latest))
        .await
        .unwrap();
    findings.recipient = s.controller.clone();
    let notes = after(seq).await;
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(notes[0].note, findings);
    assert!(down.calls().is_empty());

    // r6, third round: r1's findings at G reach the coordinator before the controller's
    // renewed request to r1, but are forwarded after it (empty evidence goes to the
    // controller). The forwarded copy keeps the original's sequence, so the renewed
    // request is still out after r2's second opinion and the next head goes to r1.
    // Fourth round: the same once the original has left HGL_NOTES (retention), taken
    // from the forward's Nats-Msg-Id.
    let rounds: Vec<_> = [("9", "8", false), ("7", "6", true)]
        .map(|(g, next, expire)| (g.repeat(40), next.repeat(40), expire))
        .into();
    for (g, next, expire) in &rounds {
        let (g, next, expire) = (g.clone(), next.as_str(), *expire);
        let at_g = |n: Note| Note {
            head: Some(g.clone()),
            ..n
        };
        let mut early = receipt(&g);
        let mut body = state::routed_receipt(&early).unwrap();
        body.evidence = String::new();
        early.body = serde_json::to_string(&body).unwrap();
        let second = {
            let mut r = answer(&r2, Family::Gemini, "Second opinion on G.");
            let mut body = state::routed_receipt(&r).unwrap();
            body.head = g.clone();
            r.body = serde_json::to_string(&body).unwrap();
            at_g(r)
        };
        b.send(&at_g(request(&r1, "Review G"))).await.unwrap();
        let source = b.send(&early).await.unwrap().seq;
        b.send(&at_g(request(&r1, "Review G again on the new main")))
            .await
            .unwrap();
        crate::routing::round(&no_gh, &s, &b, &read(&g))
            .await
            .unwrap();
        early.recipient = s.controller.clone();
        let notes = after(source).await;
        assert!(
            notes.iter().any(|n| n.note == early),
            "the findings were forwarded after the renewed request: {notes:?}"
        );
        if expire {
            let deleted = js_api(
                &h.url,
                "$JS.API.STREAM.MSG.DELETE.HGL_NOTES",
                &serde_json::json!({"seq": source}).to_string(),
            );
            assert!(deleted.contains("\"success\":true"), "{deleted}");
            let left = b.read_note_history_page(source, 1).await.unwrap().0;
            assert!(left.iter().all(|n| n.seq != source), "{left:?}");
        }
        b.send(&at_g(request(&r2, "Second opinion on G")))
            .await
            .unwrap();
        b.send(&second).await.unwrap();
        let seq = b.send(&ready("alpha", next)).await.unwrap().seq;
        crate::routing::round(&no_gh, &s, &b, &read(next))
            .await
            .unwrap();
        let notes = after(seq).await;
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(
            (notes[0].note.kind, &notes[0].note.recipient),
            (Kind::Review, &r1),
            "expired source: {expire}"
        );
        assert!(notes[1].note.body.contains(&format!(
            "alpha#7 at {next} → review by r1, retargeted from r1 at {}",
            &g[..8]
        )));
    }
    assert!(no_gh.calls().is_empty());
}

#[tokio::test]
async fn routing_recovers_retained_outputs_and_drains_a_disabled_pool() {
    use hgl_ai_proto::Note;
    use serde_json::{Value, json};

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let mut config: Value =
        serde_json::from_str(&js_api(&h.url, "$JS.API.STREAM.INFO.HGL_NOTES", "")).unwrap();
    let config = &mut config["config"];
    config["duplicate_window"] = json!(100_000_000);
    let updated: Value = serde_json::from_str(&js_api(
        &h.url,
        "$JS.API.STREAM.UPDATE.HGL_NOTES",
        &config.to_string(),
    ))
    .unwrap();
    assert!(updated.get("error").is_none(), "{updated}");

    let reviewer = Seat::new("removed").unwrap();
    let author = Seat::new("w1").unwrap();
    let mut ready = Note::new(author, s.coord_seat.clone(), Kind::Ready, "Ready");
    ready.repo = Some("alpha".into());
    ready.issue = 7;
    ready.head = Some(HEAD.into());
    let first = b.send(&ready).await.unwrap().seq;
    let mut review = ready.clone();
    review.sender = s.coord_seat.clone();
    review.recipient = reviewer.clone();
    review.kind = Kind::Review;
    let routed = b
        .send_with_id(&review, &format!("coord-routing-{first}"))
        .await
        .unwrap()
        .seq;
    let gh = FakeGh::default();
    let checkpoint = "coord.routing";
    b.state_put(
        checkpoint,
        &json!({
            "after": first - 1,
            "digest": [],
            "outbox": {
                "seq": first,
                "action": { "Review": { "pr": 7, "to": reviewer, "earlier": null, "url": "" } },
                "line": "alpha#7 → review by removed"
            }
        })
        .to_string(),
    )
    .await
    .unwrap();

    let queued = Note::new(
        ready.sender.clone(),
        s.coord_seat.clone(),
        Kind::Question,
        "Queued",
    );
    b.send(&queued).await.unwrap();
    let probe = b
        .send_with_id(&queued, "duplicate-window-probe")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let probe_again = b
        .send_with_id(&queued, "duplicate-window-probe")
        .await
        .unwrap();
    assert!(!probe_again.duplicate && probe.seq != probe_again.seq);

    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();
    let reviews = b
        .read_notes(&[reviewer], first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].seq, routed);
    let notes = b
        .read_notes(
            std::slice::from_ref(&s.controller),
            first,
            10,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(notes.len(), 4);
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.trim_end() == "Queued")
            .count(),
        3
    );
    assert!(notes[3].note.body.contains("review by removed"));

    // Lose the cursor update after sending the digest.
    b.state_put(
        checkpoint,
        &json!({
            "after": probe_again.seq,
            "digest": ["alpha#7 → review by removed"],
        })
        .to_string(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();

    // Lose the cursor update after forwarding a new input.
    let next = b.send(&queued).await.unwrap().seq;
    let mut forwarded = queued;
    forwarded.recipient = s.controller.clone();
    b.send_with_id(&forwarded, &format!("coord-routing-{next}"))
        .await
        .unwrap();
    b.state_put(
        checkpoint,
        &json!({
            "after": probe_again.seq,
            "digest": [],
            "outbox": {
                "seq": next,
                "action": { "Forward": { "to": s.controller } },
                "line": null
            }
        })
        .to_string(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    crate::routing::round(&gh, &s, &b, &[]).await.unwrap();
    let recovered = b
        .read_notes(&[s.controller], first, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(recovered.len(), 5);
    assert_eq!(
        recovered
            .iter()
            .filter(|n| n.note.body.contains("review by removed"))
            .count(),
        1
    );
    assert_eq!(
        recovered
            .iter()
            .filter(|n| n.note.body.trim_end() == "Queued")
            .count(),
        4
    );
    assert!(gh.calls().is_empty());
}

/// `gh` for [`a_pin_landing_finished_by_another_sync_is_done`]: at the first call matching
/// `trigger`, another sync finishes the landing of the pin pull request `n` (its
/// `landed.log` line, its record gone).
struct Racing {
    gh: FakeGh,
    bus: Bus,
    merge: String,
    trigger: &'static str,
    n: u64,
    raced: std::sync::atomic::AtomicBool,
}

impl Racing {
    fn new(gh: FakeGh, bus: Bus, merge: &str, trigger: &'static str, n: u64) -> Racing {
        Racing {
            gh,
            bus,
            merge: merge.into(),
            trigger,
            n,
            raced: Default::default(),
        }
    }
}

/// A fresh `prs` table whose row for the wrapper's pull request `n` says the review bot is
/// at its usage limit: the gate's table check would stop a landing there (BOTLIMIT).
async fn bot_limit_row(b: &Bus, n: u64) {
    let text = format!(
        "# read {}\nhgl-project\t{n}\t{}\topen\tlimit\t0\tpass\t{}\n",
        hgl_ai_proto::utc_now_stamp(),
        "d".repeat(40),
        hgl_ai_proto::utc_now_stamp()
    );
    store::put_latest(b, state::KEY_PRS, &text).await.unwrap();
}

impl crate::exec::Gh for Racing {
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.trigger)
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let line = format!("20261128T000000Z hgl-project #{} {}", self.n, self.merge);
            store::append_bounded(&self.bus, state::KEY_LANDED, &line, 100)
                .await
                .unwrap();
            crate::progress::delete(&self.bus, "hgl-project", self.n)
                .await
                .unwrap();
        }
        self.gh.exec(args, stdin).await
    }
}

/// hgl-ai#133: two syncs pick the same unfinished pin landing, and the other finishes it
/// first. This one finds it landed: done, not `NotLanded`, and the plan is still read. It
/// finds that before the gate, whose table says BOTLIMIT for the pull request (r6).
/// A dry run reads the hub too: it names an unfinished pin landing, rather than say the
/// pins are current.
#[tokio::test]
async fn a_pin_landing_finished_by_another_sync_is_done() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin = crate::progress::Progress::recorded(&"d".repeat(40), Some(pin_merge));
    crate::progress::write(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();

    let dry = crate::exec::ReadOnly(pins_current_gh(50, pin_merge));
    let r = crate::pins::sync(&dry, &s, Some(&b), &crate::pins::PinOpts::default(), true)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Would(l) if l == "would finish the landing of the pin pull request hgl-project#50"),
        "{r:?}"
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 50)
            .await
            .unwrap()
            .is_some()
    );

    bot_limit_row(&b, 50).await;
    let gh = Racing::new(
        pins_current_gh(50, pin_merge),
        bus(&h).await,
        pin_merge,
        "hgl-project/pulls/50",
        50,
    );
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(r.ok(), "{r:?}");
    assert!(
        matches!(&r, crate::pins::Synced::Current(l) if l == "pins current at cccccccc"),
        "{r:?}"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "landed once: {log}");
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "not finished again"
    );
}

/// r6 on #133: a sync finds an open pin pull request, and another sync lands it while this
/// one waits for the lock. This one finds it landed in `landed.log` before the gate (whose
/// table says BOTLIMIT): done, not `NotLanded` with "already MERGED".
#[tokio::test]
async fn an_open_pin_pull_request_landed_by_another_sync_is_done() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let head = "d".repeat(40);
    bot_limit_row(&b, 60).await;
    let stale = format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", "b".repeat(40));
    let open = format!("[{{\"number\":60,\"head\":{{\"sha\":\"{head}\"}}}}]");
    // First match wins: the wrapper's main holds an old compiler pin; the open pull
    // request's head holds the wanted ones.
    let gh = FakeGh::default()
        .on("pulls?state=open", &open)
        .on("hgl-project/contents/hgl-compiler?ref=main", &stale);
    let more = pins_current_gh(60, pin_merge);
    let r = std::mem::take(&mut *more.rules.lock().unwrap());
    gh.rules.lock().unwrap().extend(r);
    let gh = Racing::new(gh, bus(&h).await, pin_merge, "pulls?state=open", 60);
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(r.ok(), "{r:?}");
    assert!(
        matches!(&r, crate::pins::Synced::Landed(o) if o.outcome().kind() == crate::gate::Kind::AlreadyMerged),
        "{r:?}"
    );
    assert_eq!(posts(&gh.gh, "merge-async"), 0, "not merged again");
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "landed once: {log}");
}

/// The merged fixture at another head, into another base, or as another merge commit.
fn merged_otherwise(what: &str) -> String {
    let f = fixture("pr-merged.json");
    match what {
        "another head" => f.replace(HEAD, &"b".repeat(40)),
        "another base" => {
            assert!(f.contains("\"ref\": \"main\""), "the fixture's form");
            f.replace("\"ref\": \"main\"", "\"ref\": \"release\"")
        }
        "another merge" => f.replace(MERGE, &"c".repeat(40)),
        _ => unreachable!(),
    }
}

/// `src`'s one rule put first in `gh`: it answers ahead of the rest.
fn put_first(gh: &FakeGh, src: FakeGh) {
    let r = src.rules.lock().unwrap().remove(0);
    gh.rules.lock().unwrap().insert(0, r);
}

/// Nothing landed: no `landed.log`, no `main`, no `landed` notes, no comment.
async fn nothing_landed(b: &Bus, gh: &FakeGh, what: &str) {
    assert!(
        b.state_get(state::KEY_LANDED).await.unwrap().is_none(),
        "{what}"
    );
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "{what}"
    );
    assert!(landed_notes(b).await.is_empty(), "{what}");
    assert_eq!(posts(gh, "issues/7/comments"), 0, "{what}");
}

/// hgl-ai#123, part 1, `land::resume_recorded`: a record with a merge is not evidence
/// alone. GitHub, read now, shows that merge at the record's head into `main`, or nothing
/// is finished: BLOCKED, the record untouched.
#[tokio::test]
async fn a_recorded_merge_github_does_not_show_is_not_finished() {
    for what in ["another head", "another base", "another merge"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let rec = crate::progress::Progress::recorded(HEAD, Some(MERGE));
        store::put_latest(
            &b,
            &crate::progress::key("alpha", 7),
            &serde_json::to_string(&rec).unwrap(),
        )
        .await
        .unwrap();
        let gh = landing_gh(|g| g);
        put_first(
            &gh,
            FakeGh::default().on("pulls/7", &merged_otherwise(what)),
        );
        for l in [
            land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
                .await
                .unwrap(),
            land::land(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
                .await
                .unwrap(),
        ] {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Blocked,
                "{what}: {}",
                l.outcome.line
            );
            assert!(l.outcome.line.ends_with(" BLOCKED"), "{what}");
        }
        assert_eq!(
            crate::progress::read(&b, "alpha", 7).await.unwrap(),
            Some(rec),
            "{what}: untouched"
        );
        nothing_landed(&b, &gh, what).await;
    }
}

/// hgl-ai#123, part 1, `land::landed_earlier`: a `landed.log` line for the number, no
/// record. Found finished only when GitHub shows that merge at the head asked for into
/// `main`; else BLOCKED, naming what GitHub shows.
#[tokio::test]
async fn a_landed_log_line_github_does_not_show_is_not_landed() {
    for what in ["another head", "another base", "another merge"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let line = state::landed_line("20261128T000000Z", "alpha", 7, MERGE);
        store::append_bounded(&b, state::KEY_LANDED, &line, 100)
            .await
            .unwrap();
        let gh = FakeGh::default().on("pulls/7", &merged_otherwise(what));
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(l.outcome.line.ends_with(" BLOCKED"), "{}", l.outcome.line);
        assert!(!l.outcome.satisfied());
    }
    // As recorded: found landed, as before.
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let line = state::landed_line("20261128T000000Z", "alpha", 7, MERGE);
    store::append_bounded(&b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
    let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::AlreadyMerged,
        "{}",
        l.outcome.line
    );
}

/// hgl-ai#123, part 1, `land::settle_merged` (adoption): a pull request merged with no
/// record and no `landed.log` line is finished only at the head asked for into `main`.
#[tokio::test]
async fn a_merge_without_a_record_is_adopted_only_as_asked() {
    for what in ["another head", "another base"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let gh = landing_gh(|g| g);
        put_first(
            &gh,
            FakeGh::default().on("pulls/7", &merged_otherwise(what)),
        );
        let l = land::land(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(
            crate::progress::read(&b, "alpha", 7)
                .await
                .unwrap()
                .is_none(),
            "{what}"
        );
        nothing_landed(&b, &gh, what).await;
    }
}

/// hgl-ai#123, part 1, `pins::unfinished`: a pin landing record is finished only when the
/// pin pull request is merged as the record intended: its head, into `main`.
#[tokio::test]
async fn a_pin_record_merged_otherwise_is_not_unfinished() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let head = "d".repeat(40);
    let rec = crate::progress::Progress::intent(&head);
    store::put_latest(
        &b,
        &crate::progress::key("hgl-project", 60),
        &serde_json::to_string(&rec).unwrap(),
    )
    .await
    .unwrap();
    let gh = pins_current_gh(60, pin_merge);
    assert_eq!(
        crate::pins::unfinished(&gh, &s, &b).await.unwrap().landings,
        [(60, head.clone())],
        "merged as intended"
    );
    for (what, from, to) in [
        (
            "another base",
            "\"ref\": \"main\"".to_string(),
            "\"ref\": \"release\"".to_string(),
        ),
        ("another head", head.clone(), "e".repeat(40)),
    ] {
        let gh = pins_current_gh(60, pin_merge);
        for r in gh
            .rules
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|r| r.0 == "hgl-project/pulls/60")
        {
            assert!(r.1.stdout.contains(&from), "{what}: the fixture's form");
            r.1.stdout = r.1.stdout.replace(&from, &to);
        }
        let u = crate::pins::unfinished(&gh, &s, &b).await.unwrap();
        assert!(u.landings.is_empty(), "{what}");
        assert!(u.stopped.is_some(), "{what}: {u:?}");
    }
}

/// hgl-ai#123, part 1, `land::plan`: the dry run says what the run does, a pull request
/// merged at another head BLOCKED.
#[tokio::test]
async fn the_dry_run_holds_a_merge_to_the_intended_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let gh = FakeGh::default().on("pulls/7", &merged_otherwise("another head"));
    let l = land::plan(
        &gh,
        &s,
        Some(&b),
        "alpha",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
}

/// A `landed.log` line for alpha #7 at `merge`.
async fn log_line(b: &Bus, merge: &str) {
    let line = state::landed_line("20261128T000000Z", "alpha", 7, merge);
    store::append_bounded(b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
}

async fn put_alpha_record(b: &Bus, p: &crate::progress::Progress) {
    store::put_latest(
        b,
        &crate::progress::key("alpha", 7),
        &serde_json::to_string(p).unwrap(),
    )
    .await
    .unwrap();
}

/// hgl-ai#123, part 1 (r6 at 0b35e60e, P1): the hub's claims are reconciled before any
/// step. A record at HEAD (merged as MERGE, or only the intent) with a `landed.log` line
/// for the pull request at another merge: BLOCKED, the record and the log as they were, no
/// second line, no notes, no comment. With no record, the log's claim stops it before the
/// gate when GitHub shows the pull request open.
#[tokio::test]
async fn a_logged_merge_that_disagrees_stops_the_landing() {
    let other = "c".repeat(40);
    for what in ["merged record", "intent", "no record"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        log_line(&b, &other).await;
        let rec = match what {
            "merged record" => Some(crate::progress::Progress::recorded(HEAD, Some(MERGE))),
            "intent" => Some(crate::progress::Progress::intent(HEAD)),
            _ => None,
        };
        if let Some(p) = &rec {
            put_alpha_record(&b, p).await;
        }
        // GitHub: with no record it reads open, the others merged at HEAD as MERGE.
        let gh = if what == "no record" {
            merge_once_gh(|g| g)
        } else {
            let gh = merge_once_gh(|g| g);
            put_first(
                &gh,
                FakeGh::default().on("pulls/7", &fixture("pr-merged.json")),
            );
            gh
        };
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            l.outcome.line
        );
        assert!(
            l.outcome.line.contains("cccccccc"),
            "{what}: {}",
            l.outcome.line
        );
        let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
        assert_eq!(log.lines().count(), 1, "{what}: {log}");
        assert!(log.contains(&other), "{what}");
        let kept = crate::progress::read(&b, "alpha", 7).await.unwrap();
        match &rec {
            Some(p) => assert_eq!(kept.as_ref(), Some(p), "{what}: the record as it was"),
            // The log says landed, GitHub shows it open: stopped before the gate, no
            // merge request made and nothing recorded.
            None => {
                assert!(kept.is_none(), "{what}");
                assert_eq!(posts(&gh, "merge-async"), 0, "{what}: no merge request");
            }
        }
        assert!(landed_notes(&b).await.is_empty(), "{what}");
        assert_eq!(posts(&gh, "issues/7/comments"), 0, "{what}");
    }
}

/// hgl-ai#123, part 1 (r6 at 0b35e60e, P2): the dry run and the run hold GitHub to the
/// same claims. Only the recorded merge wrong, or only the logged one: both BLOCKED.
#[tokio::test]
async fn the_dry_run_and_the_run_agree_on_a_wrong_claim() {
    let other = "c".repeat(40);
    for what in ["recorded", "logged"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        if what == "recorded" {
            put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(&other))).await;
        } else {
            log_line(&b, &other).await;
        }
        let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            plan.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            plan.outcome.line
        );
        assert_eq!(
            run.outcome.kind(),
            crate::gate::Kind::Blocked,
            "{what}: {}",
            run.outcome.line
        );
        assert!(!plan.outcome.satisfied() && !run.outcome.satisfied());
    }
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P1): GitHub shows the pull request open, and the hub
/// claims a merge (a `landed.log` line, with or without an intent; or a merged record). No
/// merge is requested, the dry run and the run both say BLOCKED, and every record is kept.
#[tokio::test]
async fn no_merge_is_requested_over_a_merge_the_hub_claims() {
    let other = "c".repeat(40);
    for what in ["intent and logged", "logged", "recorded"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let rec = match what {
            "intent and logged" => Some(crate::progress::Progress::intent(HEAD)),
            "recorded" => Some(crate::progress::Progress::recorded(HEAD, Some(&other))),
            _ => None,
        };
        if let Some(p) = &rec {
            put_alpha_record(&b, p).await;
        }
        if what != "recorded" {
            log_line(&b, &other).await;
        }
        let gh = mergeable();
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        for l in [&plan, &run] {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Blocked,
                "{what}: {}",
                l.outcome.line
            );
            assert!(
                l.outcome.line.contains("cccccccc"),
                "{what}: {}",
                l.outcome.line
            );
        }
        assert_eq!(posts(&gh, "merge-async"), 0, "{what}: no merge request");
        assert_eq!(
            crate::progress::read(&b, "alpha", 7).await.unwrap(),
            rec,
            "{what}: the record as it was"
        );
        let log = b
            .state_get(state::KEY_LANDED)
            .await
            .unwrap()
            .map(|e| e.value);
        assert_eq!(
            log.map(|l| l.lines().count()).unwrap_or(0),
            usize::from(what != "recorded")
        );
    }
}

/// `gh` that writes a `landed.log` line for alpha #7 at `merge` while the merge request is
/// made, as another lander might.
struct LogRace {
    gh: FakeGh,
    bus: Bus,
    merge: String,
    raced: std::sync::atomic::AtomicBool,
    /// The call it writes the line at; the merge request by default.
    trigger: &'static str,
}

impl crate::exec::Gh for LogRace {
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains(self.trigger)
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            log_line(&self.bus, &self.merge).await;
        }
        self.gh.exec(args, stdin).await
    }
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P1): a `landed.log` line for the pull request at
/// another merge appears during the merge request. The read back re-reads the claims before
/// the merge is written: BLOCKED, the intent kept as it was, no merged record, no step.
#[tokio::test]
async fn a_claim_written_during_the_merge_request_keeps_the_intent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = LogRace {
        gh: merge_once_gh(|g| g),
        bus: bus(&h).await,
        merge: "c".repeat(40),
        raced: Default::default(),
        trigger: "merge-async --input",
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert!(
        gh.raced.load(std::sync::atomic::Ordering::SeqCst),
        "the race ran"
    );
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.line.contains("cccccccc"), "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent kept");
    assert_eq!(
        (rec.head.as_str(), rec.merge()),
        (HEAD, None),
        "the intent, not merged"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(landed_notes(&b).await.is_empty());
    assert_eq!(posts(&gh.gh, "issues/7/comments"), 0);
}

/// hgl-ai#123, part 1 (r6 at fcbcd22f, P2): a pin pull request whose record and GitHub
/// agree but whose `landed.log` line names another merge. The pins read current, but the
/// sync does not say so: the source landing stays PARTIAL, both records and the log kept.
#[tokio::test]
async fn a_pin_landing_the_log_disagrees_with_keeps_the_source_partial() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::write(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    let pin = crate::progress::Progress::recorded(&pin_head, Some(pin_merge));
    crate::progress::write(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();
    let line = state::landed_line("20261128T000000Z", "hgl-project", 50, &"c".repeat(40));
    store::append_bounded(&b, state::KEY_LANDED, &line, 100)
        .await
        .unwrap();
    let gh = pins_current_gh(50, pin_merge);
    let sync = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&sync, crate::pins::Synced::NotLanded(o) if o.line.contains("hgl-project #50")),
        "{sync:?}"
    );
    let l = land::land(
        &gh,
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    assert!(!l.outcome.satisfied());
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_some(),
            "{repo} #{n} kept"
        );
    }
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert_eq!(posts(&gh, "merge-async"), 0, "nothing merged");
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 1; read point 2): a `landed.log`
/// line for the pull request at another merge is written while the gate reads GitHub's
/// comparison. Right before the intent, the record and the log are read again: BLOCKED (rule
/// 6), no intent written, no merge request.
#[tokio::test]
async fn a_claim_logged_during_the_gate_stops_it_before_the_intent() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = LogRace {
        gh: merge_once_gh(|g| g),
        bus: bus(&h).await,
        merge: "c".repeat(40),
        raced: Default::default(),
        trigger: "compare/",
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert!(
        gh.raced.load(std::sync::atomic::Ordering::SeqCst),
        "the race ran"
    );
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Blocked,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.line.contains("cccccccc"), "{}", l.outcome.line);
    assert_eq!(posts(&gh.gh, "merge-async"), 0, "no merge request");
    assert!(
        crate::progress::read(&b, "alpha", 7)
            .await
            .unwrap()
            .is_none(),
        "no intent"
    );
}

/// The merged fixture with GitHub not showing its merge commit yet.
fn merged_no_commit(f: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(f).unwrap();
    let mut v = v;
    v["merge_commit_sha"] = serde_json::Value::Null;
    v.to_string()
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 2; rule 3 through `pins sync`):
/// the pin pull request merged at its record's head with no merge commit shown yet, the
/// pins reading current. The sync is not Current: the source landing stays PARTIAL, both
/// records kept.
#[tokio::test]
async fn a_pin_merge_with_no_commit_shown_keeps_the_source_partial() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::write(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    crate::progress::write(
        &b,
        "hgl-project",
        50,
        &crate::progress::Progress::intent(&pin_head),
    )
    .await
    .unwrap();
    let gh = pins_current_gh(50, pin_merge);
    for r in gh
        .rules
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.0 == "hgl-project/pulls/50")
    {
        r.1.stdout = merged_no_commit(&r.1.stdout);
    }
    let sync = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&sync, crate::pins::Synced::NotLanded(o) if o.kind() == crate::gate::Kind::Wait),
        "{sync:?}"
    );
    let l = land::land(
        &gh,
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &land::LandOpts::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Partial,
        "{}",
        l.outcome.line
    );
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_some(),
            "{repo} #{n} kept"
        );
    }
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 3; rule 3 before rule 9): the
/// merge request is refused, then the pull request reads merged at the head asked for with
/// no merge commit shown. WAIT, the intent kept.
#[tokio::test]
async fn a_refused_request_then_a_merge_with_no_commit_waits() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    let gh = merge_once_gh(|g| g);
    put_first(
        &gh,
        FakeGh::default().fail(
            "pulls/7/merge-async",
            "gh: Pull Request is not mergeable (HTTP 405)",
        ),
    );
    for r in gh
        .rules
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|r| r.0 == "pulls/7" && !r.2)
    {
        r.1.stdout = merged_no_commit(&r.1.stdout);
    }
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Wait,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.retry);
    let rec = crate::progress::read(&b, "alpha", 7)
        .await
        .unwrap()
        .expect("the intent kept");
    assert_eq!((rec.head.as_str(), rec.merge()), (HEAD, None));
}

/// hgl-ai#123, part 1, one verdict (r6 at c209b33d, probe 4; rules 1 and 3): with no merge
/// commit shown, a recorded or logged commit is WAIT in the dry run and the run alike; a
/// record and log that disagree are BLOCKED in both, whatever GitHub shows.
#[tokio::test]
async fn the_dry_run_and_the_run_agree_with_no_commit_shown() {
    let other = "c".repeat(40);
    for (what, want) in [
        ("recorded", crate::gate::Kind::Wait),
        ("logged", crate::gate::Kind::Wait),
        ("record and log disagree", crate::gate::Kind::Blocked),
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        match what {
            "recorded" => {
                put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(MERGE))).await
            }
            "logged" => log_line(&b, MERGE).await,
            _ => {
                put_alpha_record(&b, &crate::progress::Progress::recorded(HEAD, Some(MERGE))).await;
                log_line(&b, &other).await;
            }
        }
        let gh = FakeGh::default().on("pulls/7", &merged_no_commit(&fixture("pr-merged.json")));
        let o = land::LandOpts::default();
        let plan = land::plan(&gh, &s, Some(&b), "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        let run = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
            .await
            .unwrap();
        assert_eq!(
            plan.outcome.kind(),
            want,
            "{what}: plan {}",
            plan.outcome.line
        );
        assert_eq!(run.outcome.kind(), want, "{what}: run {}", run.outcome.line);
        assert_eq!(posts(&gh, "merge-async"), 0, "{what}");
    }
}

/// `gh` that, at the first read of the wrapper's gitlinks, has another lander take the
/// wrapper's landing lock and record the pin pull request #50 merged, as a concurrent pin
/// landing does; it keeps the lock (`keep`) or releases it.
struct PinRace {
    gh: FakeGh,
    bus: Bus,
    keep: bool,
    held: tokio::sync::Mutex<Option<crate::lock::LandLock>>,
    raced: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for PinRace {
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        if args.join(" ").contains("hgl-project/contents/")
            && !self.raced.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let lock =
                crate::lock::LandLock::acquire(&self.bus, "hgl-project", "racer", Duration::ZERO)
                    .await
                    .unwrap();
            let p = crate::progress::Progress::recorded(
                &"d".repeat(40),
                Some("02e99ea5e46457bac035ca8a2699b6b6575b32ed"),
            );
            crate::progress::write(&self.bus, "hgl-project", 50, &p)
                .await
                .unwrap();
            if self.keep {
                *self.held.lock().await = Some(lock);
            } else {
                lock.release().await;
            }
        }
        self.gh.exec(args, stdin).await
    }
}

/// r6 at 8b13d48e, P2: a pin landing concurrent with the source's pins sync records its
/// merge between the sync's scan of the pin records (the pin pull request open: a sync in
/// flight) and its read of the gitlinks. The sync does not report the pins current: the
/// source landing stays PARTIAL with its record, the pin record kept. Whether the other
/// lander still holds the wrapper's lock or has released it.
#[tokio::test]
async fn a_pin_landing_during_the_pins_read_keeps_the_source_partial() {
    for keep in [true, false] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["hgl-compiler".into()];
        let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
        let pin_head = "d".repeat(40);
        let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
        for step in [
            crate::progress::LANDED_LOG,
            crate::progress::MAIN,
            crate::progress::NOTES,
            crate::progress::COMMENT,
        ] {
            src.mark(step);
        }
        crate::progress::write(&b, "hgl-compiler", 7, &src)
            .await
            .unwrap();
        crate::progress::write(
            &b,
            "hgl-project",
            50,
            &crate::progress::Progress::intent(&pin_head),
        )
        .await
        .unwrap();
        // The pin pull request reads open at the scan, merged after.
        let gh = pins_current_gh(50, pin_merge);
        let open = fixture("pr-open.json")
            .replace("\"number\": 7", "\"number\": 50")
            .replace(HEAD, &pin_head)
            .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
        put_first(&gh, FakeGh::default().once("hgl-project/pulls/50", &open));
        let gh = PinRace {
            gh,
            bus: bus(&h).await,
            keep,
            held: Default::default(),
            raced: Default::default(),
        };
        let l = land::land(
            &gh,
            &s,
            &b,
            "hgl-compiler",
            7,
            HEAD,
            &land::LandOpts::default(),
        )
        .await
        .unwrap();
        assert!(
            gh.raced.load(std::sync::atomic::Ordering::SeqCst),
            "keep {keep}: the race ran"
        );
        assert_eq!(
            l.outcome.kind(),
            crate::gate::Kind::Partial,
            "keep {keep}: {}",
            l.outcome.line
        );
        for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
            assert!(
                crate::progress::read(&b, repo, n).await.unwrap().is_some(),
                "keep {keep}: {repo} #{n} kept"
            );
        }
        if let Some(lock) = gh.held.lock().await.take() {
            lock.release().await;
        }
    }
}

/// r6 at 8b13d48e, P2: the dry run takes the head as the run does: 40 hex, refused before
/// any GitHub call.
#[tokio::test]
async fn the_dry_run_refuses_a_short_head_as_the_run_does() {
    let s = settings();
    let gh = FakeGh::default().on("pulls/7", &fixture("pr-merged.json"));
    assert!(
        land::plan(
            &gh,
            &s,
            None,
            "alpha",
            7,
            "1234",
            &land::LandOpts::default()
        )
        .await
        .is_err()
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

#[tokio::test]
async fn bot_intents_are_cleaned_after_pr_moves_or_bot_reviews_without_table() {
    use crate::bot_request::{self, Request};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    s.review_bot = "chatgpt-codex-connector".into();
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    for outcome in ["moved", "draft", "closed", "reviewed"] {
        let gh = FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", &fixture("pr-open.json"))
            .on("--paginate", "[]")
            .fail("-X POST", "failed before posting");
        assert!(
            bot_request::request(&gh, &s, &b, "alpha", 7, head)
                .await
                .is_err()
        );
        assert_eq!(b.state_keys("botreq.").await.unwrap().len(), 1);
        let pr = match outcome {
            "moved" => {
                fixture("pr-open.json").replace(head, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            }
            "draft" => fixture("pr-open.json").replace("\"draft\": false", "\"draft\": true"),
            "closed" => {
                fixture("pr-open.json").replace("\"state\": \"open\"", "\"state\": \"closed\"")
            }
            _ => fixture("pr-open.json"),
        };
        let reviews = if outcome == "reviewed" {
            serde_json::json!([{"user":{"login":"chatgpt-codex-connector[bot]"},"commit_id":head}])
                .to_string()
        } else {
            "[]".into()
        };
        let gh = FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", &reviews)
            .on("pulls/7", &pr)
            .on("--paginate", "[]");
        let result = bot_request::pass(&gh, &s, &b, false).await.unwrap();
        assert_eq!(result.len(), 1, "{outcome}");
        if outcome == "reviewed" {
            assert!(matches!(result[0].3, Ok(Request::Already)));
        } else {
            assert!(
                matches!(result[0].3, Ok(Request::Refused(_))),
                "{outcome}: {:?}",
                result[0].3
            );
        }
        assert!(
            b.state_keys("botreq.").await.unwrap().is_empty(),
            "{outcome}"
        );
        assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
        assert!(b.state_get("decisions.log").await.unwrap().is_none());
    }
}

#[tokio::test]
async fn bot_pass_obeys_hold_and_ignores_stale_table() {
    use crate::bot_request;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let row = |stamp: &str| {
        format!("# read {stamp}\nalpha\t7\t{head}\topen\tnone\t0\tpending\t{stamp}\n")
    };
    store::put_latest(&b, state::KEY_PRS, &row("20200101T000000Z"))
        .await
        .unwrap();
    let gh = FakeGh::default();
    assert!(
        bot_request::pass(&gh, &s, &b, false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(gh.calls().is_empty());
    store::put_latest(&b, state::KEY_PRS, &row(&hgl_ai_proto::utc_now_stamp()))
        .await
        .unwrap();
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    assert!(matches!(
        bot_request::pass(&gh, &s, &b, false).await,
        Err(Error::Locked(_))
    ));
    assert!(matches!(
        bot_request::request(&gh, &s, &b, "alpha", 7, head).await,
        Err(Error::Locked(_))
    ));
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn bot_two_concurrent_requests_contend_on_one_lease() {
    use crate::{
        bot_request::{self, Request},
        exec::{Gh, Output},
    };
    struct PausePost {
        inner: FakeGh,
        started: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }
    impl Gh for PausePost {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
            if args.iter().any(|a| a == "POST") {
                self.started.notify_one();
                self.resume.notified().await;
            }
            self.inner.exec(args, stdin).await
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.owner = "owner".into();
    s.repos = vec!["alpha".into()];
    let head = "1f461fa77bba922fe81383df4c475feb58b7c233";
    let gh = PausePost {
        inner: FakeGh::default()
            .on("api user", r#"{"login":"owner"}"#)
            .on("pulls/7/reviews", "[]")
            .on("pulls/7", &fixture("pr-open.json"))
            .on("--paginate", "[]")
            .on("-X POST", r#"{"created_at":"2026-01-01T00:00:00Z"}"#),
        started: tokio::sync::Notify::new(),
        resume: tokio::sync::Notify::new(),
    };
    let first = bot_request::request(&gh, &s, &b, "alpha", 7, head);
    let other = async {
        gh.started.notified().await;
        let result = bot_request::request(&gh, &s, &b, "alpha", 7, head).await;
        gh.resume.notify_one();
        result
    };
    let (first, second) = tokio::join!(first, other);
    assert_eq!(first.unwrap(), Request::Posted);
    assert!(matches!(second, Err(Error::Locked(_))));
    assert_eq!(
        gh.inner
            .calls()
            .iter()
            .filter(|c| c.contains("-X POST"))
            .count(),
        1
    );
    assert_eq!(
        b.state_get("decisions.log")
            .await
            .unwrap()
            .unwrap()
            .value
            .lines()
            .count(),
        1
    );
}

/// `gh` that, at the first read of the pull request after the merge request (the read
/// back), lets the landing's lease expire and has the next holder take the lock and act on
/// the record: `next` writes its accepted intent (`Some`) or finishes the merge, deleting
/// the record and logging the merge (`None`).
struct LeaseRace {
    gh: FakeGh,
    bus: Bus,
    next: Option<crate::progress::Progress>,
    put: std::sync::atomic::AtomicBool,
    raced: std::sync::atomic::AtomicBool,
    held: tokio::sync::Mutex<Option<LandLock>>,
}

impl crate::exec::Gh for LeaseRace {
    async fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> crate::Result<crate::exec::Output> {
        use std::sync::atomic::Ordering::SeqCst;
        let call = args.join(" ");
        if call.contains("pulls/7/merge-async") {
            self.put.store(true, SeqCst);
        } else if call.contains("pulls/7")
            && !call.contains("pulls/7/")
            && self.put.load(SeqCst)
            && !self.raced.swap(true, SeqCst)
        {
            let end = Instant::now() + Duration::from_secs(20);
            let lock = loop {
                match LandLock::acquire(&self.bus, "alpha", "next", Duration::ZERO).await {
                    Ok(l) => break l,
                    Err(Error::Locked(_)) if Instant::now() < end => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            match &self.next {
                Some(p) => crate::progress::write(&self.bus, "alpha", 7, p)
                    .await
                    .unwrap(),
                None => {
                    log_line(&self.bus, MERGE).await;
                    crate::progress::delete(&self.bus, "alpha", 7)
                        .await
                        .unwrap();
                }
            }
            *self.held.lock().await = Some(lock);
        }
        self.gh.exec(args, stdin).await
    }
}

/// r6 at 8b13d48e (supplement), P1: the landing's lease expires during the read back after
/// the merge request and the next holder acts on the record. The former holder confirms
/// the lease after the read and, having lost it, writes nothing: refused, it does not
/// delete the next holder's intent; merged, it does not recreate a record the next holder
/// finished and removed.
#[tokio::test]
async fn a_lease_lost_during_the_read_back_writes_nothing() {
    for refused in [true, false] {
        let Some(h) = hub() else { return };
        let a = Bus::connect_url(&h.url, None).await.unwrap();
        a.provision_with(ProvisionOptions {
            locks_max_age: Duration::from_secs(1),
        })
        .await
        .unwrap();
        authored_and_reviewed(&a).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let open = fixture("pr-open.json");
        let gh = merge_once_gh(|g| if refused { g.once("pulls/7", &open) } else { g });
        if refused {
            put_first(
                &gh,
                FakeGh::default().fail(
                    "pulls/7/merge-async",
                    "gh: Pull Request is not mergeable (HTTP 405)",
                ),
            );
        }
        let next = crate::progress::Progress::intent(HEAD);
        let gh = LeaseRace {
            gh,
            bus: Bus::connect_url(&h.url, None).await.unwrap(),
            next: refused.then(|| next.clone()),
            put: Default::default(),
            raced: Default::default(),
            held: Default::default(),
        };
        // Never refreshed in the background: it expires after the bucket's max_age.
        let held = LandLock::acquire_every(
            &a,
            "lock.land.alpha",
            "former",
            Duration::ZERO,
            Duration::from_secs(3600),
        )
        .await
        .unwrap();
        let r = land::merge_locked(
            &gh,
            &s,
            &a,
            "alpha",
            7,
            HEAD,
            &land::LandOpts::default(),
            &held,
        )
        .await;
        assert!(
            gh.raced.load(std::sync::atomic::Ordering::SeqCst),
            "refused {refused}: the race ran"
        );
        assert!(
            matches!(&r, Err(Error::LeaseLost(m))
                if m.ends_with("stopped before recording the merge request's result for alpha #7")),
            "refused {refused}: {:?}",
            r.as_ref().map(|l| l.outcome.line.clone())
        );
        assert_eq!(posts(&gh.gh, "pulls/7/merge-async"), 1, "refused {refused}");
        let rec = crate::progress::read(&a, "alpha", 7).await.unwrap();
        if refused {
            assert_eq!(rec, Some(next), "the next holder's intent kept");
        } else {
            assert_eq!(rec, None, "no record recreated over the finished landing");
        }
        held.release().await;
        if let Some(l) = gh.held.lock().await.take() {
            l.release().await;
        }
    }
}

/// r6 at 8b13d48e (supplement), P2: the pull request reads open at the landing's entry and
/// merged at every read after. The gate decides on the entry read (no read of its own), so
/// the merge is judged by the shared verdict at the read back: merged as intended with its
/// commit, CONFIRMED and landed; merged into another base, BLOCKED and not retried. Neither
/// is a WAIT.
#[tokio::test]
async fn a_merge_after_the_entry_read_is_judged_by_the_verdict() {
    for base in ["main", "release"] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        authored_and_reviewed(&b).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let gh = merge_once_gh(|g| g);
        if base == "release" {
            for r in gh
                .rules
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|r| r.0 == "pulls/7" && !r.2)
            {
                r.1.stdout = merged_otherwise("another base");
            }
        }
        // Merged already: GitHub refuses the merge request.
        put_first(
            &gh,
            FakeGh::default().fail(
                "pulls/7/merge-async",
                "gh: Pull Request is not mergeable (HTTP 405)",
            ),
        );
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &land::LandOpts::default())
            .await
            .unwrap();
        let rec = crate::progress::read(&b, "alpha", 7).await.unwrap();
        if base == "main" {
            assert_eq!(
                l.outcome.kind(),
                crate::gate::Kind::Merged,
                "{}",
                l.outcome.line
            );
            assert!(l.outcome.satisfied(), "{}", l.outcome.line);
            let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
            assert!(
                log.trim_end().ends_with(&format!("alpha #7 {MERGE}")),
                "{log}"
            );
            assert_eq!(rec, None, "finished");
        } else {
            assert_eq!(
                (l.outcome.kind(), l.outcome.retry),
                (crate::gate::Kind::Blocked, false),
                "{}",
                l.outcome.line
            );
            assert!(
                l.outcome.line.contains("into release"),
                "{}",
                l.outcome.line
            );
            nothing_landed(&b, &gh, base).await;
        }
    }
}
