#[path = "train_review.rs"]
mod renewal;

use super::*;
use crate::train;
use hgl_ai_proto::build::{BuilderRecord, Platform, builder_inbox};

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn admission_skips_configured_labels_and_unreadable_labels() {
    use crate::{bot::NoteState, candidates::Candidate, train::Admission};
    use serde_json::json;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    s.gates
        .entry("demo".into())
        .or_default()
        .auto_land_block_labels
        .push("manual-only".into());
    let pr = json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":r.head,"ref":"feature","repo":{"full_name":s.full("demo")}},"base":{"ref":"main"},"draft":false}).to_string();
    let comments = fixture("comments-clean.json").replace(HEAD, &r.head);
    let candidate = Candidate {
        repo: "demo".into(),
        number: 7,
        head: r.head.clone(),
        note: NoteState::Ready,
        ready_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        url: String::new(),
    };
    let build_gh = |labels: &str| {
        auto_land_fixture(
            FakeGh::default()
                .on(
                    "reviewThreads",
                    r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
                .on("issues/7/labels?per_page=100", labels)
                .on("issues/7/comments?", &comments)
                .on("pulls/7/files?", &fixture("pr-files.json"))
                .on("pulls/7 -H Accept:", "+fn ok() {}\n")
                .on("pulls/7", &pr)
                .on("pulls?state=open", "[]")
                .on("compare/", r#"{"ahead_by":0}"#)
                .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
                .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":r.m1}}).to_string(),
                ),
            &s.full("demo"),
            &r.m1,
        )
    };
    // Control: with no blocking label, the candidate is admitted.
    let clear_gh = build_gh("[]");
    let clear_gate = train::GateAdapter {
        gh: &clear_gh,
        settings: &s,
        bus: &r.b,
        repo: "demo",
        url: "unused",
        builds: None,
    };
    assert!(clear_gate.approved(&candidate, &r.m1).await.unwrap());

    for labels in [
        r#"[{"name":"risk-high"}]"#,
        r#"[{"name":"hold"}]"#,
        r#"[{"name":"needs-native-check"}]"#,
        r#"[{"name":"manual-only"}]"#,
        "{}",
    ] {
        let gh = build_gh(labels);
        let gate = train::GateAdapter {
            gh: &gh,
            settings: &s,
            bus: &r.b,
            repo: "demo",
            url: "unused",
            builds: None,
        };
        assert!(!gate.approved(&candidate, &r.m1).await.unwrap(), "{labels}");
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn train_step_admits_listed_ready_before_unlisted_and_skips_nonready() {
    use serde_json::json;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    parked_builder(&r).await;
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    rules.verdicts = vec![r.name.into()];
    r.b.state_put("train.order.demo", "8 9").await.unwrap();
    let node = |number: u64, author: &str| {
        json!({
            "number": number, "headRefOid": r.head, "baseRefName": "main",
            "late": {"nodes": [{"author":{"login":author}, "body":format!("[codex] Ready: demo#{number} at {}", r.head), "createdAt":format!("2026-11-29T00:00:0{}Z", number - 7)}]}
        })
    };
    let batch = json!({"data":{"rateLimit":{"remaining":4900}, "r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[node(7,"octo"),node(8,"octo"),node(9,"foreign")]}}}}).to_string();
    let pr = |number| {
        json!({"number":number,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":r.head,"ref":"feature","repo":{"full_name":s.full("demo")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let comments = fixture("comments-clean.json").replace(HEAD, &r.head);
    let gh = FakeGh::default()
        .on(
            "pullRequest(number:",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on("api graphql", &batch)
        .on("pulls/7", &pr(7))
        .on("pulls/8", &pr(8))
        .on("pulls/9", &pr(9))
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":r.m1}}).to_string(),
        )
        .on("issues/7/comments?", &comments)
        .on("issues/8/comments?", &comments)
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
    let gh = auto_land_fixture(gh, &s.full("demo"), &r.m1);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let pass = train::step(
        &gh,
        &s,
        &r.b,
        "demo",
        origin.to_str().unwrap(),
        false,
        Some(&controller_builds()),
    )
    .await
    .unwrap();
    assert_eq!(pass.lines, ["#8: entered train", "#7: entered train"]);
    assert_eq!(
        train::read(&r.b, "demo")
            .await
            .unwrap()
            .train
            .cars
            .iter()
            .map(|c| c.pr)
            .collect::<Vec<_>>(),
        [8, 7]
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn coordinator_admits_unlisted_ready_on_next_page_after_clean_receipt() {
    use serde_json::json;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut s = settings();
    s.repos = vec!["demo".into()];
    let rules = s.gates.entry("demo".into()).or_default();
    rules.review_receipt = true;
    rules.train = true;
    rules.verdicts = vec![r.name.into()];
    let branch = "codex/980-format-patterns";
    let node = json!({"number":7,"headRefOid":r.head,"headRefName":branch,"baseRefName":"main",
        "late":{"nodes":[{"author":{"login":"octo"},"body":format!("[codex] Ready: demo#7 at {}",r.head),"createdAt":"2026-11-29T00:00:00Z"}]}});
    let page = |nodes, more| {
        json!({"data":{"rateLimit":{"remaining":4900},
        "r0":{"pullRequests":{"nodes":nodes,"pageInfo":{"hasNextPage":more,"endCursor":"page2"}}}}})
        .to_string()
    };
    let pr = json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,
        "mergeable_state":"clean","head":{"sha":r.head,"ref":branch},"base":{"ref":"main"},"draft":false});
    let gh = FakeGh::default()
        .on("endCursor=page2", &page(json!([node]), false))
        .on(
            "pullRequest(number:",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on("api graphql", &page(json!([]), true))
        .on("pulls/7", &pr.to_string())
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":r.m1}}).to_string(),
        )
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
    let gh = auto_land_fixture(gh, &s.full("demo"), &r.m1);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let pass = async || {
        train::step_coordinator(
            &gh,
            &s,
            &r.b,
            "demo",
            origin.to_str().unwrap(),
            Some(&controller_builds()),
        )
        .await
        .unwrap()
    };
    register_pr_author(&r.b, "demo").await;
    assert!(pass().await.lines.is_empty());
    super::landing::clean_gate_receipt(&r.b, &s, "demo", &r.head, &r.m1).await;
    assert!(
        train::preferred_order(&r.b, "demo")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(pass().await.lines, ["#7: entered train"]);
    assert_eq!(
        train::read(&r.b, "demo").await.unwrap().train.cars[0].head,
        r.head
    );
    // A PR-side departure requires a newer Ready even with the same clean receipt.
    let key = r.key(&r.head, &r.m1).await;
    let verdict = |word: &str, rev| {
        format!(
            "{} {} {word} 20261129-120000-aaaaab parked r{rev}",
            r.head, r.m1
        )
    };
    let rev = r.rev().await;
    r.b.verdict_put(&key, &verdict("fail", rev)).await.unwrap();
    let train_rev = train::read(&r.b, "demo").await.unwrap().revision();
    let posted = json!([{"user":{"login":"octo"}, "body":format!("[{}] Train: demo#7 at {} gate blocked (train revision {train_rev})",s.controller_runtime, r.head)}]);
    let gh = gh
        .once("issues/7/comments?", "[]")
        .on("issues/7/comments?", &posted.to_string())
        .on("-X POST", "{}");
    let pass = async || {
        train::step_coordinator(&gh, &s, &r.b, "demo", origin.to_str().unwrap(), None)
            .await
            .unwrap()
    };
    assert_eq!(pass().await.lines, ["#7: left after gate failure"]);
    assert_eq!(
        r.b.read_page(&[Seat::new("w1").unwrap()], 1, 100)
            .await
            .unwrap()
            .0
            .len(),
        1,
        "author alerted in the departure pass"
    );
    r.b.verdict_put(&key, &verdict("pass", rev)).await.unwrap();
    assert!(pass().await.lines.is_empty());
    assert!(pass().await.lines.is_empty());
    assert_eq!(
        train::status(&gh, &s, &r.b, "demo").await.unwrap(),
        ["#7: waiting for a newer Ready (local build failed)"]
    );
    let (alerts, _) =
        r.b.read_page(&[Seat::new("w1").unwrap()], 1, 100)
            .await
            .unwrap();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].note.issue, 980);
    assert!(alerts[0].note.body.contains("local build failed"));
    assert!(alerts[0].note.body.contains("new Ready"));
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn departed_follower_alerts_once_and_reuses_ready_when_predecessor_lands() {
    use serde_json::json;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    s.clone_url = r
        .seed
        .parent()
        .unwrap()
        .join("origin.git")
        .display()
        .to_string();
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    rules.verdicts = vec![r.name.into()];
    register_pr_author(&r.b, "demo").await;
    let branch = "codex/980-format-patterns";
    let own = commit_on(&r.seed, branch, &r.m1, "follower.txt", "own");
    git(&r.seed, &["merge", "--no-edit", &r.head]);
    git(&r.seed, &["push", "origin", branch]);
    let merged = git(&r.seed, &["rev-parse", "HEAD"]);
    let t1 = "2026-11-29T00:00:00Z";
    let departure = json!({"cars":[],"left":[{"pr":7,"at":"20261129T010000Z",
        "why":"local build did not run","infrastructure":{"head":merged,"ready_at":t1},
        "contaminated_head":merged,"contaminated_ahead":[r.head]}]});
    r.b.state_put("train.demo", &departure.to_string())
        .await
        .unwrap();
    let pr = json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,
        "mergeable_state":"clean","head":{"sha":merged,"ref":branch},"base":{"ref":"main"},"draft":false});
    let batch = |main: &str| {
        json!({"data":{"rateLimit":{"remaining":4900},"r0":{
        "main":{"target":{"oid":main}}, "pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[{"number":7,"headRefOid":merged,"headRefName":branch,"baseRefName":"main",
        "late":{"nodes":[{"createdAt":t1,"author":{"login":"octo"},"body":format!("[codex] Ready: demo#7 at {own}")},
            {"createdAt":"2026-11-29T00:01:00Z","author":{"login":"octo"},"body":format!("[codex] Approved at {own}")}]}}]}}}})
    };
    let github = |main: &str| {
        auto_land_fixture(
            FakeGh::default()
                .on(
                    "pullRequest(number:",
                    r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
                .on("api graphql", &batch(main).to_string())
                .on("pulls/7", &pr.to_string())
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":main}}).to_string(),
                )
                .on(
                    "issues/7/comments?",
                    &fixture("comments-clean.json").replace(HEAD, &merged),
                )
                .on("compare/", r#"{"ahead_by":0}"#)
                .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
                .on("/status?", r#"{"total_count":0,"statuses":[]}"#),
            &s.full("demo"),
            main,
        )
    };
    let pass = async |gh: &FakeGh| {
        train::step_coordinator(gh, &s, &r.b, "demo", &s.clone_url, None)
            .await
            .unwrap_or_else(|e| panic!("{e}: {:?}", gh.calls().last()))
    };
    let before = github(&r.m1);
    for _ in 0..2 {
        assert!(pass(&before).await.lines.is_empty());
    }
    let status = train::status(&before, &s, &r.b, "demo").await.unwrap();
    assert!(
        status[0].contains(&format!("waiting for predecessor {}", r.head)),
        "{status:?}"
    );
    let notes =
        r.b.read_page(&[Seat::new("w1").unwrap()], 1, 100)
            .await
            .unwrap()
            .0;
    assert_eq!(notes.len(), 1);
    assert!(notes[0].note.body.contains(&r.head));
    assert!(notes[0].note.body.contains("new Ready"));
    let (infos, _, _) = crate::coord::round(&before, &s).await.unwrap();
    let lines = crate::pipeline::lines(
        &r.b,
        &s,
        &infos,
        &crate::forge::github::round::parse_round(&batch(&r.m1), &s.repos).unwrap(),
        "",
    )
    .await
    .unwrap();
    assert!(
        lines.contains("checking readmission history") && lines.contains(&r.head),
        "{lines}"
    );
    let landed = github(&r.head);
    assert!(
        train::status(&landed, &s, &r.b, "demo").await.unwrap()[0]
            .contains("waiting for admission")
    );
    assert_eq!(pass(&landed).await.lines, ["#7: entered train"]);
    let train = train::read(&r.b, "demo").await.unwrap().train;
    assert!(train.left.is_empty());
    assert_eq!(train.cars[0].head, merged);
}

pub(super) async fn parked_builder(r: &GateRig) -> BuilderRecord {
    let builder = BuilderRecord {
        running_version: String::new(),
        running_commit: None,
        started_at: String::new(),
        pid: None,
        projected_bases: true,
        measurement_jobs: true,
        recipe_schema: None,
        power: Default::default(),
        label: "parked".into(),
        inbox: builder_inbox("parked").unwrap(),
        platform: Platform::current().unwrap(),
        arch: String::new(),
        image_digest: None,
        executor: "local".into(),
        proxy: None,
        reachable: true,
        reason: None,
        state: "active".into(),
        slots: 1,
        queue: None,
        change_slots: Vec::new(),
        busy: 1,
        free_gb: None,
        toolchains: Default::default(),
        missing_toolchains: Default::default(),
        sdks: None,
        hgraph_sdk_tags: None,
        provisions: Default::default(),
        updated_at: hgl_ai_proto::utc_now_stamp(),
        restarts: None,
        outgoing: None,
        waiting: None,
        takeover_pending: false,
        step_mode: None,
        remote_boot: None,
        restart_window: None,
    };
    r.b.builder_put(&builder).await.unwrap();
    builder
}

#[test]
fn conflicting_train_pair_skips_build_and_resumes_sendback_after_not_run() {
    // Keep the 2 MiB budget that exposed #423 even if the harness stack changes.
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(conflicting_train_pair());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn conflicting_train_pair() {
    use serde_json::{Value, json};

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    parked_builder(&r).await;
    register_pr_author(&r.b, "demo").await;
    let branch = "codex/980-format-patterns";
    let follower = commit_on(&r.seed, branch, &r.m1, "g.txt", "conflicting g\n");
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    rules.verdicts = vec![r.name.into()];
    let node = |number: u64, head: &str, at: &str| {
        json!({
            "number": number, "headRefOid": head,
            "late": {"nodes": [{
                "author": {"login":"octo"},
                "body": format!("[codex] Ready: demo#{number} at {head}"),
                "createdAt": at
            }]}
        })
    };
    let batch = json!({"data":{
        "rateLimit":{"remaining":4900},
        "r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[
            node(7, &r.head, "2026-11-29T00:00:00Z"),
            node(8, &follower, "2026-11-29T00:00:01Z")
        ]}}
    }})
    .to_string();
    let pr = |number, head: &str, branch| {
        json!({
            "number":number, "state":"open", "merged":false, "merge_commit_sha":null,
            "mergeable":true, "mergeable_state":"clean",
            "head":{"sha":head,"ref":branch,"repo":{"full_name":s.full("demo")}},
            "base":{"ref":"main"}, "draft":false
        })
        .to_string()
    };
    let review = |head: &str| fixture("comments-clean.json").replace(HEAD, head);
    let github = || {
        auto_land_fixture(
            FakeGh::default()
                .on(
                    "pullRequest(number:",
                    r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
                .on("api graphql", &batch)
                .on("pulls/7", &pr(7, &r.head, "feature"))
                .on("pulls/8", &pr(8, &follower, branch))
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":r.m1}}).to_string(),
                )
                .on("issues/7/comments?", &review(&r.head))
                .on("compare/", r#"{"ahead_by":0}"#)
                .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
                .on("/status?", r#"{"total_count":0,"statuses":[]}"#),
            &s.full("demo"),
            &r.m1,
        )
    };
    let comments = review(&follower);
    let gh = github().on("issues/8/comments?", &comments);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let url = origin.to_str().unwrap();
    let pass = async |gh: &FakeGh, bus: &Bus| {
        train::step_coordinator(gh, &s, bus, "demo", url, Some(&controller_builds())).await
    };
    let runs = || hgl_ai_build::store::runs(&r.b, Some("demo"), false, 10);
    assert_eq!(
        pass(&gh, &r.b).await.unwrap().lines,
        ["#7: entered train", "#8: entered train"]
    );
    let queued = runs().await.unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].head.as_deref(), Some(r.head.as_str()));

    // Interrupt the sendback after recording its intent. A previously queued
    // builder can still report a checkout refusal before the train resumes.
    let interrupted = github()
        .on("issues/8/comments?", &comments)
        .fail("-X POST", "interrupted");
    assert!(pass(&interrupted, &r.b).await.is_err());
    let pending = train::read(&r.b, "demo")
        .await
        .unwrap()
        .train
        .pending
        .unwrap();
    assert_eq!(pending.op, train::Operation::Sendback);
    assert_eq!(pending.pr, 8);
    assert!(
        pending.notes[0]
            .body
            .contains(&format!("Merge {} into", r.head))
    );
    assert!(pending.notes[0].body.contains("    \"g.txt\"\n"));
    assert_eq!(pending.result.as_deref(), Some(r.m1.as_str()));
    let route_subject = "hgl.routing.event.demo.8";
    let routes = async |bus: &Bus| {
        bus.history(
            hgl_ai_proto::STREAM_ROUTING,
            route_subject,
            chrono::DateTime::UNIX_EPOCH,
            10,
        )
        .await
        .unwrap()
    };
    let decisions = routes(&r.b).await;
    assert_eq!(decisions.len(), 1, "event is durable before GitHub");
    let event: hgl_ai_proto::routing::RoutingEvent =
        serde_json::from_slice(&decisions[0].payload).unwrap();
    assert_eq!(event.rule, "train-merge-conflict");
    assert_eq!(event.to.as_deref(), Some("w1"));
    assert_eq!(runs().await.unwrap().len(), 1);
    let rev = r.rev().await;
    let key = hgl_ai_proto::build::verdict_key("demo", 8, r.name, &follower, &r.head, rev);
    r.b.verdict_put(&key, &format!(
        "{follower} {} not-run 20261129-120000-aaaaaa parked r{rev} head {} does not merge onto {}",
        r.head, &follower[..12], r.head
    )).await.unwrap();

    let mut posted: Vec<Value> = serde_json::from_str(&comments).unwrap();
    posted.push(json!({"user":{"login":"octo"},"body":pending.notes[0].body}));
    let mut restarted = github().on("-X POST", "{}");
    for _ in 0..2 {
        restarted = restarted.once("issues/8/comments?", &comments);
    }
    let restarted = restarted.on("issues/8/comments?", &json!(posted).to_string());
    let other = bus(&r.h).await;
    pass(&restarted, &other).await.unwrap();
    let saved = train::read(&other, "demo").await.unwrap().train;
    assert!(saved.pending.is_none());
    assert!(saved.left.is_empty());
    assert_eq!(saved.cars[1].asked.as_deref(), Some(r.head.as_str()));
    assert_eq!(
        restarted
            .calls()
            .iter()
            .filter(|call| call.contains("-X POST"))
            .count(),
        1
    );
    let notes = other
        .read_notes(&[Seat::new("w1").unwrap()], 1, 10, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].note, pending.notes[0]);
    assert_eq!(routes(&other).await.len(), 1);
    assert_eq!(runs().await.unwrap().len(), 1);

    let lock = LandLock::acquire(&other, "demo", "test stale request", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&other, "demo").await.unwrap();
    snapshot.train.cars[1].asked_at = Some("20200101T000000Z".into());
    train::write(&other, "demo", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    for _ in 0..2 {
        pass(&restarted, &other).await.unwrap();
    }
    let (notes, _) = other
        .read_page(std::slice::from_ref(&s.controller), 1, 20)
        .await
        .unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|item| item.note.body.contains("Merge-only request still waiting"))
            .count(),
        1
    );
    assert_eq!(routes(&other).await.len(), 2, "only one stalled decision");
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn merge_worker_preserves_the_live_independent_receipt() {
    use hgl_ai_proto::{HostRecord, TaskKey};
    use serde_json::json;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let main = "b".repeat(40);
    let mut s = settings();
    let repo = "demo";
    s.repos = vec![repo.into()];
    s.gates.entry(repo.into()).or_default().review_receipt = true;
    let seat = |name| Seat::new(name).unwrap();
    s.implementor_pool.seats = vec![seat("w2")];
    super::landing::clean_gate_receipt(&b, &s, repo, HEAD, &main).await;
    let trees = b.trees().await.unwrap();
    let task = TaskKey {
        repo: repo.into(),
        issue: 980,
    };
    let pr = crate::gate::Pr::from_rest(&crate::testutil::json("pr-open.json")).unwrap();
    let mut host: HostRecord = serde_json::from_value(json!({
        "host": "test", "memcap_gb": 1, "work_root_free_gb": 1, "updated_at": "now",
        "seats": [
            {"seat":"w1", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt",
             "turn":{"started_at":"now", "task":{"repo":"demo", "issue":981}}},
            {"seat":"w2", "role":"implementor", "runtime":"claude", "family":"claude", "model":"sonnet"},
            {"seat":"w3", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt"},
            {"seat":"r1", "role":"reviewer", "runtime":"claude", "family":"claude", "model":"opus"}
        ]
    })).unwrap();
    let gh = FakeGh::default();
    let pick = async |settings: &crate::Settings| {
        crate::routing::worker::merge_worker(
            &gh,
            &b,
            settings,
            &trees,
            &task,
            &seat("w1"),
            &pr,
            HEAD,
            &main,
        )
        .await
        .unwrap()
    };
    b.host_put(&host).await.unwrap();
    assert_eq!(
        pick(&s).await,
        None,
        "w2 would disqualify the only clean receipt"
    );
    s.implementor_pool.seats.push(seat("w3"));
    assert_eq!(pick(&s).await, Some(seat("w3")));
    host.seats.pop();
    b.host_put(&host).await.unwrap();
    assert_eq!(
        pick(&s).await,
        None,
        "the merge-only reviewer must still be live"
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn busy_author_front_handoff_yields_and_returns_to_its_position() {
    use serde_json::json;

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let main = commit_on(&r.seed, "main", &r.m1, "g.txt", "main's g\n");
    let branch = "codex/980-format-patterns";
    let old = commit_on(&r.seed, branch, &r.m1, "g.txt", "branch's g\n");
    let tail = commit_on(&r.seed, "tail", &main, "tail.txt", "tail\n");
    let dependent = commit_on(&r.seed, "dependent", &main, "dependent.txt", "dependent\n");
    register_pr_author(&r.b, "demo").await;
    let w1 = Seat::new("w1").unwrap();
    let w2 = Seat::new("w2").unwrap();
    let host = serde_json::from_value(json!({
        "host": "test", "memcap_gb": 1, "work_root_free_gb": 1, "updated_at": "now",
        "seats": [
            {"seat":"w1", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt",
             "turn":{"started_at":"now", "task":{"repo":"demo", "issue":981}}},
            {"seat":"w2", "role":"implementor", "runtime":"codex", "family":"gpt", "model":"gpt"}
        ]
    }))
    .unwrap();
    r.b.host_put(&host).await.unwrap();
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    s.implementor_pool.seats = vec![w1.clone(), w2.clone()];
    s.gates.get_mut("demo").unwrap().train = true;
    let origin = r.seed.parent().unwrap().join("origin.git");
    let url = origin.to_str().unwrap();
    let start = "2026-11-29T00:00:00Z";
    let node = |number: u64, head: &str, at: &str| {
        json!({"number":number,"headRefOid":head,"baseRefName":"main",
            "late":{"nodes":[{"author":{"login":"octo"},"createdAt":at,
            "body":format!("[codex] Ready: demo#{number} at {head}")}]}})
    };
    let pr = |number, head: &str, branch, mergeable| {
        json!({"number":number,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":mergeable,
            "mergeable_state":if mergeable {"clean"} else {"dirty"},
            "head":{"sha":head,"ref":branch},"base":{"ref":"main"},"draft":false})
        .to_string()
    };
    let github = |head: &str, observed: &str, at: &str| {
        let batch = json!({"data":{"rateLimit":{"remaining":4900},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},
            "nodes":[node(7,observed,at),node(8,&tail,start)]}}}})
        .to_string();
        auto_land_fixture(
            FakeGh::default()
                .on(
                    "pullRequest(number:",
                    r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
                .on("api graphql", &batch)
                .on("/files?", "[]")
                .on("pulls/7", &pr(7, head, branch, head != old))
                .on("pulls/8", &pr(8, &tail, "tail", true))
                .on(
                    "git/ref/heads/main",
                    &json!({"object":{"sha":main}}).to_string(),
                )
                .on(
                    "issues/8/comments?",
                    &fixture("comments-clean.json").replace(HEAD, &tail),
                )
                .on("compare/", r#"{"status":"ahead","ahead_by":0}"#)
                .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
                .on("/status?", r#"{"total_count":0,"statuses":[]}"#),
            &s.full("demo"),
            &main,
        )
    };
    let pass = async |gh: &FakeGh| train::step_coordinator(gh, &s, &r.b, "demo", url, None).await;
    let lock = LandLock::acquire(&r.b, "demo", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&r.b, "demo").await.unwrap();
    snapshot.train.cars.push(train::Car {
        pr: 7,
        own: old.clone(),
        head: old.clone(),
        ready_at: start.into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&r.b, "demo", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;

    let comments = fixture("comments-clean.json").replace(HEAD, &old);
    let interrupted = github(&old, &old, start)
        .on("issues/7/comments?", &comments)
        .fail("-X POST", "interrupted");
    let failure = pass(&interrupted).await.unwrap_err();
    let pending = train::read(&r.b, "demo")
        .await
        .unwrap()
        .train
        .pending
        .unwrap_or_else(|| panic!("{failure:?}; calls: {:?}", interrupted.calls()));
    assert_eq!(pending.op, train::Operation::Sendback);
    assert_eq!(pending.notes[0].recipient, w2);
    assert_eq!(pending.notes[0].issue, 980);
    assert_eq!(pending.notes[0].branch.as_deref(), Some(branch));
    assert_eq!(pending.notes[1].recipient, w1);
    assert!(pending.notes[1].task().is_none());
    assert!(pending.notes[1].body.contains("Stand down"));
    let posted = json!([{"user":{"login":"octo"},"body":pending.notes[0].body}]);
    let restarted = github(&old, &old, start).on("issues/7/comments?", &posted.to_string());
    pass(&restarted).await.unwrap();
    let notes =
        r.b.read_notes(&[w1, w2], 1, 10, Duration::ZERO)
            .await
            .unwrap();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0].note, pending.notes[1]);
    assert_eq!(notes[1].note, pending.notes[0]);
    assert!(
        !restarted
            .calls()
            .iter()
            .any(|call| call.contains("-X POST"))
    );
    let status = train::status(&restarted, &s, &r.b, "demo").await.unwrap();
    assert!(status[0].contains("waiting for w2 for "), "{status:?}");

    let lock = LandLock::acquire(&r.b, "demo", "advance clock fixture", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&r.b, "demo").await.unwrap();
    snapshot.train.cars[0].asked_at = Some("20200101T000000Z".into());
    snapshot.train.cars.push(train::Car {
        pr: 9,
        own: dependent.clone(),
        head: dependent.clone(),
        asked: Some(old.clone()),
        waiting_on: Some(Seat::new("w3").unwrap()),
        delegated: false,
        ..snapshot.train.cars[0].clone()
    });
    train::write(&r.b, "demo", &lock, &mut snapshot)
        .await
        .unwrap();
    let landing = crate::progress::Progress::intent_by(&old, crate::intent::Lander::Coordinator);
    r.b.state_put("landing.demo.7", &serde_json::to_string(&landing).unwrap())
        .await
        .unwrap();
    lock.release().await;
    assert!(pass(&restarted).await.unwrap().front.is_some());
    assert!(
        train::read(&r.b, "demo")
            .await
            .unwrap()
            .train
            .left
            .is_empty()
    );
    r.b.state_del("landing.demo.7").await.unwrap();

    git(&r.seed, &["checkout", "--quiet", branch]);
    git(
        &r.seed,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "-s",
            "ours",
            &main,
            "-m",
            "Resolve conflict",
        ],
    );
    git(&r.seed, &["push", "--quiet", "origin", branch]);
    let merged = git(&r.seed, &["rev-parse", "HEAD"]);
    // The open-PR batch still sees the old head when the individual PR read sees the merge.
    let stale = github(&merged, &old, start);
    let yielded = pass(&stale).await.unwrap();
    assert!(yielded.front.is_none());
    assert!(yielded.lines[0].starts_with("#7: yielded"));
    assert_eq!(pass(&stale).await.unwrap().lines, ["#8: entered train"]);
    let saved = train::read(&r.b, "demo").await.unwrap().train;
    assert_eq!(saved.cars[0].pr, 8);
    assert_eq!(
        saved.left.iter().map(|left| left.pr).collect::<Vec<_>>(),
        [7, 9]
    );
    assert_eq!(saved.left[1].why, "requested predecessor yielded");
    git(&r.seed, &["checkout", "--quiet", "dependent"]);
    git(
        &r.seed,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "-s",
            "ours",
            &old,
            "-m",
            "Merge requested predecessor",
        ],
    );
    git(&r.seed, &["push", "--quiet", "origin", "dependent"]);
    let dependent_merge = git(&r.seed, &["rev-parse", "HEAD"]);
    assert_eq!(
        train::history::readmission_block(url, &dependent_merge, &main, &saved.left, 9, None)
            .await
            .unwrap()
            .as_deref(),
        Some(old.as_str()),
        "the parked follower cannot return with the unlanded predecessor in its history"
    );
    assert!(
        train::requested_merge_base(&restarted, &s, &r.b, "demo", 7, &old, &merged, &main, &tail)
            .await
            .unwrap(),
        "the merge-only review can still recognize its requested main after yielding"
    );
    let ready = github(&merged, &merged, "2026-11-29T00:00:02Z").on(
        "issues/7/comments?",
        &fixture("comments-clean.json").replace(HEAD, &merged),
    );
    let lock = LandLock::acquire(&r.b, "demo", "live follower request", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&r.b, "demo").await.unwrap();
    snapshot.train.cars[0].asked = Some(main.clone());
    snapshot.train.cars[0].asked_at = Some(hgl_ai_proto::utc_now_stamp());
    train::write(&r.b, "demo", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    let waiting = pass(&ready).await.unwrap();
    assert!(waiting.lines[0].starts_with("#8: waiting"));
    let lock = LandLock::acquire(&r.b, "demo", "settle follower request", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&r.b, "demo").await.unwrap();
    assert_eq!(snapshot.train.cars.len(), 1);
    assert_eq!(snapshot.train.cars[0].asked.as_deref(), Some(main.as_str()));
    assert!(!snapshot.train.cars[0].rebuild);
    snapshot.train.cars[0].asked = None;
    train::write(&r.b, "demo", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    assert_eq!(pass(&ready).await.unwrap().lines, ["#7: returned to train"]);
    let saved = train::read(&r.b, "demo").await.unwrap().train;
    assert_eq!(
        saved.left.iter().map(|left| left.pr).collect::<Vec<_>>(),
        [9]
    );
    assert_eq!(
        saved.cars.iter().map(|car| car.pr).collect::<Vec<_>>(),
        [7, 8]
    );
    assert_eq!(saved.cars[0].head, merged);
}

#[tokio::test]
async fn train_build_request_recovers_each_interrupted_dispatch() {
    use crate::builds::{Requests, VerdictState, verdict_state_with};
    use hgl_ai_build::{request, store};
    use hgl_ai_proto::build::{BUILD_VERSION, reply_seat, run_key};
    use serde_json::json;

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let b = &r.b;
    let other = bus(&r.h).await;
    let builder = parked_builder(&r).await;
    let slot = format!("train.build.demo.7.{}", r.name);
    let check = async |bus: &Bus| {
        let lock = LandLock::acquire(bus, "demo", "resume", Duration::ZERO)
            .await
            .unwrap();
        let outcome = verdict_state_with(
            Some(bus),
            Requests::Train(Some((&controller_builds(), &lock))),
            None,
            "demo",
            7,
            r.name,
            &r.head,
            &r.m1,
        )
        .await
        .unwrap();
        lock.release().await;
        outcome
    };

    // Each recipe gives a fresh pair. Stop after the intent, after the queued
    // summary, and after publishing the note but before marking it sent.
    for written in 0..=2 {
        let (_, recipe) = store::recipe_put(b, &format!("{GATE_RECIPE}# {written}\n"), None)
            .await
            .unwrap();
        let id = format!("20261129-120000-{written:06x}");
        let lock = LandLock::acquire(b, "demo", "interrupted", Duration::ZERO)
            .await
            .unwrap();
        let intent = json!({
            "asked": {"head": r.head, "main": r.m1, "recipe": recipe,
                      "id": id, "builder": builder.label, "asks": 1},
            "sent": false
        });
        b.state_put(&slot, &intent.to_string()).await.unwrap();
        let job = BuildJob {
            measurement: false,
            worktree_trigger: None,
            at_ready: false,
            train_base: Vec::new(),
            v: BUILD_VERSION,
            id: id.clone(),
            repo: "demo".into(),
            head: r.head.clone(),
            base: Some(r.m1.clone()),
            issue: 7,
            steps: None,
            recipe_rev: None,
            keep_going: false,
            cold: false,
            worktree: false,
            source: None,
            verdict: Some(r.name.into()),
            full: false,
            reply_to: reply_seat(&id).unwrap(),
            notify: None,
            requester: "controller".into(),
        };
        if written >= 1 {
            store::run_put(b, &request::queued(&job, &builder))
                .await
                .unwrap();
        }
        let summary = b.build_get(&run_key(&id)).await.unwrap();
        if written == 2 {
            let note = request::note(Seat::new("controller").unwrap(), &builder, &job).unwrap();
            b.send_with_id(&note, &format!("train-build-{id}"))
                .await
                .unwrap();
        }
        assert!(matches!(
            LandLock::acquire(&other, "demo", "racing pass", Duration::ZERO).await,
            Err(Error::Locked(_))
        ));
        lock.release().await;

        for bus in [&other, b, &other, b] {
            assert_eq!(
                check(bus).await,
                VerdictState::Building(format!("asked {id} of parked"))
            );
        }
        let saved = b.build_get(&run_key(&id)).await.unwrap().unwrap();
        if let Some(before) = summary {
            assert_eq!(
                saved.revision, before.revision,
                "queued summary was rewritten"
            );
        }
        let jobs = b
            .read_notes(std::slice::from_ref(&builder.inbox), 1, 10, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(jobs.len(), written + 1);
        assert_eq!(
            store::runs(b, None, false, 10).await.unwrap().len(),
            written + 1
        );
    }

    // An early refusal can leave a final summary without a verdict.
    let mut run = store::run_get(b, "20261129-120000-000002")
        .await
        .unwrap()
        .unwrap();
    run.status = hgl_ai_proto::build::BuildStatus::NotRun;
    run.reason = Some("builder cannot write verdicts".into());
    store::run_put(b, &run).await.unwrap();
    assert_eq!(
        verdict_state_with(
            Some(&other),
            Requests::Train(None),
            None,
            "demo",
            7,
            r.name,
            &r.head,
            &r.m1
        )
        .await
        .unwrap(),
        VerdictState::NotRun("builder cannot write verdicts".into())
    );
}

#[tokio::test]
async fn train_removes_car_with_stored_not_run_after_restart() {
    train_rechecks_transient_departure(crate::gate::GateFailure::BuildNotRun).await;
}

#[tokio::test]
async fn train_readmits_after_threads_resolve_at_the_same_ready_head() {
    train_rechecks_transient_departure(crate::gate::GateFailure::Unresolved).await;
}

#[tokio::test]
async fn train_readmits_after_hosted_checks_pass_at_the_same_ready_head() {
    train_rechecks_transient_departure(crate::gate::GateFailure::ChecksFailed).await;
}

async fn train_rechecks_transient_departure(failure: crate::gate::GateFailure) {
    use crate::gate::GateFailure;
    use serde_json::{Value, json};
    let unresolved = failure == GateFailure::Unresolved;
    let checks = failure == GateFailure::ChecksFailed;

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    parked_builder(&r).await;
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    if !checks {
        rules.verdicts = vec![r.name.into()];
    }
    let lock = LandLock::acquire(&r.b, "demo", "first pass", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&r.b, "demo").await.unwrap();
    for pr in [7, 8] {
        snap.train.cars.push(train::Car {
            pr,
            own: r.head.clone(),
            head: r.head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&r.b, "demo", &lock, &mut snap).await.unwrap();
    if failure == GateFailure::BuildNotRun {
        r.b.verdict_put(
            &r.key(&r.head, &r.m1).await,
            &format!(
                "{} {} not-run 20261129-120000-aaaaaa parked r{} untrusted build error",
                r.head,
                r.m1,
                r.rev().await
            ),
        )
        .await
        .unwrap();
    }
    lock.release().await;

    let pr = |number| {
        json!({
            "number": number, "state": "open", "merged": false, "merge_commit_sha": null,
            "mergeable": true, "mergeable_state": "clean",
            "head": {"sha": r.head, "ref": "feature", "repo": {"full_name": s.full("demo")}},
            "base": {"ref": "main"}, "draft": false
        })
        .to_string()
    };
    let reviewed = fixture("comments-clean.json").replace(HEAD, &r.head);
    let mut posted: Vec<Value> = serde_json::from_str(&reviewed).unwrap();
    posted.push(json!({
        "user":{"login":"octo"},
        "body":format!("[{}] Train: demo#7 at {} gate blocked (train revision {})\n", s.controller_runtime, r.head, train::read(&r.b, "demo").await.unwrap().revision())
    }));
    let node = json!({"number":7, "headRefOid":r.head, "headRefName":"feature", "baseRefName":"main",
        "late":{"nodes":[{"author":{"login":"octo"}, "body":format!("[codex] Ready: demo#7 at {}", r.head), "createdAt":"2026-11-29T00:00:00Z"}]}});
    let batch = json!({"data":{"rateLimit":{"remaining":4900},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[node]}}}});
    let github = |recovered: bool| {
        let conclusion = if checks && !recovered {
            "failure"
        } else {
            "success"
        };
        FakeGh::default()
        .on(
            "pullRequest(number: 7)",
            &json!({"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[
                {"id":"PRRT_train_1","isResolved":!unresolved || recovered,"comments":{"nodes":[{"author":{"login":"reviewer","__typename":"User"}}]}}
            ]}}}}}).to_string(),
        )
                .on(
                    "pullRequest(number: 8)",
                    r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
                )
                .on("api graphql", &batch.to_string())
                .on("pulls/7/files", "[]")
                .on("pulls/8/files", "[]")
                .on("application/vnd.github.v3.diff", &fixture("pr.diff"))
        .on("pulls/7", &pr(7))
        .on("pulls/8", &pr(8))
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":r.m1}}).to_string(),
        )
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/check-runs?", &json!({"total_count":1,"check_runs":[{"id":1,"head_sha":r.head,"name":"hosted","status":"completed","conclusion":conclusion}]}).to_string())
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
        .once("issues/7/comments?", &reviewed)
        .on("issues/7/comments?", &json!(posted).to_string())
        .on("issues/8/comments?", &reviewed)
        .on("-X POST", "{}")
    };
    let gh = auto_land_fixture(github(false), &s.full("demo"), &r.m1);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let other = bus(&r.h).await;
    let lines = train::step(
        &gh,
        &s,
        &other,
        "demo",
        origin.to_str().unwrap(),
        false,
        Some(&controller_builds()),
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: left after gate failure"]);
    let resumed = train::read(&other, "demo").await.unwrap().train;
    assert!(resumed.pending.is_none());
    assert_eq!(resumed.left[0].pr, 7);
    assert_eq!(resumed.cars.len(), 1);
    assert_eq!(resumed.cars[0].pr, 8);
    assert!(resumed.cars[0].rebuild);
    assert!(
        hgl_ai_build::store::runs(&other, None, false, 1)
            .await
            .unwrap()
            .is_empty()
    );
    let calls = gh.calls();
    assert_eq!(calls.iter().filter(|c| c.contains("-X POST")).count(), 1);
    assert!(!calls.iter().any(|c| c.contains("untrusted build error")));
    assert_eq!(resumed.left[0].why, failure.reason());
    assert!(resumed.left[0].infrastructure.is_some());
    let url = origin.to_str().unwrap();
    if unresolved {
        let lock = LandLock::acquire(&other, "demo", "rebuild complete", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&other, "demo").await.unwrap();
        snap.train.cars[0].rebuild = false;
        train::write(&other, "demo", &lock, &mut snap)
            .await
            .unwrap();
        lock.release().await;
        let key =
            hgl_ai_proto::build::verdict_key("demo", 8, r.name, &r.head, &r.m1, r.rev().await);
        other
            .verdict_put(
                &key,
                &format!(
                    "{} {} pass 20261129-120000-aaaaab parked r{}",
                    r.head,
                    r.m1,
                    r.rev().await
                ),
            )
            .await
            .unwrap();
    } else {
        // Keep the drop future out of the shared test frame during the nested gate recheck.
        Box::pin(train::drop_car(&gh, &s, &other, "demo", 8, url, false))
            .await
            .unwrap();
    }
    let pass = train::step(&gh, &s, &other, "demo", url, false, None)
        .await
        .unwrap();
    if unresolved {
        assert_eq!(pass.lines, ["#8: land front"]);
        assert_eq!(pass.front.unwrap().pr, 8);
    } else {
        assert!(pass.lines.is_empty(), "the transient block still holds");
    }
    r.b.verdict_put(
        &r.key(&r.head, &r.m1).await,
        &format!(
            "{} {} pass 20261129-120000-aaaaab parked r{}",
            r.head,
            r.m1,
            r.rev().await
        ),
    )
    .await
    .unwrap();
    let restarted = bus(&r.h).await;
    let resolved = auto_land_fixture(github(true), &s.full("demo"), &r.m1);
    let pass = train::step(&resolved, &s, &restarted, "demo", url, false, None)
        .await
        .unwrap();
    if unresolved {
        assert_eq!(pass.lines, ["#8: land front", "#7: entered train"]);
        let revision = train::read(&restarted, "demo").await.unwrap().revision();
        let front = serde_json::to_value(pass.front.unwrap()).unwrap();
        assert_eq!(front["revision"], revision);
    } else {
        assert_eq!(pass.lines, ["#7: entered train"]);
    }
    assert!(
        !train::read(&restarted, "demo")
            .await
            .unwrap()
            .train
            .left
            .iter()
            .any(|l| l.pr == 7)
    );
}

/// The front and first follower have not finished their builds. The next
/// followers branch independently from main, so their bases must be replayed.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn queued_cars_build_the_entire_prefix_up_to_free_slots() {
    use hgl_ai_build::exec::{Checkout, Executor, local::Local};
    use hgl_ai_proto::build::BuildJob;
    use serde_json::{Value, json};

    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    rules.verdicts = vec!["macos".into()];
    let url = r.seed.parent().unwrap().join("origin.git");
    let url = url.to_str().unwrap();
    s.clone_url = url.into();
    let mut nodes = Vec::new();
    let mut cars = Vec::new();
    let mut gh = FakeGh::default()
        .on(
            "pullRequest(number:",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on(
            "git/ref/heads/main",
            &json!({"object":{"sha":r.m1}}).to_string(),
        )
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
        .on("Accept: application/vnd.github.v3.diff", "");
    for pr in [7, 8, 9, 10, 3] {
        let branch = format!("car-{pr}");
        let head = commit_on(&r.seed, &branch, &r.m1, &branch, "change");
        cars.push(json!({"pr":pr,"own":head,"head":head,"ready_at":"20261201T000000Z"}));
        nodes
            .push(json!({"number":pr,"baseRefName":"main","headRefName":branch,"headRefOid":head}));
        let pull = json!({"number":pr,"state":"open","merged":false,"merge_commit_sha":null,
            "mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":branch,"repo":{"full_name":s.full("demo")}},
            "base":{"ref":"main"},"draft":false});
        gh = gh
            .on(&format!("pulls/{pr}/files"), "[]")
            .on(&format!("pulls/{pr}"), &pull.to_string())
            .on(
                &format!("issues/{pr}/comments?"),
                &fixture("comments-clean.json").replace(HEAD, &head),
            );
    }
    let batch = json!({"data":{"rateLimit":{"remaining":4900},"r0":{"main":{"target":{"oid":r.m1}},"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":nodes}}}});
    let gh = auto_land_fixture(
        gh.on("api graphql", &batch.to_string()),
        &s.full("demo"),
        &r.m1,
    );
    r.b.state_put(
        "train.demo",
        &json!({"cars":cars,"pending":null,"left":[]}).to_string(),
    )
    .await
    .unwrap();
    let mut one = parked_builder(&r).await;
    one.platform = Platform::Macos;
    one.slots = 2;
    one.busy = 0;
    let mut two = one.clone();
    two.label = "second".into();
    two.inbox = builder_inbox(&two.label).unwrap();
    two.busy = 1;

    // These parked builders have no service renewing their records. Git work
    // across passes can outlast HOSTS_TTL, so publish fresh heartbeats before
    // each decision that needs the queued jobs to pin the prefix.
    let heartbeat = async |builders: [&BuilderRecord; 2]| {
        for builder in builders {
            let mut record = builder.clone();
            record.updated_at = hgl_ai_proto::utc_now_stamp();
            r.b.builder_put(&record).await.unwrap();
        }
    };
    let pass = async |b: &Bus, builders: [&BuilderRecord; 2]| {
        heartbeat(builders).await;
        let pass = Box::pin(train::step_coordinator(
            &gh,
            &s,
            b,
            "demo",
            url,
            Some(&controller_builds()),
        ))
        .await
        .unwrap();
        assert!(pass.front.is_none());
        assert!(pass.lines.iter().any(|s| s == "#7: gate waiting"));
    };
    let jobs = async || {
        let mut jobs = Vec::<BuildJob>::new();
        for builder in [&one.inbox, &two.inbox] {
            let (notes, _) =
                r.b.read_page(std::slice::from_ref(builder), 1, 64)
                    .await
                    .unwrap();
            jobs.extend(
                notes
                    .iter()
                    .filter(|n| n.note.kind == hgl_ai_proto::Kind::Build)
                    .map(|n| serde_json::from_str::<BuildJob>(&n.note.body).unwrap()),
            );
        }
        jobs.sort_by_key(|j| j.issue);
        jobs
    };
    heartbeat([&one, &two]).await;
    let dry = train::step(&gh, &s, &r.b, "demo", url, true, Some(&controller_builds()))
        .await
        .unwrap();
    let planned = dry
        .lines
        .iter()
        .filter(|line| line.contains("would build ahead"))
        .collect::<Vec<_>>();
    assert_eq!(planned.len(), 2, "{:?}", dry.lines);
    assert!(planned[0].starts_with("#8:") && planned[1].starts_with("#9:"));
    assert!(jobs().await.is_empty());
    pass(&r.b, [&one, &two]).await;
    // The pass publishes the console's view with the state (hgl-ai#735).
    let published = train::read(&r.b, "demo")
        .await
        .unwrap()
        .train
        .view
        .expect("a published view");
    assert!(
        published
            .rows
            .iter()
            .any(|row| row.car && row.pr == 7 && !row.state.is_empty()),
        "{:?}",
        published.rows
    );
    let first = jobs().await;
    assert_eq!(first.iter().map(|j| j.issue).collect::<Vec<_>>(), [7, 8, 9]);
    let restarted = bus(&r.h).await;
    pass(&restarted, [&one, &two]).await;
    assert_eq!(jobs().await, first);
    two.busy = 0;
    pass(&restarted, [&one, &two]).await;
    let jobs = jobs().await;
    assert_eq!(
        jobs.iter().map(|j| j.issue).collect::<Vec<_>>(),
        [7, 8, 9, 10]
    );
    assert_eq!(
        jobs[3].train_base,
        cars[..3]
            .iter()
            .map(|c| c["head"].as_str().unwrap())
            .collect::<Vec<_>>()
    );
    let (mut infos, _, _) = crate::coord::round(&gh, &s).await.unwrap();
    let round = crate::forge::github::round::parse_round(&batch, &s.repos).unwrap();
    let table = crate::pipeline::lines(&r.b, &s, &infos, &round, "")
        .await
        .unwrap();
    let rows: Vec<Value> = table
        .lines()
        .filter_map(|l| l.strip_prefix("# car\t"))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for (row, job) in rows.iter().skip(1).zip(jobs.iter().skip(1)) {
        assert_eq!(row["state"], "building ahead");
        assert_eq!(row["builds"][0]["job"], job.id);
        assert_eq!(row["base"].as_str(), job.base.as_deref());
    }
    infos
        .iter_mut()
        .find(|p| p.row.number == 8)
        .unwrap()
        .row
        .head = r.m1.clone();
    let moved = crate::pipeline::lines(&r.b, &s, &infos, &round, "")
        .await
        .unwrap();
    assert!(
        !moved.contains(&jobs[3].id),
        "a moved predecessor invalidates the projected base"
    );
    let job = &jobs[3];
    let exec = Local::new(
        r.seed.parent().unwrap().join("build"),
        Default::default(),
        Default::default(),
    );
    let mut checkout = Checkout {
        author: hgl_ai_config::install::InstallProfile::legacy()
            .builder_git
            .clone(),
        id: job.id.clone(),
        repo: job.repo.clone(),
        url: url.into(),
        head: job.head.clone(),
        base: job.base.clone(),
        train_base: job.train_base.clone(),
        issue: job.issue,
        shell: false,
        slot: None,
        worktree: None,
    };
    let ws = exec.prepare(&checkout).unwrap();
    assert_eq!(ws.base_sha, job.base);
    for pr in [7, 8, 9, 10] {
        assert!(
            std::path::Path::new(&ws.src)
                .join(format!("car-{pr}"))
                .exists()
        );
    }
    // #10 is building on the synthetic merge of #7, #8 and #9. Check the
    // edit under a hold as well, before the builder has written any verdict.
    let original = train::read(&r.b, "demo").await.unwrap().train.cars;
    let base = job.base.as_deref().unwrap();
    assert_ne!(base, original[2].head);
    for held in [false, true] {
        if held {
            r.b.state_put("hold", "20990101T000000Z held")
                .await
                .unwrap();
        }
        heartbeat([&one, &two]).await;
        train::edit_order(&gh, &s, &r.b, "demo", train::OrderEdit::Set(vec![3]))
            .await
            .unwrap();
        assert_eq!(
            train::read(&r.b, "demo").await.unwrap().train.cars,
            original
        );
    }
    r.b.state_del("hold").await.unwrap();

    // The coordinator replays the preference after the job finishes. Exercise
    // both the exact pass and a pass on the same cumulative tree at another base.
    let mut run = hgl_ai_build::store::run_get(&r.b, &job.id)
        .await
        .unwrap()
        .unwrap();
    run.status = hgl_ai_proto::build::BuildStatus::Pass;
    hgl_ai_build::store::run_put(&r.b, &run).await.unwrap();
    two.busy = two.slots;
    one.busy = one.slots;
    let rev = r.rev().await;
    let path = std::path::Path::new(&ws.src);
    let merged = git(path, &["rev-parse", "HEAD"]);
    let tree = git(path, &["rev-parse", "HEAD^{tree}"]);
    for (head, built_base) in [(&job.head, base), (&merged, r.m1.as_str())] {
        let key = hgl_ai_proto::build::verdict_key("demo", 10, "macos", head, built_base, rev);
        r.b.verdict_put(
            &key,
            &format!(
                "{head} {built_base} pass {} {} r{rev} tree={tree}",
                job.id, run.host
            ),
        )
        .await
        .unwrap();
        pass(&restarted, [&one, &two]).await;
        assert_eq!(
            train::read(&restarted, "demo").await.unwrap().train.cars,
            original
        );
        r.b.verdict_del(&key).await.unwrap();
    }
    // With no remaining verdict for #10, #3 can move up to the last active build (#9).
    // Force both records stale so even a fast run needs the final heartbeats.
    for lane in [&mut one, &mut two] {
        lane.updated_at = "20000101T000000Z".into();
        r.b.builder_put(lane).await.unwrap();
    }
    pass(&restarted, [&one, &two]).await;
    let reordered = train::read(&restarted, "demo").await.unwrap().train.cars;
    assert_eq!(
        reordered.iter().map(|car| car.pr).collect::<Vec<_>>(),
        [7, 8, 9, 3, 10]
    );
    checkout.train_base.swap(0, 1);
    assert!(exec.prepare(&checkout).is_err());
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
}

/// Build each Ready head onto its own proposed main, then rebuild admitted cars
/// when the recipe changes. The second branch needs a file from the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn train_requests_gate_builds_for_candidates_and_cars() {
    use crate::builds::{VerdictState, verdict_state};
    use hgl_ai_build::store;
    use hgl_ai_proto::build::verdict_key;
    use serde_json::json;

    let Some(r) = GateRig::start_with_slots(3).await else {
        return;
    };
    let follower = commit_on(&r.seed, "follower", &r.m1, "h.txt", "h\n");
    let third = commit_on(&r.seed, "third", &r.m1, "third.txt", "third");
    let mut s = without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    let rules = s.gates.get_mut("demo").unwrap();
    rules.train = true;
    rules.verdicts = vec![r.name.into()];
    let node = |number: u64, head: &str, author: &str| {
        json!({
            "number": number, "headRefOid": head, "baseRefName": "main",
            "late": {"nodes": [{
                "author": {"login": author},
                "body": format!("[codex] Ready: demo#{number} at {head}"),
                "createdAt": format!("2026-11-29T00:00:0{}Z", number - 7)
            }]}
        })
    };
    let batch = json!({
        "data": {
            "rateLimit": {"remaining": 4900, "resetAt":"2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"pageInfo": {"hasNextPage": false}, "nodes": [
                node(7, &r.head, "octo"),
                node(8, &follower, "octo"),
                node(11, &third, "octo"),
                node(9, &follower, "foreign"),
                node(10, &follower, "octo")
            ]}}
        }
    });
    let pr = |number, head: &str, branch| {
        json!({
            "number": number, "state": "open", "merged": false, "merge_commit_sha": null,
            "mergeable": true, "mergeable_state": "clean",
            "head": {"sha": head, "ref": branch, "repo": {"full_name": s.full("demo")}},
            "base": {"ref": "main"}, "draft": false
        })
        .to_string()
    };
    let comments = fixture("comments-clean.json");
    let reviewed = |head: &str| comments.replace(HEAD, head).replace(&HEAD[..9], &head[..9]);
    let gh = FakeGh::default()
        .on(
            "pullRequest(number:",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on("api graphql", &batch.to_string())
        .on("pulls/7/files", "[]")
        .on("pulls/8/files", "[]")
        .on("pulls/11/files", "[]")
        .on("issues/11/labels?", "[]")
        .on("issues/11/events?", "[]")
        .on("pulls/11", &pr(11, &third, "third"))
        .on("issues/11/comments?", &reviewed(&third))
        .on("Accept: application/vnd.github.v3.diff", "")
        .on("pulls/7", &pr(7, &r.head, "feature"))
        .on("pulls/8", &pr(8, &follower, "follower"))
        // A dry run reads this PR three times. The live read-back sees a push
        // after its first two reads and must refuse to request the old head.
        .once("pulls/10", &pr(10, &follower, "follower"))
        .once("pulls/10", &pr(10, &follower, "follower"))
        .once("pulls/10", &pr(10, &follower, "follower"))
        .once("pulls/10", &pr(10, &follower, "follower"))
        .once("pulls/10", &pr(10, &follower, "follower"))
        .on("pulls/10", &pr(10, &r.m1, "follower"))
        .on(
            "git/ref/heads/main",
            &json!({"object": {"sha": r.m1}}).to_string(),
        )
        .on("issues/7/comments?", &reviewed(&r.head))
        .on("issues/8/comments?", &reviewed(&follower))
        .on("issues/10/comments?", &reviewed(&follower))
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
    let gh = auto_land_fixture(gh, &s.full("demo"), &r.m1);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let url = origin.to_str().unwrap();
    let builds = controller_builds();
    let bus = &r.b;
    let name = r.name;
    let read_verdict = |pr, head: &str, base: &str| {
        let head = head.to_owned();
        let base = base.to_owned();
        async move { verdict_state(Some(bus), None, "demo", pr, name, &head, &base).await }
    };
    let planned = train::step(&gh, &s, &r.b, "demo", url, true, Some(&builds))
        .await
        .unwrap()
        .lines;
    assert!(planned.iter().any(|line| line.contains(&format!(
        "would request a build of {} on {}",
        r.head, r.name
    ))));
    assert!(
        r.b.state_get(&crate::lock::epoch_key("demo"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(r.b.state_keys("gate.build.").await.unwrap().is_empty());
    assert!(planned.iter().any(|line| line == "#7: would enter train"));
    assert!(
        train::read(&r.b, "demo")
            .await
            .unwrap()
            .train
            .cars
            .is_empty()
    );
    assert!(
        hgl_ai_build::store::runs(&r.b, None, false, 1)
            .await
            .unwrap()
            .is_empty()
    );

    let advertised_builder = async || {
        r.b.builders()
            .await
            .unwrap()
            .into_iter()
            .find(|builder| builder.label == "lab1")
    };
    let capacity = |builder: &BuilderRecord| (builder.busy, builder.slots);
    let initial_capacity = advertised_builder().await.as_ref().map(capacity);
    let initial_recipe = r.rev().await;
    let lines = train::step(&gh, &s, &r.b, "demo", url, false, Some(&builds))
        .await
        .unwrap()
        .lines;
    assert_eq!(
        lines,
        [
            "#7: entered train",
            "#8: entered train",
            "#11: entered train"
        ]
    );
    let wait_for_passes = async |round: &str,
                                 recipe,
                                 advertised,
                                 expected_third_base: Option<&str>| {
        let expected = [(7, r.head.as_str()), (8, &follower), (11, &third)];
        let runs = wait_for_train_gate_runs(
            round,
            recipe,
            &expected,
            Duration::from_secs(60),
            || async {
                store::runs(&r.b, Some("demo"), false, 16)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|run| run.recipe_rev == Some(recipe))
                    .map(|run| TrainGateRun {
                        pr: run.issue.unwrap_or_default(),
                        head: run.head.unwrap_or_default(),
                        base: run.base,
                        recipe,
                    })
                    .collect()
            },
        )
        .await
        .unwrap_or_else(|error| {
            panic!("{error}\nlab1 busy/slots before scheduling: {advertised:?}")
        });
        let third_base = runs[2].base.clone().unwrap();
        assert_ne!(third_base, follower);
        if let Some(expected) = expected_third_base {
            assert_eq!(third_base, expected, "{round}: PR #11 changed base");
        }
        for (pr, head, base) in [
            (7, r.head.as_str(), r.m1.as_str()),
            (8, &follower, &r.head),
            (11, &third, third_base.as_str()),
        ] {
            let result = tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    match read_verdict(pr, head, base).await.unwrap() {
                        VerdictState::Pass(_) => return Ok(()),
                        VerdictState::Fail(v) => return Err(v),
                        _ => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                let key = verdict_key("demo", pr, r.name, head, base, recipe);
                let evidence = train_verdict_evidence(&r.b, pr, &key).await;
                panic!(
                    "{round} r{recipe}: no passing verdict for #{pr} at {head} on {base}: {result:?}\n\
                     lab1 busy/slots before scheduling: {advertised:?}\n{evidence}"
                );
            }
        }
        runs
    };
    let initial_runs = wait_for_passes("initial", initial_recipe, initial_capacity, None).await;
    let initial_third_base = initial_runs[2].base.clone().unwrap();
    assert_eq!(
        read_verdict(8, &follower, &r.m1).await.unwrap(),
        VerdictState::Missing(None)
    );

    // A verdict can arrive before the builder releases its slot, and the last
    // heartbeat may still advertise a full lane. The one rebuild pass needs
    // capacity for the front and both followers. Ignore the startup heartbeat
    // by waiting for an idle record that accounts for all three initial jobs.
    let rebuild_capacity = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(builder) = advertised_builder().await
                && builder.ready()
                && builder.busy == 0
                && builder
                    .queue
                    .is_some_and(|queue| queue.jobs as usize == initial_runs.len())
            {
                break Some(capacity(&builder));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("lab1 did not advertise idle capacity after the initial builds");
    let (_, updated_recipe) = store::recipe_put(&r.b, &format!("{GATE_RECIPE}# updated\n"), None)
        .await
        .unwrap();
    let lines = train::step(
        &gh,
        &s,
        &r.b,
        "demo",
        url,
        false,
        Some(&controller_builds()),
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: gate waiting", "#8: gate waiting"]);
    assert!(
        train::read(&r.b, "demo")
            .await
            .unwrap()
            .train
            .pending
            .is_none()
    );
    assert!(
        !gh.calls()
            .iter()
            .any(|c| c.contains("-X POST") || c.contains("pulls/9"))
    );
    wait_for_passes(
        "recipe update",
        updated_recipe,
        rebuild_capacity,
        Some(initial_third_base.as_str()),
    )
    .await;
    r.stop().await;
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrainGateRun {
    pr: u64,
    head: String,
    base: Option<String>,
    recipe: u64,
}

async fn wait_for_train_gate_runs<F, Fut>(
    round: &str,
    recipe: u64,
    expected: &[(u64, &str)],
    wait: Duration,
    mut read: F,
) -> Result<Vec<TrainGateRun>, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Vec<TrainGateRun>>,
{
    let mut observed = Vec::new();
    let result = tokio::time::timeout(wait, async {
        loop {
            observed = read()
                .await
                .into_iter()
                .filter(|run| run.recipe == recipe)
                .collect();
            for (pr, head) in expected {
                if observed
                    .iter()
                    .filter(|run| run.pr == *pr && run.head == *head)
                    .count()
                    > 1
                {
                    return Err(format!(
                        "{round} r{recipe}: duplicate gate run for #{pr} at {head}: {observed:?}"
                    ));
                }
            }
            if observed.len() == expected.len()
                && expected.iter().all(|(pr, head)| {
                    observed
                        .iter()
                        .any(|run| run.pr == *pr && run.head == *head)
                })
            {
                return Ok(expected
                    .iter()
                    .map(|(pr, head)| {
                        observed
                            .iter()
                            .find(|run| run.pr == *pr && run.head == *head)
                            .unwrap()
                            .clone()
                    })
                    .collect());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match result {
        Ok(result) => result,
        Err(_) => Err(format!(
            "{round} r{recipe}: missing or unexpected gate runs; expected {expected:?}, observed {observed:?}"
        )),
    }
}

#[tokio::test(start_paused = true)]
async fn train_gate_run_wait_accepts_delayed_and_rejects_missing_or_duplicate_records() {
    let run = |pr, head: &str| TrainGateRun {
        pr,
        head: head.into(),
        base: Some("base".into()),
        recipe: 1,
    };
    let first = run(7, "first");
    let second = run(8, "second");
    let expected = [(7, "first"), (8, "second")];
    let mut observations = std::collections::VecDeque::from([
        vec![first.clone()],
        vec![first.clone(), second.clone()],
    ]);
    let delayed =
        wait_for_train_gate_runs("delayed", 1, &expected, Duration::from_secs(60), || {
            std::future::ready(observations.pop_front().unwrap())
        })
        .await
        .unwrap();
    assert_eq!(delayed, [first.clone(), second.clone()]);

    let missing =
        wait_for_train_gate_runs("missing", 1, &expected, Duration::from_secs(60), || {
            std::future::ready(vec![first.clone()])
        })
        .await;
    assert!(missing.unwrap_err().contains("missing"));

    let duplicate_reads = std::cell::Cell::new(0);
    let duplicate =
        wait_for_train_gate_runs("check", 1, &expected, Duration::from_secs(60), || {
            duplicate_reads.set(duplicate_reads.get() + 1);
            std::future::ready(vec![first.clone(), second.clone(), second.clone()])
        })
        .await
        .unwrap_err();
    assert_eq!(duplicate_reads.get(), 1);
    assert!(
        duplicate.contains("duplicate gate run for #8"),
        "{duplicate}"
    );
}

async fn train_verdict_evidence(bus: &Bus, pr: u64, key: &str) -> String {
    // Include retained deliveries and runs from both recipe revisions. The job
    // ID ties a delivery to its run, including when no verdict was written.
    let requests = bus
        .read_page(&[builder_inbox("lab1").unwrap()], 1, 32)
        .await
        .map(|(notes, _)| {
            notes
                .into_iter()
                .filter(|item| item.note.kind == Kind::Build)
                .filter_map(|item| {
                    let job: BuildJob = serde_json::from_str(&item.note.body).ok()?;
                    (job.issue == pr).then_some((item.seq, job.id, job.head, job.base))
                })
                .collect::<Vec<_>>()
        });
    let runs = hgl_ai_build::store::runs(bus, Some("demo"), false, 16)
        .await
        .map(|runs| {
            runs.into_iter()
                .filter(|run| run.issue == Some(pr))
                .map(|run| {
                    (
                        run.id,
                        run.recipe_rev,
                        run.status,
                        run.head,
                        run.base,
                        run.base_sha,
                        run.tree,
                        run.reason,
                    )
                })
                .collect::<Vec<_>>()
        });
    let verdict = bus.verdict_get(key).await.map(|v| v.map(|v| v.value));
    let keys = bus
        .verdict_keys(&hgl_ai_proto::build::verdict_prefix("demo", pr))
        .await;
    format!(
        "requests (seq, id, head, base): {requests:?}\n\
         runs (id, recipe, status, head, base, resolved base, tree, reason): {runs:?}\n\
         expected {key}: {verdict:?}; retained verdict keys: {keys:?}"
    )
}

struct AllowMerge;

/// #920 (was review finding 2 on #869): a train step of a repository on a second GitHub
/// profile or on Forgejo is no longer refused for being off the default GitHub: its first
/// read goes to that repository's provider (unscripted here, so the step stops there with
/// that provider's error), and nothing goes to the default GitHub or is recorded.
#[tokio::test]
async fn a_train_step_reaches_each_repositorys_provider() {
    use crate::forge::http::scripted::Scripted;
    use crate::testutil::{FORGEJO_API, PROFILE_API, PROFILE_TOKEN};
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let head = "a".repeat(40);
    let ahead = "b".repeat(40);
    let car = train::Car {
        pr: 7,
        own: head.clone(),
        ready_at: "20261129T000000Z".into(),
        head: head.clone(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    };
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(car);
    let steps = async |gh: &FakeGh, s: &crate::Settings, snap: &mut train::Snapshot| {
        let mut results = vec![
            train::sendback(gh, s, &b, "alpha", &lock, snap, 0, &ahead, &AllowMerge).await,
            train::leave_failed(gh, s, &b, "alpha", &lock, snap, 0, &AllowMerge).await,
        ];
        results.push(
            train::merge_car(
                gh,
                s,
                &b,
                "alpha",
                &lock,
                snap,
                0,
                &ahead,
                "unused",
                false,
                &AllowMerge,
            )
            .await
            .map(|_| ()),
        );
        results
    };
    let reached = |results: Vec<Result<(), Error>>| {
        for r in results {
            assert!(
                r.is_err(),
                "unscripted, so the step stops at its first read"
            );
            assert!(!matches!(r, Err(Error::Unsupported(_))), "{r:?}");
        }
    };

    let dir = tempfile::tempdir().unwrap();
    let mut s = settings();
    crate::testutil::on_second_github_profile(&mut s, "alpha", dir.path());
    let gh = FakeGh::default();
    reached(steps(&gh, &s, &mut snap).await);
    let calls = gh.recorded_tokens();
    assert!(calls.len() >= 3, "{calls:?}");
    for (call, token) in &calls {
        assert!(call.contains(PROFILE_API), "{call}");
        assert_eq!(token.as_deref(), Some(PROFILE_TOKEN), "{call}");
    }
    assert!(snap.train.pending.is_none(), "nothing was recorded");

    let mut s = settings();
    crate::testutil::on_forgejo(&mut s, "alpha", dir.path());
    let gh = FakeGh::default();
    let forgejo = std::sync::Arc::new(Scripted::new(FORGEJO_API));
    let results = crate::forge::test_transport::CURRENT
        .scope(forgejo.clone(), steps(&gh, &s, &mut snap))
        .await;
    reached(results);
    let owner = s.owner_for("alpha").to_owned();
    let asked = forgejo.calls();
    assert!(asked.len() >= 3, "{asked:?}");
    assert!(
        asked
            .iter()
            .all(|u| u.starts_with(&format!("repos/{owner}/alpha/"))),
        "{asked:?}"
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    assert!(snap.train.pending.is_none(), "nothing was recorded");
    lock.release().await;
}

#[tokio::test]
async fn sendback_refuses_a_retargeted_predecessor_before_recording_or_posting() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let main = "a".repeat(40);
    let ahead = "b".repeat(40);
    let branch = "codex/980-format-patterns";
    let pr = fixture("pr-open.json");
    let preceding = pr
        .replace(HEAD, &ahead)
        .replace("\"number\": 7", "\"number\": 8");
    let moved = preceding.replace("\"ref\": \"main\"", "\"ref\": \"other\"");
    assert_ne!(moved, preceding);
    let gh = FakeGh::default()
        .once("pulls/8", &preceding)
        .on("pulls/8", &moved)
        .on("pulls/7", &pr)
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":main}}).to_string(),
        )
        .on("issues/7/comments?", "[]");
    let lock = LandLock::acquire(&b, "alpha", "test sendback", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    for (pr, head) in [(8, ahead.as_str()), (7, HEAD)] {
        snapshot.train.cars.push(train::Car {
            pr,
            own: head.into(),
            head: head.into(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    let author = Seat::new("w1").unwrap();
    let mut note = Note::new(
        s.coord_seat.clone(),
        author.clone(),
        Kind::Sendback,
        format!(
            "[{}] Sent back: alpha#7 at {HEAD} merge {ahead}",
            s.coord_seat
        ),
    );
    note.repo = Some("alpha".into());
    note.issue = 980;
    note.head = Some(HEAD.into());
    note.branch = Some(branch.into());
    snapshot.train.pending = Some(train::Pending {
        op: train::Operation::Sendback,
        pr: 7,
        from: HEAD.into(),
        to: ahead.clone(),
        notes: vec![note],
        result: Some(main),
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let error = train::sendback(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snapshot,
        1,
        &ahead,
        &AllowMerge,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "train heads changed after gate");
    assert!(snapshot.train.pending.is_some());
    assert!(gh.calls().iter().all(|call| !call.contains("-X POST")));
    assert!(
        b.history(
            hgl_ai_proto::STREAM_ROUTING,
            "hgl.routing.event.alpha.7",
            chrono::DateTime::UNIX_EPOCH,
            10
        )
        .await
        .unwrap()
        .is_empty()
    );
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snapshot, "unused")
        .await
        .unwrap();
    assert!(snapshot.train.pending.is_none());
    assert!(b.read_page(&[author], 1, 20).await.unwrap().0.is_empty());
    lock.release().await;
}
impl train::Inspect for AllowMerge {
    async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
        Ok(train::CarGate::Ready)
    }
}

struct WaitFront;
impl train::Inspect for WaitFront {
    async fn inspect(&self, car: &train::Car, _: &str) -> crate::Result<train::CarGate> {
        Ok(if car.pr == 1 {
            train::CarGate::Wait
        } else {
            train::CarGate::Ready
        })
    }
}

/// A second reader cannot overwrite a decision made from the same revision, even if it
/// later obtains the lock. A crashed writer's recorded intent remains visible on restart.
#[tokio::test]
async fn train_state_survives_restart_and_rejects_stale_writers() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    let lock = LandLock::acquire(&a, "alpha", "one", Duration::ZERO)
        .await
        .unwrap();
    let mut first = train::read(&a, "alpha").await.unwrap();
    let mut stale = train::read(&b, "alpha").await.unwrap();
    first.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: "a".repeat(40),
        to: "b".repeat(40),
        notes: vec![],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&a, "alpha", &lock, &mut first).await.unwrap();
    assert!(matches!(
        LandLock::acquire(&b, "alpha", "two", Duration::ZERO).await,
        Err(Error::Locked(_))
    ));
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "two", Duration::ZERO)
        .await
        .unwrap();
    assert!(train::write(&b, "alpha", &lock, &mut stale).await.is_err());
    let resumed = train::read(&b, "alpha").await.unwrap();
    assert_eq!(resumed.train.pending, first.train.pending);
    lock.release().await;
}

#[tokio::test]
async fn recorded_merge_survives_lag_and_settles_without_rebuilding_followers() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let from = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "merge", &ahead]);
    let result = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    git(&["reset", "--hard", "-q", &from]);
    let url = dir.path().to_str().unwrap();
    let b = bus(&h).await;
    let s = settings();
    let pr = |head: &str| {
        serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let commit =
        serde_json::json!({"tree":{"sha":tree},"parents":[{"sha":from},{"sha":ahead}]}).to_string();
    let gh = FakeGh::default()
        .on("pulls/7", &pr(&from))
        .on("git/commits/", &commit);
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for n in [7, 8] {
        snap.train.cars.push(train::Car {
            pr: n,
            own: from.clone(),
            ready_at: "20261129T000000Z".into(),
            head: from.clone(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: from.clone(),
        to: ahead.clone(),
        notes: vec![],
        result: Some(result.clone()),
        tree: Some(tree.clone()),
        at: Some(hgl_ai_proto::utc_now_stamp()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert_eq!(
        snap.train.pending.as_ref().unwrap().result.as_deref(),
        Some(result.as_str())
    );
    git(&["update-ref", "refs/heads/car", &result]);
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].head, result);
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &AllowMerge,
        &[],
        url,
        false,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: waiting for PR head read-back"]);
    assert_eq!(snap.train.cars.len(), 2);
    assert!(!snap.train.cars[1].rebuild);
    // Without a recorded result, an unexpected remote head is retired.
    snap.train.cars[0].head = from.clone();
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: from.clone(),
        to: ahead,
        notes: vec![],
        result: None,
        tree: Some("d".repeat(40)),
        at: Some("2000-01-01T00:00:00Z".into()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert_eq!(
        snap.train.pending.as_ref().unwrap().op,
        train::Operation::Moved
    );
    // An expired intent with an unchanged branch is cancelled.
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: from.clone(),
        to: "b".repeat(40),
        notes: vec![],
        result: None,
        tree: Some("d".repeat(40)),
        at: Some("2000-01-01T00:00:00Z".into()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    git(&["update-ref", "refs/heads/car", &from]);
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert!(snap.train.pending.is_none());
    // A remote commit outside the predicted merge atomically replaces the
    // merge intent with a departure, which survives a restart.
    git(&["update-ref", "refs/heads/car", &result]);
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: from.clone(),
        to: "b".repeat(40),
        notes: vec![],
        result: Some(result.clone()),
        tree: Some("d".repeat(40)),
        at: Some(hgl_ai_proto::utc_now_stamp()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert_eq!(snap.train.cars[0].head, from);
    assert_eq!(
        snap.train.pending.as_ref().unwrap().op,
        train::Operation::Moved
    );
    lock.release().await;
    assert!(
        train::drop_car(&gh, &s, &b, "alpha", 7, url, false)
            .await
            .is_err()
    );
    let snap = train::read(&b, "alpha").await.unwrap();
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars.len(), 1);
    assert!(snap.train.cars[0].rebuild);
}

#[tokio::test]
async fn refused_merge_response_is_durable_and_cancels_immediately() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let output = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    let b = bus(&h).await;
    let s = settings();
    let pr = serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":own,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string();
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let gh = FakeGh::default()
        .on("git/refs --input", "{}")
        .on("-X POST", "")
        .on("git-push-if", "")
        .on(
            "git/ref/heads/car",
            &serde_json::json!({"object":{"sha":own}}).to_string(),
        )
        .on("pulls/7", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        ready_at: "20261129T000000Z".into(),
        head: own,
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::merge_car(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        dir.path().to_str().unwrap(),
        false,
        &AllowMerge,
    )
    .await
    .unwrap();
    assert!(snap.train.pending.as_ref().unwrap().refused);
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    train::resume(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        dir.path().to_str().unwrap(),
    )
    .await
    .unwrap();
    assert!(snap.train.pending.is_none());
    lock.release().await;
}

#[tokio::test]
async fn a_car_branch_that_moved_before_the_merge_is_not_merged_into() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let output = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    let b = bus(&h).await;
    let s = settings();
    let pr = serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":own,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string();
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let gh = FakeGh::default()
        .on("-X POST", "")
        .on("git-push-if", "")
        .on(
            "git/ref/heads/car",
            &serde_json::json!({"object":{"sha":ahead}}).to_string(),
        )
        .on("pulls/7", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        ready_at: "20261129T000000Z".into(),
        head: own,
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let e = train::merge_car(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        dir.path().to_str().unwrap(),
        false,
        &AllowMerge,
    )
    .await
    .unwrap_err();
    assert!(
        e.to_string().contains("train heads changed before merge"),
        "{e}"
    );
    assert!(
        gh.calls().iter().all(|c| !c.contains("-X POST")),
        "no merge was sent: {:?}",
        gh.calls()
    );
    lock.release().await;
}

#[tokio::test]
async fn stale_review_intent_is_cancelled_after_restart() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let moved = "b".repeat(40);
    let gh = FakeGh::default().on("pulls/7", &serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":moved,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string());
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: head.clone(),
        ready_at: "20261129T000000Z".into(),
        head: head.clone(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Review,
        pr: 7,
        from: head.clone(),
        to: head,
        notes: vec![],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    assert!(
        train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, "unused")
            .await
            .unwrap()
    );
    assert!(
        train::read(&b, "alpha")
            .await
            .unwrap()
            .train
            .pending
            .is_none()
    );
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    lock.release().await;
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            7,
            "unused",
            false
        )
        .await
        .unwrap()
    );
}

#[tokio::test]
async fn dropping_a_car_marks_only_following_cars_and_refuses_pending() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snapshot.train.cars.push(train::Car {
            pr,
            own: "a".repeat(40),
            head: "b".repeat(40),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    snapshot.train.pending = Some(train::Pending {
        op: train::Operation::Reset,
        pr: 2,
        from: "b".repeat(40),
        to: "a".repeat(40),
        notes: vec![],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            2,
            "unused",
            false
        )
        .await
        .is_err()
    );
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    snapshot.train.pending = None;
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    lock.release().await;
    // A dry run reads under the same repository lock.
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            2,
            "unused",
            true
        )
        .await
        .unwrap()
    );
    b.state_update("landing.alpha.1", "unreadable", 0)
        .await
        .unwrap();
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            1,
            "unused",
            false
        )
        .await
        .is_err()
    );
    b.state_del("landing.alpha.1").await.unwrap();
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            2,
            "unused",
            true
        )
        .await
        .unwrap()
    );
    assert_eq!(train::read(&b, "alpha").await.unwrap().train.cars.len(), 3);
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            2,
            "unused",
            false
        )
        .await
        .unwrap()
    );
    let saved = train::read(&b, "alpha").await.unwrap().train;
    assert_eq!(
        saved
            .cars
            .iter()
            .map(|c| (c.pr, c.rebuild))
            .collect::<Vec<_>>(),
        [(1, false), (3, true)]
    );
    assert_eq!(saved.left[0].pr, 2);
    assert!(
        train::drop_car(
            &FakeGh::default(),
            &settings(),
            &b,
            "alpha",
            1,
            "unused",
            false
        )
        .await
        .unwrap()
    );
    let after = train::read(&b, "alpha").await.unwrap().train;
    assert_eq!(after.cars.iter().map(|c| c.pr).collect::<Vec<_>>(), [3]);
    assert!(after.cars[0].rebuild);
}

/// Stop after the reset push but before read-back; the next invocation completes the
/// durable intent without a second push.
#[tokio::test]
async fn rebuild_reset_resumes_after_push() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "train", &ahead]);
    let head = git(&["rev-parse", "HEAD"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);
    let b = bus(&h).await;
    let s = settings();
    let pr = |sha: &str| {
        serde_json::json!({"number": 7, "state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean", "head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}}, "base":{"ref":"main"}, "draft":false}).to_string()
    };
    let before = FakeGh::default().on("pulls/7", &pr(&head));
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: head.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: Some(ahead.clone()),
        merge: Some(train::MergeKind::Tool),
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: true,
        unproven: false,
        tool_merges: vec![train::ToolMerge {
            from: own.clone(),
            ahead,
            head,
        }],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::rebuild_reset(&before, &s, &b, "alpha", &lock, &mut snap, 0, url)
        .await
        .unwrap();
    assert!(snap.train.pending.is_some());
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let after = FakeGh::default().on("pulls/7", &pr(&own));
    assert!(
        train::resume(&after, &s, &b, "alpha", &lock, &mut snap, url)
            .await
            .unwrap()
    );
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].head, own);
    assert!(!snap.train.cars[0].rebuild);
    lock.release().await;
}

#[tokio::test]
async fn split_pr_sendback_saves_the_registered_task_and_head_branch() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let branch = "codex/q231-automate-the-landing-train-in-gh-land";
    let ahead = "b".repeat(40);
    register_pr_author(&b, "alpha").await;
    let mut tree = b.trees().await.unwrap().pop().unwrap();
    b.tree_del(&tree.key()).await.unwrap();
    tree.task.issue = 238;
    tree.branch = Some("codex/q238-title-derived".into());
    b.tree_put(&tree).await.unwrap();
    let task_key = tree.key();
    tree.task.issue = 231;
    tree.seat = Seat::new("w2").unwrap();
    tree.branch = Some(branch.into());
    tree.handoff_seq = Some(100);
    b.tree_put(&tree).await.unwrap();

    let pr = fixture("pr-open.json")
        .replace("\"number\": 7", "\"number\": 238")
        .replace("codex/980-format-patterns", branch);
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let gh = FakeGh::default()
        .on("pulls/238", &pr)
        .on("git/ref/heads/main", &main)
        .on("-X POST", "{}")
        .once("issues/238/comments?", "[]")
        .once("issues/238/comments?", "[]")
        .push_fail_once("issues/238/comments?", "gh: Server Error (HTTP 502)");
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 238,
        own: HEAD.into(),
        head: HEAD.into(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let sensitive = format!("codex/ghp_{}", "a".repeat(36));
    let unsafe_gh = FakeGh::default()
        .on("pulls/238", &pr.replace(branch, &sensitive))
        .on("git/ref/heads/main", &main);
    let err = train::sendback(
        &unsafe_gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        &AllowMerge,
    )
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "PR head branch contains sensitive text");
    assert!(snap.train.pending.is_none());

    for changed in [
        pr.replace(HEAD, &"c".repeat(40)),
        pr.replace(branch, "codex/renamed"),
    ] {
        let changed_gh = FakeGh::default()
            .once("pulls/238", &pr)
            .once("pulls/238", &pr)
            .on("pulls/238", &changed)
            .on("git/ref/heads/main", &main)
            .on("issues/238/comments?", "[]");
        let err = train::sendback(
            &changed_gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snap,
            0,
            &ahead,
            &AllowMerge,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "train heads changed after gate");
        assert_eq!(posts(&changed_gh, "issues/238/comments"), 0);
        assert!(
            train::resume(&changed_gh, &s, &b, "alpha", &lock, &mut snap, "unused")
                .await
                .unwrap()
        );
        assert!(snap.train.pending.is_none());
    }

    let err = train::sendback(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        &AllowMerge,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("HTTP 502"), "{err}");
    assert_eq!(posts(&gh, "issues/238/comments"), 1);
    lock.release().await;

    // Restart after the comment, with the task tree no longer available.
    let b = bus(&h).await;
    b.tree_del(&task_key).await.unwrap();
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let notes = &snap.train.pending.as_ref().unwrap().notes;
    assert_eq!(notes.len(), 1);
    let saved = notes[0].clone();
    assert_eq!(saved.recipient.as_str(), "w1");
    assert_eq!(saved.issue, 238);
    assert_eq!(saved.branch.as_deref(), Some(branch));
    assert_eq!(saved.head.as_deref(), Some(HEAD));
    let trusted =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":saved.body}]).to_string();
    let gh = FakeGh::default()
        .on("pulls/238", &pr)
        .on("git/ref/heads/main", &main)
        .on("issues/238/comments?", &trusted);
    b.state_put("test.fault.train-sendback-after-note", "on")
        .await
        .unwrap();
    assert!(
        train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, "unused")
            .await
            .is_err()
    );
    assert!(snap.train.pending.is_some());
    b.state_del("test.fault.train-sendback-after-note")
        .await
        .unwrap();
    lock.release().await;

    // The author already has the request. Recover it even when the branch,
    // main and the comment window have moved.
    let lock = LandLock::acquire(&b, "alpha", "recover delivery", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let moved = FakeGh::default()
        .on("pulls/238", &pr.replace(HEAD, &"c".repeat(40)))
        .on("git/ref/heads/main", &main.replace(&ahead, &"d".repeat(40)))
        .on("issues/238/comments?", "[]");
    assert!(
        train::resume(&moved, &s, &b, "alpha", &lock, &mut snap, "unused")
            .await
            .unwrap()
    );
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].asked.as_deref(), Some(ahead.as_str()));
    assert_eq!(
        snap.train.cars[0].waiting_on.as_ref(),
        Some(&saved.recipient)
    );
    assert!(!snap.train.cars[0].delegated);
    assert!(moved.calls().is_empty());
    assert_eq!(posts(&gh, "issues/238/comments"), 0);
    let (received, _) = b
        .read_page(&[saved.recipient.clone(), tree.seat], 1, 100)
        .await
        .unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].note, saved);
    lock.release().await;
}

#[tokio::test]
async fn sendback_ignores_foreign_copy_and_resumes_with_same_note() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let ahead = "b".repeat(40);
    let first = format!(
        "[{}] Sent back: alpha#7 at {} merge {}",
        s.controller_runtime, head, ahead
    );
    let body = format!(
        "{first}\n\nMerge {ahead} into the branch at {head} and resolve conflicts only; send Ready at the resulting head.\n"
    );
    let mut note = Note::new(
        s.controller.clone(),
        Seat::new("w1").unwrap(),
        Kind::Sendback,
        body.clone(),
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(head.clone());
    let pr = serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let comments = serde_json::json!([{"user":{"login":"stranger"},"body":body}]).to_string();
    let own_comment =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":body}]).to_string();
    let gh = FakeGh::default()
        .on("-X POST", "{}")
        .once("issues/7/comments?", &comments)
        .on("issues/7/comments?", &own_comment)
        .on("pulls/7", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: head.clone(),
        head: head.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Sendback,
        pr: 7,
        from: head.clone(),
        to: ahead.clone(),
        notes: vec![note.clone()],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::sendback(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        &AllowMerge,
    )
    .await
    .unwrap();
    assert_eq!(
        gh.calls().iter().filter(|c| c.contains("-X POST")).count(),
        1
    );
    assert_eq!(snap.train.cars[0].asked.as_deref(), Some(ahead.as_str()));
    // Model a crash after the note was sent: the same stored envelope is resent and
    // the existing authenticated comment prevents a second GitHub comment.
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Sendback,
        pr: 7,
        from: head,
        to: ahead.clone(),
        notes: vec![note],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let trusted = serde_json::json!([{"user":{"login":s.note_authors[0]},"body":body}]).to_string();
    let gh = FakeGh::default()
        .on("issues/7/comments?", &trusted)
        .on("pulls/7", &pr)
        .on("git/ref/heads/main", &main);
    train::sendback(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        &AllowMerge,
    )
    .await
    .unwrap();
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    let (received, _) = b
        .read_page(&[Seat::new("w1").unwrap()], 1, 100)
        .await
        .unwrap();
    assert_eq!(
        received
            .iter()
            .filter(|n| n.note.kind == Kind::Sendback)
            .count(),
        1
    );
    lock.release().await;
}

#[tokio::test]
async fn merge_recovery_proves_tree_parents_and_recorded_response() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "train", &ahead]);
    let merged = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);
    let b = bus(&h).await;
    let s = settings();
    let pr = |sha: &str| {
        serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let before = FakeGh::default()
        .on(
            "-X POST",
            &serde_json::json!({"sha":merged,"parents":[{"sha":own},{"sha":ahead}]}).to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/car",
            &serde_json::json!({"object":{"sha":own}}).to_string(),
        )
        .on("pulls/7", &pr(&own))
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: own.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::merge_car(
        &before,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        url,
        false,
        &AllowMerge,
    )
    .await
    .unwrap();
    assert_eq!(
        snap.train.pending.as_ref().unwrap().result.as_deref(),
        Some(merged.as_str())
    );
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let commit =
        serde_json::json!({"tree":{"sha":tree},"parents":[{"sha":own},{"sha":ahead}]}).to_string();
    let moved_main = serde_json::json!({"object":{"sha":"c".repeat(40)}}).to_string();
    // The branch the merge was made on is still there: recovery removes it, as its own.
    let after = FakeGh::default()
        .on("git-delete-if", "")
        .on(
            "git/ref/heads/hgl-merge/",
            &serde_json::json!({"object":{"sha":own}}).to_string(),
        )
        .on("git/commits/", &commit)
        .on("pulls/7", &pr(&merged))
        .on("git/ref/heads/main", &moved_main);
    let valid_pending = snap.train.pending.clone();
    snap.train.pending.as_mut().unwrap().tree = Some("e".repeat(40));
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    assert!(
        train::resume(&after, &s, &b, "alpha", &lock, &mut snap, url)
            .await
            .unwrap()
    );
    assert_eq!(
        snap.train.pending.as_ref().unwrap().op,
        train::Operation::Moved
    );
    snap.train.pending = valid_pending;
    snap.train.cars[0].merge = Some(train::MergeKind::Author);
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    assert!(
        train::resume(&after, &s, &b, "alpha", &lock, &mut snap, url)
            .await
            .unwrap()
    );
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].head, merged);
    assert_eq!(snap.train.cars[0].merge, Some(train::MergeKind::Author));
    assert_eq!(snap.train.cars[0].tool_merges.len(), 1);
    assert!(
        after
            .calls()
            .iter()
            .any(|c| c.starts_with("git-delete-if hgl-merge/") && c.ends_with(&own)),
        "the settled merge's temporary branch is removed by recovery: {:?}",
        after.calls()
    );
    assert!(!after.calls().iter().any(|c| c.contains("-X POST")));
    lock.release().await;
}

#[tokio::test]
async fn unproven_merge_is_never_reset_or_propagated() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "train", &ahead]);
    let merged = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);
    let b = bus(&h).await;
    let s = settings();
    let pr = |sha: &str| {
        serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main = serde_json::json!({"object":{"sha":ahead}}).to_string();
    let before = FakeGh::default()
        .on(
            "-X POST",
            &serde_json::json!({"sha":merged,"parents":[{"sha":own},{"sha":ahead}]}).to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/car",
            &serde_json::json!({"object":{"sha":own}}).to_string(),
        )
        .on("pulls/7", &pr(&own))
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: own.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::merge_car(
        &before,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        0,
        &ahead,
        url,
        false,
        &AllowMerge,
    )
    .await
    .unwrap();
    // Model the crash after GitHub created the merge but before its SHA was recorded.
    snap.train.pending.as_mut().unwrap().result = None;
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let commit =
        serde_json::json!({"tree":{"sha":tree},"parents":[{"sha":own},{"sha":ahead}]}).to_string();
    let moved_main = serde_json::json!({"object":{"sha":"c".repeat(40)}}).to_string();
    let after = FakeGh::default()
        .on("git/commits/", &commit)
        .on("pulls/7", &pr(&merged))
        .on("git/ref/heads/main", &moved_main);
    assert!(
        train::resume(&after, &s, &b, "alpha", &lock, &mut snap, url)
            .await
            .unwrap()
    );
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].head, merged);
    assert!(snap.train.cars[0].unproven);
    assert_eq!(snap.train.cars[0].merge, Some(train::MergeKind::Tool));
    assert!(snap.train.cars[0].tool_merges.is_empty());
    snap.train.cars[0].rebuild = true;
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    assert!(
        train::rebuild_reset(&after, &s, &b, "alpha", &lock, &mut snap, 0, url)
            .await
            .is_err()
    );
    assert!(snap.train.cars[0].rebuild);
    assert_eq!(snap.train.cars[0].head, merged);
    let remote_head = Command::new("git")
        .args(["--git-dir", url, "rev-parse", "refs/heads/car"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(remote_head.stdout).unwrap().trim(),
        merged
    );
    lock.release().await;
}

#[tokio::test]
async fn admission_appends_and_refuses_intervening_push() {
    use crate::{bot::NoteState, candidates::Candidate};
    struct Yes;
    impl train::Admission for Yes {
        async fn approved(&self, _: &Candidate, _: &str) -> crate::Result<bool> {
            Ok(true)
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let candidate = |number| Candidate {
        repo: "alpha".into(),
        number,
        head: head.clone(),
        note: NoteState::Ready,
        ready_at: chrono::DateTime::parse_from_rfc3339("2026-11-29T00:00:00Z")
            .unwrap()
            .into(),
        url: String::new(),
    };
    let pr = |number, sha: &str| {
        serde_json::json!({"number":number,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main = serde_json::json!({"object":{"sha":"b".repeat(40)}}).to_string();
    let fork = serde_json::json!({"number":3,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car","repo":{"full_name":"foreign/alpha"}},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = FakeGh::default()
        .on("pulls/3", &fork)
        .on("pulls/1", &pr(1, &head))
        .once("pulls/2", &pr(2, &head))
        .on("pulls/2", &pr(2, &"c".repeat(40)))
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let added = train::admit(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &[candidate(1), candidate(2), candidate(3)],
        &Yes,
        false,
    )
    .await
    .unwrap();
    assert_eq!(added, [1]);
    assert_eq!(
        snap.train.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [1]
    );
    let gh = FakeGh::default()
        .on("pulls/1", &pr(1, &head))
        .on("pulls/2", &pr(2, &head))
        .on("git/ref/heads/main", &main);
    let added = train::admit(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &[candidate(2), candidate(1)],
        &Yes,
        false,
    )
    .await
    .unwrap();
    assert_eq!(added, [2]);
    assert_eq!(
        snap.train.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [1, 2]
    );
    lock.release().await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn preferred_order_set_repairs_malformed_state() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let gh = FakeGh::default();
    let s = settings();
    b.state_put("train.order.alpha", "bad data").await.unwrap();
    assert!(
        train::edit_order(&gh, &s, &b, "alpha", train::OrderEdit::Remove(7))
            .await
            .is_err()
    );
    assert!(
        train::edit_order(&gh, &s, &b, "alpha", train::OrderEdit::Set(vec![1, 1]))
            .await
            .is_err()
    );
    assert_eq!(
        b.state_get("train.order.alpha")
            .await
            .unwrap()
            .unwrap()
            .value,
        "bad data"
    );
    assert_eq!(
        train::edit_order(&gh, &s, &b, "alpha", train::OrderEdit::Set(vec![7, 3]))
            .await
            .unwrap(),
        [7, 3]
    );
    assert_eq!(train::preferred_order(&b, "alpha").await.unwrap(), [7, 3]);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn auto_land_blocks_registered_task_risk_on_custom_branch() {
    use serde_json::json;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    register_pr_author(&b, "alpha").await;
    let mut tree = b
        .trees()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.task.repo == "alpha")
        .unwrap();
    tree.branch = Some("custom-work".into());
    b.tree_put(&tree).await.unwrap();
    let head = "a".repeat(40);
    let main = "b".repeat(40);
    let pr = json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"custom-work","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = auto_land_fixture(
        FakeGh::default()
            .on(
                "issues/980/labels?per_page=100",
                r#"[{"name":"risk-high"}]"#,
            )
            .on("pulls/7", &pr),
        &s.full("alpha"),
        &main,
    );
    assert_eq!(
        crate::tier::auto_land_block(&gh, &s, "alpha", 7, &head, Some(&b), None)
            .await
            .unwrap()
            .as_deref(),
        Some("risk-high")
    );
    assert_eq!(
        crate::tier::auto_land_block(&gh, &s, "alpha", 7, &head, None, None)
            .await
            .unwrap(),
        None
    );
    let missing = auto_land_fixture(
        FakeGh::default()
            .fail("issues/980", "gh: Not Found (HTTP 404)")
            .on("pulls/7", &pr),
        &s.full("alpha"),
        &main,
    );
    assert!(
        crate::tier::auto_land_block(&missing, &s, "alpha", 7, &head, Some(&b), None)
            .await
            .is_err()
    );
    tree.branch = Some("codex/123-example".into());
    b.tree_put(&tree).await.unwrap();
    let pr_branch = pr.replace("custom-work", "codex/123-example");
    let gh = auto_land_fixture(FakeGh::default()
        .on("issues/123/labels?per_page=100", r#"[{"name":"risk-high"}]"#)
        .on("issues/123", &json!({"number":123,"labels":[],"repository_url":format!("https://api.github.com/repos/{}", s.full("alpha"))}).to_string())
        .on("pulls/7", &pr_branch), &s.full("alpha"), &main);
    assert_eq!(
        crate::tier::auto_land_block(&gh, &s, "alpha", 7, &head, Some(&b), None)
            .await
            .unwrap()
            .as_deref(),
        Some("risk-high")
    );
    let gh = auto_land_fixture(
        FakeGh::default()
            .on("issues/980/labels?per_page=100", r#"[{"name":"risk-high"}]"#)
            .on("issues/123/labels?per_page=100", "[]")
            .on("issues/123/events?per_page=100", "[]")
            .on("issues/123", &json!({"number":123,"labels":[],"repository_url":format!("https://api.github.com/repos/{}", s.full("alpha"))}).to_string())
            .on("pulls/7", &pr_branch),
        &s.full("alpha"),
        &main,
    );
    assert_eq!(
        crate::tier::auto_land_block(&gh, &s, "alpha", 7, &head, Some(&b), None)
            .await
            .unwrap()
            .as_deref(),
        Some("risk-high")
    );
    tree.branch = Some("custom-work".into());
    b.tree_put(&tree).await.unwrap();
    let gh = auto_land_fixture(
        FakeGh::default()
            .on("issues/123/labels?per_page=100", r#"[{"name":"risk-high"}]"#)
            .on("issues/123", &json!({"number":123,"labels":[],"repository_url":format!("https://api.github.com/repos/{}", s.full("alpha"))}).to_string())
            .on("pulls/7", &pr),
        &s.full("alpha"),
        &main,
    );
    assert_eq!(
        crate::tier::auto_land_block(&gh, &s, "alpha", 7, &head, Some(&b), Some(123))
            .await
            .unwrap()
            .as_deref(),
        Some("risk-high")
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn excluded_proven_car_resets_before_departure_and_recovers() {
    struct Excluded;
    impl train::Inspect for Excluded {
        async fn auto_land_block(&self, _: &train::Car) -> crate::Result<Option<String>> {
            Ok(Some("hold".into()))
        }
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            panic!("excluded car reached gate")
        }
    }
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    git(&["commit", "-qm", "base", "--allow-empty"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "train", &ahead]);
    let built = git(&["rev-parse", "HEAD"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.gates.entry("alpha".into()).or_default().train = true;
    let pr = |sha: &str| {
        serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let before = FakeGh::default().on("pulls/7", &pr(&built));
    let lock = LandLock::acquire(&b, "alpha", "exclude built car", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    snapshot.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: built.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: Some(ahead.clone()),
        merge: Some(train::MergeKind::Tool),
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![train::ToolMerge {
            from: own.clone(),
            ahead: ahead.clone(),
            head: built.clone(),
        }],
    });
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let plan = auto_land_fixture(
        FakeGh::default()
            .on("issues/7/labels?per_page=100", r#"[{"name":"hold"}]"#)
            .on("pulls/7", &pr(&built))
            .on(
                "git/ref/heads/main",
                &serde_json::json!({"object":{"sha":ahead}}).to_string(),
            )
            .on(
                "api graphql",
                r#"{"data":{"rateLimit":{"remaining":4900},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}"#,
            ),
        &s.full("alpha"),
        &ahead,
    );
    assert_eq!(
        train::step(&plan, &s, &b, "alpha", url, true, None)
            .await
            .unwrap()
            .lines,
        ["#7: would restore excluded car"]
    );
    let pass = train::step_existing(
        &before,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snapshot,
        &Excluded,
        &[],
        url,
        false,
    )
    .await
    .unwrap();
    assert_eq!(pass.lines, ["#7: restoring excluded car"]);
    assert_eq!(
        snapshot.train.pending.as_ref().unwrap().op,
        train::Operation::Reset
    );
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let after = FakeGh::default().on("pulls/7", &pr(&own));
    assert!(
        train::resume(&after, &s, &b, "alpha", &lock, &mut snapshot, url)
            .await
            .unwrap()
    );
    assert_eq!(snapshot.train.cars[0].head, own);
    assert!(snapshot.train.pending.is_none());
    let pass = train::step_existing(
        &after,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snapshot,
        &Excluded,
        &[],
        url,
        false,
    )
    .await
    .unwrap();
    assert_eq!(pass.lines, ["#7: automatic landing excluded"]);
    assert!(snapshot.train.cars.is_empty());
    assert_eq!(snapshot.train.left.len(), 1);
    assert!(snapshot.train.left[0].contaminated_head.is_none());
    lock.release().await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn excluded_built_car_requires_fresh_ready_and_safe_history() {
    use crate::{bot::NoteState, candidates::Candidate};
    struct Excluded;
    impl train::Inspect for Excluded {
        async fn auto_land_block(&self, _: &train::Car) -> crate::Result<Option<String>> {
            Ok(Some("hold".into()))
        }
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            panic!("excluded car reached gate")
        }
    }
    struct Yes<'a>(&'a str);
    impl train::Admission for Yes<'_> {
        async fn approved(&self, _: &Candidate, _: &str) -> crate::Result<bool> {
            Ok(true)
        }
        async fn readmission_safe(
            &self,
            left: &[train::Left],
            candidate: &Candidate,
            main: &str,
        ) -> crate::Result<bool> {
            train::history::readmission_safe(
                self.0,
                &candidate.head,
                main,
                left,
                candidate.number,
                None,
            )
            .await
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    git(&["commit", "-qm", "base", "--allow-empty"]);
    let main = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-qc", "own"]);
    git(&["commit", "-qm", "own", "--allow-empty"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-qc", "clean"]);
    git(&["commit", "-qm", "independent fix", "--allow-empty"]);
    let clean = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "ahead"]);
    git(&["commit", "-qm", "predecessor", "--allow-empty"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "own"]);
    git(&["merge", "--no-ff", "-qm", "train", &ahead]);
    let built = git(&["rev-parse", "HEAD"]);
    git(&[
        "commit",
        "-qm",
        "fix on contaminated branch",
        "--allow-empty",
    ]);
    let dirty = git(&["rev-parse", "HEAD"]);
    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);
    let legacy = vec![train::Left {
        infrastructure: None,
        pr: 7,
        why: "legacy".into(),
        at: "20261129T000000Z".into(),
        restore_head: Some(own.clone()),
        dropped_head: None,
        contaminated_head: None,
        contaminated_ahead: vec![],
        yielded: None,
    }];
    assert!(
        !train::history::readmission_safe(url, &dirty, &main, &legacy, 7, None)
            .await
            .unwrap()
    );
    assert!(
        train::history::readmission_safe(url, &clean, &main, &legacy, 7, None)
            .await
            .unwrap()
    );
    assert!(
        train::history::readmission_safe(url, &dirty, &ahead, &legacy, 7, None)
            .await
            .unwrap()
    );
    let pr = |sha: &str| {
        serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let lock = LandLock::acquire(&b, "alpha", "exclude built car", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    snapshot.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: built.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: Some(ahead.clone()),
        merge: Some(train::MergeKind::Tool),
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: true,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let gh = FakeGh::default().on("pulls/7", &pr(&built)).on(
        "git/ref/heads/main",
        &serde_json::json!({"object":{"sha":main}}).to_string(),
    );
    train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snapshot,
        &Excluded,
        &[],
        url,
        false,
    )
    .await
    .unwrap();
    assert!(snapshot.train.cars.is_empty());
    assert_eq!(
        snapshot.train.left[0].contaminated_head.as_deref(),
        Some(built.as_str())
    );
    assert_eq!(
        snapshot.train.left[0].contaminated_ahead.as_slice(),
        std::slice::from_ref(&ahead)
    );
    // Only the candidate and main are advertised; the old predecessor has
    // been deleted and garbage-collected from this independent remote.
    let pruned = tempfile::tempdir().unwrap();
    let pruned_url = pruned.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", pruned_url]);
    git(&[
        "--git-dir",
        pruned_url,
        "update-ref",
        "-d",
        "refs/heads/ahead",
    ]);
    git(&[
        "--git-dir",
        pruned_url,
        "update-ref",
        "-d",
        "refs/heads/own",
    ]);
    git(&["--git-dir", pruned_url, "gc", "--prune=now", "-q"]);
    assert!(
        !Command::new("git")
            .args(["--git-dir", pruned_url, "cat-file", "-e", &ahead])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        train::history::readmission_safe(pruned_url, &clean, &main, &snapshot.train.left, 7, None)
            .await
            .unwrap()
    );
    let legacy_pruned = vec![train::Left {
        infrastructure: None,
        restore_head: Some(ahead.clone()),
        dropped_head: None,
        contaminated_head: None,
        contaminated_ahead: vec![],
        yielded: None,
        ..snapshot.train.left[0].clone()
    }];
    assert!(
        train::history::readmission_safe(pruned_url, &clean, &main, &legacy_pruned, 7, None)
            .await
            .unwrap()
    );
    assert!(
        train::history::readmission_safe(url, &built, &ahead, &snapshot.train.left, 7, None)
            .await
            .unwrap()
    );
    assert!(
        crate::table::parse_time(&snapshot.train.left[0].at).unwrap()
            > crate::table::parse_time("20261129T000000Z").unwrap()
    );
    let (notes, _) = b
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.contains("automatic landing excluded"))
            .count(),
        1
    );
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let candidate = |head: String| Candidate {
        repo: "alpha".into(),
        number: 7,
        head,
        note: NoteState::Ready,
        ready_at: chrono::DateTime::parse_from_rfc3339("2999-01-01T00:00:00Z")
            .unwrap()
            .into(),
        url: String::new(),
    };
    let mut stale = candidate(clean.clone());
    stale.ready_at = chrono::DateTime::parse_from_rfc3339("2026-11-29T01:00:00Z")
        .unwrap()
        .into();
    let stale_gh = FakeGh::default();
    assert!(
        train::admit(
            &stale_gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[stale],
            &Yes(url),
            false
        )
        .await
        .unwrap()
        .is_empty()
    );
    let landed_built_gh = FakeGh::default().on("pulls/7", &pr(&built)).on(
        "git/ref/heads/main",
        &serde_json::json!({"object":{"sha":ahead}}).to_string(),
    );
    assert_eq!(
        train::admit(
            &landed_built_gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[candidate(built.clone())],
            &Yes(url),
            true,
        )
        .await
        .unwrap(),
        [7]
    );
    assert!(stale_gh.calls().is_empty());
    assert!(
        train::admit(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[candidate(built.clone())],
            &Yes(url),
            false
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        train::history::readmission_safe(url, &dirty, &ahead, &snapshot.train.left, 7, None)
            .await
            .unwrap()
    );
    let dirty_gh = FakeGh::default().on("pulls/7", &pr(&dirty)).on(
        "git/ref/heads/main",
        &serde_json::json!({"object":{"sha":main}}).to_string(),
    );
    assert!(
        train::admit(
            &dirty_gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[candidate(dirty.clone())],
            &Yes(url),
            false
        )
        .await
        .unwrap()
        .is_empty()
    );
    let landed_gh = FakeGh::default().on("pulls/7", &pr(&dirty)).on(
        "git/ref/heads/main",
        &serde_json::json!({"object":{"sha":ahead}}).to_string(),
    );
    assert_eq!(
        train::admit(
            &landed_gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[candidate(dirty.clone())],
            &Yes(url),
            true
        )
        .await
        .unwrap(),
        [7]
    );
    let gh = FakeGh::default().on("pulls/7", &pr(&clean)).on(
        "git/ref/heads/main",
        &serde_json::json!({"object":{"sha":main}}).to_string(),
    );
    assert_eq!(
        train::admit(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &[candidate(clean.clone())],
            &Yes(url),
            false
        )
        .await
        .unwrap(),
        [7]
    );
    assert_eq!(snapshot.train.cars[0].own, clean);
    assert!(
        snapshot
            .train
            .left
            .iter()
            .all(|left| left.contaminated_head.is_none())
    );
    lock.release().await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn excluded_car_leaves_and_followers_rebuild() {
    struct Excluded;
    impl train::Inspect for Excluded {
        async fn auto_land_block(&self, _: &train::Car) -> crate::Result<Option<String>> {
            Ok(Some("hold".into()))
        }
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            panic!("excluded car reached gate")
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let gh = FakeGh::default().on("pulls/7", &serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string());
    let lock = LandLock::acquire(&b, "alpha", "excluded car", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let car = train::Car {
        pr: 7,
        own: head.clone(),
        head: head.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: true,
        unproven: false,
        tool_merges: vec![],
    };
    snapshot.train.cars = vec![car.clone(), train::Car { pr: 8, ..car }];
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    b.state_put("test.fault.train-excluded-after-note", "on")
        .await
        .unwrap();
    assert!(
        train::step_existing(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &Excluded,
            &[],
            "unused",
            false,
        )
        .await
        .is_err()
    );
    assert_eq!(
        snapshot.train.pending.as_ref().unwrap().op,
        train::Operation::ExcludedLeave
    );
    lock.release().await;
    b.state_del("test.fault.train-excluded-after-note")
        .await
        .unwrap();
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    assert!(
        train::resume(&gh, &s, &b, "alpha", &lock, &mut snapshot, "unused")
            .await
            .unwrap()
    );
    let (notes, _) = b
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.contains("automatic landing excluded"))
            .count(),
        1
    );
    assert_eq!(snapshot.train.cars.len(), 1);
    assert_eq!(snapshot.train.cars[0].pr, 8);
    assert!(snapshot.train.cars[0].rebuild);
    assert_eq!(snapshot.train.left.len(), 1);
    assert!(snapshot.train.left[0].contaminated_head.is_none());
    lock.release().await;
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn preferred_order_survives_restart_and_concurrent_edits() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let gh = FakeGh::default();
    let s = settings();
    b.state_put("train.order.alpha", "4 2 7").await.unwrap();
    assert_eq!(
        train::preferred_order(&b, "alpha").await.unwrap(),
        [4, 2, 7]
    );
    let held = LandLock::acquire(&b, "alpha", "other process", Duration::ZERO)
        .await
        .unwrap();
    assert!(
        train::edit_order(&gh, &s, &b, "alpha", train::OrderEdit::Remove(2))
            .await
            .is_err()
    );
    assert_eq!(
        train::preferred_order(&b, "alpha").await.unwrap(),
        [4, 2, 7]
    );
    held.release().await;
    train::edit_order(
        &gh,
        &s,
        &b,
        "alpha",
        train::OrderEdit::Move { pr: 7, before: 4 },
    )
    .await
    .unwrap();
    let restarted = bus(&h).await;
    assert_eq!(
        train::preferred_order(&restarted, "alpha").await.unwrap(),
        [7, 4, 2]
    );
    train::edit_order(&gh, &s, &restarted, "alpha", train::OrderEdit::Remove(4))
        .await
        .unwrap();
    assert_eq!(train::preferred_order(&b, "alpha").await.unwrap(), [7, 2]);
    let (first, second) = tokio::join!(
        train::edit_order(&gh, &s, &b, "alpha", train::OrderEdit::Set(vec![1])),
        train::edit_order(&gh, &s, &restarted, "alpha", train::OrderEdit::Set(vec![2])),
    );
    assert!(first.is_ok() || second.is_ok());
    let after = train::preferred_order(&b, "alpha").await.unwrap();
    assert!(after == [1] || after == [2]);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn preferred_order_prunes_only_confirmed_closed_prs() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    b.state_put("train.order.alpha", "1 2").await.unwrap();
    let pr = |number, state: &str| {
        serde_json::json!({"number":number,"state":state,"merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":"a".repeat(40),"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let gh = FakeGh::default()
        .on("pulls/1", &pr(1, "closed"))
        .on("pulls/2", &pr(2, "open"));
    let lock = LandLock::acquire(&b, "alpha", "prune", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        train::prune_order(&gh, &s, &b, "alpha", &lock)
            .await
            .unwrap(),
        [2]
    );
    lock.release().await;
    assert_eq!(
        train::preferred_order(&bus(&h).await, "alpha")
            .await
            .unwrap(),
        [2]
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn gate_order_prune_drops_a_merged_pr_and_yields_to_a_held_landing() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    b.state_put("train.order.alpha", "1 2").await.unwrap();
    let pr = |number, state: &str, merged| {
        serde_json::json!({"number":number,"state":state,"merged":merged,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":"a".repeat(40),"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let gh = FakeGh::default()
        .on("pulls/1", &pr(1, "closed", true))
        .on("pulls/2", &pr(2, "open", false));
    let held = LandLock::acquire(&b, "alpha", "landing", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        train::prune_stale_order(&gh, &s, &b, "alpha")
            .await
            .unwrap(),
        [1, 2]
    );
    held.release().await;
    assert_eq!(
        train::prune_stale_order(&gh, &s, &b, "alpha")
            .await
            .unwrap(),
        [2]
    );
    assert_eq!(train::preferred_order(&b, "alpha").await.unwrap(), [2]);
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn preferred_ready_admission_skips_waiting_and_appends_late_ready() {
    use crate::{bot::NoteState, candidates::Candidate};
    struct Gate(bool);
    impl train::Admission for Gate {
        async fn approved(&self, c: &Candidate, _: &str) -> crate::Result<bool> {
            Ok(c.number != 2 || self.0)
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let candidate = |number| Candidate {
        repo: "alpha".into(),
        number,
        head: head.clone(),
        note: NoteState::Ready,
        ready_at: chrono::DateTime::from_timestamp(0, 0).unwrap(),
        url: String::new(),
    };
    b.state_put("train.order.alpha", "2 4 9").await.unwrap();
    let pr = |number| {
        serde_json::json!({"number":number,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let gh = FakeGh::default()
        .on("pulls/2", &pr(2))
        .on("pulls/3", &pr(3))
        .on("pulls/4", &pr(4))
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":"b".repeat(40)}}).to_string(),
        );
    let lock = LandLock::acquire(&b, "alpha", "order test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let mut candidates = vec![candidate(3), candidate(4), candidate(2)];
    train::prioritize(
        &mut candidates,
        &train::preferred_order(&b, "alpha").await.unwrap(),
    );
    assert_eq!(
        train::admit(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &candidates,
            &Gate(false),
            false
        )
        .await
        .unwrap(),
        [4, 3]
    );
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    train::prioritize(
        &mut candidates,
        &train::preferred_order(&b, "alpha").await.unwrap(),
    );
    assert_eq!(
        train::admit(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            &candidates,
            &Gate(true),
            false
        )
        .await
        .unwrap(),
        [2]
    );
    assert_eq!(
        snapshot.train.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [4, 3, 2]
    );
    lock.release().await;
}

#[tokio::test]
async fn merge_review_retry_reuses_persisted_note() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let own = "a".repeat(40);
    let head = "b".repeat(40);
    let pr = serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = FakeGh::default().on("pulls/7", &pr);
    let mut note = Note::new(
        s.controller.clone(),
        Seat::new("r1").unwrap(),
        Kind::Review,
        "merge-only review",
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(head.clone());
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: own.clone(),
        head: head.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: Some(train::MergeKind::Author),
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    let pending = pending_review(own, &head, note);
    snap.train.pending = Some(pending.clone());
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::request_review(&gh, &s, &b, "alpha", &lock, &mut snap, 0)
        .await
        .unwrap();
    snap.train.pending = Some(pending);
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::request_review(&gh, &s, &b, "alpha", &lock, &mut snap, 0)
        .await
        .unwrap();
    let (notes, _) = b
        .read_page(&[Seat::new("r1").unwrap()], 1, 100)
        .await
        .unwrap();
    assert_eq!(
        notes.iter().filter(|n| n.note.kind == Kind::Review).count(),
        1
    );
    assert_eq!(
        snap.train.cars[0].review_asked.as_deref(),
        Some(head.as_str())
    );
    lock.release().await;
}

fn pending_review(own: String, head: &str, note: Note) -> train::Pending {
    train::Pending {
        op: train::Operation::Review,
        pr: 7,
        from: own,
        to: head.into(),
        notes: vec![note],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    }
}

#[tokio::test]
async fn driver_reports_built_car_without_writes() {
    struct Ready;
    impl train::Inspect for Ready {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Ready)
        }
        async fn receipt_carries(&self, _: &train::Car, _: &str) -> crate::Result<bool> {
            Ok(true)
        }
    }
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("file"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let head = git(&["rev-parse", "HEAD"]);
    let url = dir.path().to_str().unwrap();
    let b = bus(&h).await;
    let s = settings();
    let pr=serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main = serde_json::json!({"object":{"sha":head}}).to_string();
    let gh = FakeGh::default()
        .on("pulls/7", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: head.clone(),
        head,
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: Some(train::MergeKind::Author),
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &Ready,
        &[],
        url,
        true,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: would land front"]);
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &Ready,
        &[],
        url,
        false,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: land front"]);
    assert!(snap.train.cars[0].review_asked.is_none());
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    lock.release().await;
}

#[tokio::test]
async fn non_front_docs_merge_carries_before_car_ahead_lands() {
    use hgl_ai_proto::{Family, ReviewReceipt, Verdict};

    struct Inspector<'a> {
        gh: &'a FakeGh,
        settings: &'a crate::Settings,
        bus: &'a Bus,
    }
    impl train::Inspect for Inspector<'_> {
        async fn inspect(&self, car: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(if car.pr == 6 {
                train::CarGate::Wait
            } else {
                train::CarGate::Ready
            })
        }
        async fn receipt_carries(&self, car: &train::Car, ahead: &str) -> crate::Result<bool> {
            crate::gate::has_carried_receipt(
                self.gh,
                self.settings,
                self.bus,
                "hgl-ai",
                car.pr,
                &car.head,
                ahead,
            )
            .await
        }
    }

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    register_pr_author(&b, "hgl-ai").await;
    crate::authors::record(&b, "hgl-ai", 980, [980], [Family::Kimi])
        .await
        .unwrap();
    crate::authors::record(&b, "hgl-ai", 7, [980], [Family::Kimi])
        .await
        .unwrap();
    let source = tempfile::tempdir().unwrap();
    let path = source.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    std::fs::write(path.join("guide.md"), "base").unwrap();
    git(path, &["add", "guide.md"]);
    git(path, &["commit", "-qm", "base"]);
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-c", "ahead"]);
    std::fs::write(path.join("guide.md"), "ahead").unwrap();
    git(path, &["commit", "-am", "ahead"]);
    let ahead = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "-c", "car", "main"]);
    std::fs::write(path.join("guide.md"), "reviewed").unwrap();
    git(path, &["commit", "-am", "reviewed"]);
    let reviewed = git(path, &["rev-parse", "HEAD"]);
    git(path, &["merge", "--no-ff", "--no-edit", "-Xours", "ahead"]);
    let head = git(path, &["rev-parse", "HEAD"]);
    let mut s = settings();
    s.receipt_carry_url = path.to_str().unwrap().into();
    let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
    receipt.repo = "hgl-ai".into();
    receipt.head.clone_from(&reviewed);
    receipt.main.clone_from(&main);
    receipt.family = Family::Claude;
    receipt.verdict = Verdict::Clean;
    let mut note = Note::new(
        receipt.reviewer.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    note.repo = Some("hgl-ai".into());
    note.issue = 7;
    note.head = Some(reviewed.clone());
    b.send(&note).await.unwrap();
    let ahead_pr = serde_json::json!({"number":6,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":ahead,"ref":"ahead"},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = FakeGh::default()
        .on("pulls/6", &ahead_pr)
        .on("pulls/7", &fixture("pr-open.json").replace(HEAD, &head))
        .on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":main}}).to_string(),
        );
    assert!(
        !crate::gate::has_carried_receipt(&gh, &s, &b, "hgl-ai", 7, &head, &main)
            .await
            .unwrap()
    );
    assert!(
        crate::gate::has_carried_receipt(&gh, &s, &b, "hgl-ai", 7, &head, &ahead)
            .await
            .unwrap()
    );
    let lock = LandLock::acquire(&b, "hgl-ai", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "hgl-ai").await.unwrap();
    let car = |pr, own: String, head: String, merge| train::Car {
        pr,
        own,
        head,
        merge,
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    };
    snap.train
        .cars
        .push(car(6, ahead.clone(), ahead.clone(), None));
    snap.train
        .cars
        .push(car(7, reviewed, head, Some(train::MergeKind::Author)));
    train::write(&b, "hgl-ai", &lock, &mut snap).await.unwrap();
    let inspector = Inspector {
        gh: &gh,
        settings: &s,
        bus: &b,
    };
    for dry in [true, false] {
        let lines = train::step_existing(
            &gh,
            &s,
            &b,
            "hgl-ai",
            &lock,
            &mut snap,
            &inspector,
            &[],
            path.to_str().unwrap(),
            dry,
        )
        .await
        .unwrap()
        .lines;
        assert_eq!(lines, ["#6: gate waiting", "#7: built"]);
        assert!(snap.train.cars[1].review_asked.is_none());
    }
    lock.release().await;
}

#[tokio::test]
async fn train_step_does_not_call_github_while_held() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos.push("alpha".into());
    s.gates.entry("alpha".into()).or_default().train = true;
    store::put_latest(&b, state::KEY_HOLD, "waiting for rate limit")
        .await
        .unwrap();
    let gh = FakeGh::default();
    let result = train::step(&gh, &s, &b, "alpha", "unused", false, None).await;
    assert!(matches!(result, Err(Error::Locked(_))));
    assert!(gh.calls().is_empty());
}

#[tokio::test]
async fn asked_car_with_failed_gate_would_leave() {
    struct Failed;
    impl train::Inspect for Failed {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Failed(
                crate::gate::GateFailure::ChecksFailed,
            ))
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let gh = FakeGh::default().on("pulls/7", &serde_json::json!({"number":7,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string()).on("git/ref/heads/main", &serde_json::json!({"object":{"sha":head}}).to_string());
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: head.clone(),
        ready_at: "20261129T000000Z".into(),
        head,
        ahead: None,
        merge: None,
        asked: Some("b".repeat(40)),
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &Failed,
        &[],
        "unused",
        true,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#7: would leave after gate failure"]);
    lock.release().await;
}

#[tokio::test]
async fn failed_middle_car_comments_once_and_marks_followers_for_rebuild() {
    struct Failed;
    impl train::Inspect for Failed {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Failed(
                crate::gate::GateFailure::ChecksFailed,
            ))
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let main = "b".repeat(40);
    let pr=serde_json::json!({"number":2,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head: head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let first = format!(
        "[{}] Train: alpha#2 at {} gate blocked (train revision {})",
        s.controller_runtime,
        head,
        snap.revision()
    );
    let comment =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":format!("{first}\n")}])
            .to_string();
    let gh = FakeGh::default()
        .on("-X POST", "{}")
        .once("issues/2/comments?", "[]")
        .on("issues/2/comments?", &comment)
        .on("pulls/1", &pr.replace(r#""number":2"#, r#""number":1"#))
        .on("pulls/2", &pr)
        .on("git/ref/heads/main", &main_json);
    train::leave_failed(&gh, &s, &b, "alpha", &lock, &mut snap, 1, &Failed)
        .await
        .unwrap();
    assert_eq!(
        snap.train
            .cars
            .iter()
            .map(|c| (c.pr, c.rebuild))
            .collect::<Vec<_>>(),
        [(1, false), (3, true)]
    );
    assert_eq!(snap.train.left[0].pr, 2);
    let calls = gh.calls();
    let bodies = gh.sent_bodies("issues/2/comments");
    assert!(calls.iter().all(|call| !call.contains("untrusted secret")));
    assert!(bodies.iter().all(|body| !body.contains("untrusted secret")));
    assert!(
        bodies
            .iter()
            .any(|body| body.contains(&format!("https://github.com/{}/alpha/pull/2", s.owner)))
    );
    assert_eq!(calls.iter().filter(|c| c.contains("-X POST")).count(), 1);
    lock.release().await;
}

#[tokio::test]
async fn failed_car_removal_resumes_after_comment() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let main = "b".repeat(40);
    let first = format!(
        "[{}] Train: alpha#2 at {} gate blocked",
        s.controller_runtime, head
    );
    let body = format!(
        "{first}\n\nThe gate returned a non-retryable BLOCKED result. The train will remove this car if the gate remains blocked; inspect the gate for details. Cars to rebuild: #3.\nhttps://github.com/{}/alpha/pull/2\n",
        s.owner
    );
    let mut note = Note::new(
        s.controller.clone(),
        s.controller.clone(),
        Kind::Note,
        body.clone(),
    );
    note.repo = Some("alpha".into());
    note.issue = 2;
    note.head = Some(head.clone());
    let comments =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":body}]).to_string();
    struct Failed;
    impl train::Inspect for Failed {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Failed(
                crate::gate::GateFailure::ChecksFailed,
            ))
        }
    }
    let pr=serde_json::json!({"number":2,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let gh = FakeGh::default()
        .on("issues/2/comments?", &comments)
        .on("pulls/2", &pr)
        .on("git/ref/heads/main", &main_json);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head: head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Leave,
        pr: 2,
        from: head,
        to: main,
        notes: vec![note],
        result: None,
        tree: None,
        at: None,
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::leave_failed(&gh, &s, &b, "alpha", &lock, &mut snap, 1, &Failed)
        .await
        .unwrap();
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[1].pr, 3);
    assert!(snap.train.cars[1].rebuild);
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    lock.release().await;
}

#[tokio::test]
async fn dry_run_predicts_three_car_train_without_writes() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("shared"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "one"]);
    std::fs::write(dir.path().join("shared"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    let one = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "two"]);
    std::fs::write(dir.path().join("shared"), "two\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "two"]);
    let two = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "three"]);
    std::fs::write(dir.path().join("three"), "three").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "three"]);
    let three = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("main"), "main").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "main"]);
    let main = git(&["rev-parse", "HEAD"]);
    let b = bus(&h).await;
    let mut s = without_receipts(settings(), &["alpha"]);
    s.repos.push("alpha".into());
    s.gates.entry("alpha".into()).or_default().train = true;
    let pr = |n: u64, head: &str| {
        serde_json::json!({"number":n,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let mut batch = serde_json::json!({"data":{"rateLimit":{"remaining":4900}}});
    for i in 0..s.repos.len() {
        batch["data"][format!("r{i}")] =
            serde_json::json!({"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}});
    }
    let batch = batch.to_string();
    let gh = FakeGh::default()
        .on("compare/", r#"{"ahead_by":0}"#)
        .on("/files?", "[]")
        .on("/comments?", "[]")
        .on("/reviews?", "[]")
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
        .on("git/commits/", r#"{"parents":[]}"#)
        .on(
            "reviewThreads",
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
        )
        .on("api graphql", &batch)
        .on("pulls/1", &pr(1, &one))
        .on("pulls/2", &pr(2, &two))
        .on("pulls/3", &pr(3, &three))
        .on("git/ref/heads/main", &main_json);
    let gh = auto_land_fixture(gh, &s.full("alpha"), &main);
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for (pr, head) in [(1, one), (2, two), (3, three)] {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head,
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let before = train::read(&b, "alpha").await.unwrap().revision();
    let lines = train::step(
        &gh,
        &s,
        &b,
        "alpha",
        dir.path().to_str().unwrap(),
        true,
        None,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(
        lines,
        [
            "#1: would make clean merge",
            "#2: would send merge-only request",
            "#3: waiting for car ahead"
        ]
    );
    assert_eq!(train::read(&b, "alpha").await.unwrap().revision(), before);
    assert!(!gh.calls().iter().any(|c| c.contains("-X POST")));
    let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars[0].asked = Some(main.clone());
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    lock.release().await;
    let lines = train::step(
        &gh,
        &s,
        &b,
        "alpha",
        dir.path().to_str().unwrap(),
        true,
        None,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(
        lines,
        [
            "#1: waiting for author (merge-only Ready, wait time unknown)",
            "#2: waiting for car ahead",
            "#3: waiting for car ahead"
        ]
    );
}

#[tokio::test]
async fn failed_car_finishes_removal_if_gate_changes_after_comment() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Changes(AtomicUsize);
    impl train::Inspect for Changes {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            if self.0.fetch_add(1, Ordering::SeqCst) < 2 {
                Ok(train::CarGate::Failed(
                    crate::gate::GateFailure::ChecksFailed,
                ))
            } else {
                Ok(train::CarGate::Ready)
            }
        }
    }
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let main = "b".repeat(40);
    let pr=serde_json::json!({"number":2,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head: head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let first = format!(
        "[{}] Train: alpha#2 at {} gate blocked (train revision {})",
        s.controller_runtime,
        head,
        snap.revision()
    );
    let comment =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":format!("{first}\n")}])
            .to_string();
    let gh = FakeGh::default()
        .on("-X POST", "{}")
        .once("issues/2/comments?", "[]")
        .on("issues/2/comments?", &comment)
        .on("pulls/1", &pr.replace(r#""number":2"#, r#""number":1"#))
        .on("pulls/2", &pr)
        .on("git/ref/heads/main", &main_json);
    assert!(
        train::leave_failed(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snap,
            1,
            &Changes(AtomicUsize::new(0))
        )
        .await
        .is_ok()
    );
    assert_eq!(snap.train.cars.len(), 2);
    assert!(snap.train.pending.is_none());
    let (notes, _) = b
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    assert!(notes.iter().any(|n| n.note.kind == Kind::Note));
    lock.release().await;
}

#[tokio::test]
async fn inactive_changed_head_with_deleted_branch_leaves_in_live_and_dry_run() {
    for state in ["closed", "draft", "merged"] {
        let Some(h) = hub() else { return };
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().into()
        };
        git(&["init", "-q", "--template=", "-b", "main"]);
        std::fs::write(dir.path().join("file"), "old").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "old"]);
        let old = git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.path().join("file"), "new").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "new"]);
        let new = git(&["rev-parse", "HEAD"]);
        let b = bus(&h).await;
        let mut s = settings();
        s.repos.push("alpha".into());
        s.gates.entry("alpha".into()).or_default().train = true;
        let pr = serde_json::json!({"number":7,"state":if state == "draft" {"open"} else {"closed"},"merged":state=="merged","merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":new,"ref":"deleted"},"base":{"ref":"main"},"draft":state=="draft"}).to_string();
        let main = serde_json::json!({"object":{"sha":new}}).to_string();
        let mut batch = serde_json::json!({"data":{"rateLimit":{"remaining":4900}}});
        for i in 0..s.repos.len() {
            batch["data"][format!("r{i}")] =
                serde_json::json!({"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}});
        }
        let gh = FakeGh::default()
            .on("pulls/7", &pr)
            .on("git/ref/heads/main", &main)
            .on("api graphql", &batch.to_string());
        let lock = LandLock::acquire(&b, "alpha", "setup", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        for n in [7, 8] {
            snap.train.cars.push(train::Car {
                pr: n,
                own: old.clone(),
                head: old.clone(),
                ready_at: "20261129T000000Z".into(),
                ahead: None,
                merge: None,
                asked: None,
                asked_at: None,
                waiting_on: None,
                delegated: false,
                yielded_at: None,
                review_asked: None,
                rebuild: false,
                unproven: false,
                tool_merges: vec![],
            });
        }
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
        lock.release().await;
        let dry = train::step(
            &gh,
            &s,
            &b,
            "alpha",
            dir.path().to_str().unwrap(),
            true,
            None,
        )
        .await
        .unwrap()
        .lines;
        assert!(
            dry.contains(&"#7: would leave (inactive)".to_string()),
            "{state}: {dry:?}"
        );
        let lock = LandLock::acquire(&b, "alpha", "live", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        let lines = train::step_existing(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snap,
            &AllowMerge,
            &[],
            dir.path().to_str().unwrap(),
            false,
        )
        .await
        .unwrap()
        .lines;
        assert_eq!(lines, ["#7: left (inactive)"]);
        assert_eq!(snap.train.cars.len(), 1);
        assert_eq!(snap.train.cars[0].rebuild, state != "merged");
        lock.release().await;
    }
}

#[tokio::test]
async fn dry_runs_do_not_acquire_the_landing_lock() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos.push("alpha".into());
    s.gates.entry("alpha".into()).or_default().train = true;
    let head = "a".repeat(40);
    let pr = serde_json::json!({"number":7,"state":"closed","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"deleted"},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = crate::exec::ReadOnly(FakeGh::default().on("pulls/7", &pr));
    let lock = LandLock::acquire(&b, "alpha", "held by live landing", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 7,
        own: head.clone(),
        head: head.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 7,
        from: head,
        to: "b".repeat(40),
        notes: vec![],
        result: None,
        tree: Some("c".repeat(40)),
        at: Some(hgl_ai_proto::utc_now_stamp()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let before = train::read(&b, "alpha").await.unwrap().revision();
    let lines = train::step(&gh, &s, &b, "alpha", "unused", true, None)
        .await
        .unwrap()
        .lines;
    assert_eq!(lines, ["#7: would settle RetireInactive"]);
    let error = train::drop_car(&gh, &s, &b, "alpha", 7, "unused", true)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("RetireInactive"), "{error}");
    lock.confirm("test lock remains held").await.unwrap();
    assert_eq!(train::read(&b, "alpha").await.unwrap().revision(), before);
    assert!(!gh.0.calls().iter().any(|c| c.contains("-X POST")));
    snap.train.pending = None;
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    assert!(
        train::drop_car(&gh, &s, &b, "alpha", 7, "unused", true)
            .await
            .unwrap()
    );
    lock.confirm("test lock remains held").await.unwrap();
    lock.release().await;
}

#[tokio::test]
async fn merged_built_departures_clear_history_in_both_paths() {
    for pending_merge in [false, true] {
        let Some(h) = hub() else { return };
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .current_dir(dir.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().into()
        };
        git(&["init", "-q", "--template=", "-b", "main"]);
        git(&["commit", "-qm", "own", "--allow-empty"]);
        let own = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-qm", "built", "--allow-empty"]);
        let head = git(&["rev-parse", "HEAD"]);
        let b = bus(&h).await;
        let s = settings();
        let pr = serde_json::json!({"number":7,"state":"closed","merged":true,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
        let gh = FakeGh::default().on("pulls/7", &pr).on(
            "git/ref/heads/main",
            &serde_json::json!({"object":{"sha":head}}).to_string(),
        );
        let lock = LandLock::acquire(&b, "alpha", "merged car", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        snap.train.cars.push(train::Car {
            pr: 7,
            own: own.clone(),
            head: head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: Some(own),
            merge: Some(train::MergeKind::Tool),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: true,
            tool_merges: vec![],
        });
        if pending_merge {
            let mut note = Note::new(
                s.controller.clone(),
                s.controller.clone(),
                Kind::Note,
                "departure",
            );
            note.repo = Some("alpha".into());
            note.issue = 7;
            snap.train.pending = Some(train::Pending {
                op: train::Operation::Retire,
                pr: 7,
                from: head.clone(),
                to: head.clone(),
                notes: vec![note],
                result: Some("merged".into()),
                tree: Some("merge_departure".into()),
                at: None,
                refused: false,
                failures: 0,
                last_error: None,
                last_error_at: None,
                alerted: false,
                reset_asked_of: None,
            });
        }
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
        let url = dir.path().to_str().unwrap();
        if pending_merge {
            train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
                .await
                .unwrap();
        } else {
            train::retire_inactive(&gh, &s, &b, "alpha", &lock, &mut snap, 0, url)
                .await
                .unwrap();
        }
        assert!(snap.train.left.is_empty());
        assert!(
            train::status(&gh, &s, &b, "alpha")
                .await
                .unwrap()
                .is_empty()
        );
        lock.release().await;
    }
}

#[tokio::test]
async fn inactive_middle_car_leaves_and_followers_rebuild() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let head = "a".repeat(40);
    let main = serde_json::json!({"object":{"sha":"b".repeat(40)}}).to_string();
    let moved = "c".repeat(40);
    let pr=serde_json::json!({"number":2,"state":"closed","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":moved,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = FakeGh::default()
        .on("pulls/2", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head: head.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::retire_inactive(&gh, &s, &b, "alpha", &lock, &mut snap, 1, "unused")
        .await
        .unwrap();
    assert_eq!(
        snap.train
            .cars
            .iter()
            .map(|c| (c.pr, c.rebuild))
            .collect::<Vec<_>>(),
        [(1, false), (3, true)]
    );
    assert_eq!(snap.train.left[0].why, "closed");
    assert!(snap.train.pending.is_none());
    let (notes, _) = b
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap();
    assert_eq!(
        notes.iter().filter(|n| n.note.kind == Kind::Note).count(),
        1
    );
    lock.release().await;
}

#[tokio::test]
async fn three_car_step_builds_then_detects_conflict_after_restart() {
    struct Ready;
    impl train::Inspect for Ready {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Ready)
        }
    }
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("shared"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "one"]);
    std::fs::write(dir.path().join("shared"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    let one = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "two"]);
    std::fs::write(dir.path().join("shared"), "two\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "two"]);
    let two = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "three"]);
    std::fs::write(dir.path().join("three"), "three").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "three"]);
    let three = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("main"), "main").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "main"]);
    let main = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "one"]);
    git(&["merge", "--no-ff", "-qm", "train", &main]);
    let merged = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    let b = bus(&h).await;
    let s = settings();
    let url = dir.path().to_str().unwrap();
    let pr = |n: u64, sha: &str| {
        serde_json::json!({"number":n,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":match n {1=>"one",2=>"two",_=>"three"},"repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let first = FakeGh::default()
        .on(
            "-X POST",
            &serde_json::json!({"sha":merged,"parents":[{"sha":one},{"sha":main}]}).to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/one",
            &serde_json::json!({"object":{"sha":one}}).to_string(),
        )
        .on("pulls/1", &pr(1, &one))
        .on("git/ref/heads/main", &main_json);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for (pr, head) in [(1, one.clone()), (2, two.clone()), (3, three.clone())] {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head,
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::merge_car(
        &first, &s, &b, "alpha", &lock, &mut snap, 0, &main, url, false, &Ready,
    )
    .await
    .unwrap();
    assert!(snap.train.pending.is_some());
    lock.release().await;
    let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    let commit =
        serde_json::json!({"tree":{"sha":tree},"parents":[{"sha":one},{"sha":main}]}).to_string();
    let after = FakeGh::default()
        .on("git/commits/", &commit)
        .on("pulls/1", &pr(1, &merged))
        .on("git/ref/heads/main", &main_json);
    train::resume(&after, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert_eq!(snap.train.cars[0].head, merged);
    let second = FakeGh::default()
        .on("pulls/1", &pr(1, &merged))
        .on("pulls/2", &pr(2, &two))
        .on("pulls/3", &pr(3, &three))
        .on("git/ref/heads/main", &main_json);
    let lines = train::step_existing(
        &second,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &WaitFront,
        &[],
        url,
        true,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(
        lines,
        ["#1: gate waiting", "#2: would send merge-only sendback"]
    );
    assert!(!second.calls().iter().any(|c| c.contains("-X POST")));
    register_pr_author(&b, "alpha").await;
    let mut author = b.trees().await.unwrap().pop().unwrap();
    author.task.issue = 2;
    author.branch = Some("two".into());
    b.tree_put(&author).await.unwrap();
    let heading = format!(
        "[{}] Sent back: alpha#2 at {two} merge {merged}",
        s.controller_runtime
    );
    let posted =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":heading}]).to_string();
    let live = FakeGh::default()
        .on("pulls/1", &pr(1, &merged))
        .on("pulls/2", &pr(2, &two))
        .on("git/ref/heads/main", &main_json)
        .once("issues/2/comments?", "[]")
        .once("issues/2/comments?", "[]")
        .on("issues/2/comments?", &posted)
        .on("-X POST", "{}");
    let pass = train::step_existing(
        &live,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &WaitFront,
        &[],
        url,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        pass.lines,
        ["#1: gate waiting", "#2: sent merge-only sendback"]
    );
    assert_eq!(snap.train.cars[1].asked.as_deref(), Some(merged.as_str()));
    assert!(
        live.calls()
            .iter()
            .all(|call| !call.contains("pulls/3") && !call.contains("issues/3"))
    );
    lock.release().await;
}

#[tokio::test]
async fn changed_gate_refuses_merge_before_post() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Changes(AtomicUsize);
    impl train::Inspect for Changes {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(train::CarGate::Ready)
            } else {
                Ok(train::CarGate::Failed(
                    crate::gate::GateFailure::ChecksFailed,
                ))
            }
        }
    }
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("shared"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "one"]);
    std::fs::write(dir.path().join("shared"), "one\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    let one = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "two"]);
    std::fs::write(dir.path().join("shared"), "two\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "two"]);
    let two = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "three"]);
    std::fs::write(dir.path().join("three"), "three").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "three"]);
    let three = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("main"), "main").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "main"]);
    let main = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "one"]);
    git(&["merge", "--no-ff", "-qm", "train", &main]);
    let merged = git(&["rev-parse", "HEAD"]);
    let b = bus(&h).await;
    let s = settings();
    let url = dir.path().to_str().unwrap();
    let pr = |n: u64, sha: &str| {
        serde_json::json!({"number":n,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":"car","repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let first = FakeGh::default()
        .on(
            "-X POST",
            &serde_json::json!({"sha":merged,"parents":[{"sha":one},{"sha":main}]}).to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/car",
            &serde_json::json!({"object":{"sha":one}}).to_string(),
        )
        .on("pulls/1", &pr(1, &one))
        .on("git/ref/heads/main", &main_json);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for (pr, head) in [(1, one.clone()), (2, two.clone()), (3, three.clone())] {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head,
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let result = train::step_existing(
        &first,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &Changes(AtomicUsize::new(0)),
        &[],
        url,
        false,
    )
    .await;
    assert!(result.is_err());
    assert!(!first.calls().iter().any(|c| c.contains("-X POST")));
    assert!(snap.train.pending.is_some());
    lock.release().await;
}

#[tokio::test]
async fn changed_nonfront_car_leaves_without_rewriting_its_branch() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let pr=serde_json::json!({"number":2,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":new,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let main = serde_json::json!({"object":{"sha":"c".repeat(40)}}).to_string();
    let gh = FakeGh::default()
        .on("pulls/2", &pr)
        .on("git/ref/heads/main", &main);
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for pr in 1..=3 {
        snap.train.cars.push(train::Car {
            pr,
            own: old.clone(),
            head: old.clone(),
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    train::retire_moved(&gh, &s, &b, "alpha", &lock, &mut snap, 1)
        .await
        .unwrap();
    assert_eq!(
        snap.train
            .cars
            .iter()
            .map(|c| (c.pr, c.rebuild))
            .collect::<Vec<_>>(),
        [(1, false), (3, true)]
    );
    assert_eq!(snap.train.left[0].why, "head changed");
    assert!(
        !gh.calls()
            .iter()
            .any(|c| c.contains("-X POST") || c.contains("-X PATCH"))
    );
    lock.release().await;
}

#[tokio::test]
async fn author_merge_keeps_position_only_after_new_ready() {
    use crate::{
        bot::{BotState, NoteState},
        table::{Checks, PrInfo, Row},
    };
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "car"]);
    std::fs::write(dir.path().join("own"), "own").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "own"]);
    let own = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("ahead"), "ahead").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "ahead"]);
    let ahead = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "car"]);
    git(&["merge", "--no-ff", "-qm", "author", &ahead]);
    let head = git(&["rev-parse", "HEAD"]);
    let b = bus(&h).await;
    let s = settings();
    let pr=serde_json::json!({"number":2,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":head,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
    let gh = FakeGh::default().on("pulls/2", &pr);
    let mut info = PrInfo {
        risk_high: false,
        labels: Vec::new(),
        row: Row {
            repo: "alpha".into(),
            number: 2,
            head: head.clone(),
            draft: false,
            bot: BotState::Clean,
            unresolved: 0,
            checks: Checks::Pass,
            updated: "20261129T010000Z".into(),
            detail: Default::default(),
        },
        branch: "car".into(),
        cross_repository: false,
        base: "main".into(),
        note: Some(NoteState::Ready),
        ready_families: Vec::new(),
        ready_signers: Vec::new(),
        ready_at: None,
        ready_cleared: None,
        carried_ready_at: None,
        train_merge: None,
        train_ready_at: None,
        comment_gap: false,
        unread_ready: None,
        url: String::new(),
        review_url: None,
    };
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 2,
        own: own.clone(),
        head: own.clone(),
        ready_at: "20261129T000000Z".into(),
        ahead: None,
        merge: None,
        asked: Some(ahead),
        asked_at: Some("20261129T010000Z".into()),
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    assert!(
        !train::adopt_author(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snap,
            0,
            &info,
            dir.path().to_str().unwrap()
        )
        .await
        .unwrap()
    );
    info.ready_at = Some("20261129T010000Z".into());
    assert!(
        train::adopt_author(
            &gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snap,
            0,
            &info,
            dir.path().to_str().unwrap()
        )
        .await
        .unwrap()
    );
    assert_eq!(snap.train.cars[0].own, own);
    assert_eq!(snap.train.cars[0].head, head);
    assert_eq!(snap.train.cars[0].merge, Some(train::MergeKind::Author));
    assert!(snap.train.cars[0].asked.is_none());
    lock.release().await;
}

#[tokio::test]
async fn unreadable_landing_state_refuses_removal() {
    let (Some(healthy), Some(unprovisioned)) = (hub(), hub()) else {
        return;
    };
    let b = bus(&healthy).await;
    let bad = Bus::connect_url(&unprovisioned.url, None).await.unwrap();
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    assert!(
        crate::progress::record_exists(&bad, "alpha", 7)
            .await
            .is_err()
    );
    assert!(train::check_removal(&bad, "alpha", 7, &lock).await.is_err());
    lock.release().await;
}

#[tokio::test]
async fn inactive_and_moved_removals_resume_after_note_once() {
    for (op, state, moved) in [
        (train::Operation::Retire, "closed", false),
        (train::Operation::Moved, "open", true),
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let s = settings();
        let old = "a".repeat(40);
        let current = if moved { "b".repeat(40) } else { old.clone() };
        let main = "c".repeat(40);
        let pr=serde_json::json!({"number":2,"state":state,"merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":current,"ref":"car"},"base":{"ref":"main"},"draft":false}).to_string();
        let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
        let gh = FakeGh::default()
            .on("pulls/2", &pr)
            .on("git/ref/heads/main", &main_json);
        let mut note = Note::new(
            s.controller.clone(),
            s.controller.clone(),
            Kind::Note,
            "train departure",
        );
        note.repo = Some("alpha".into());
        note.issue = 2;
        note.head = Some(current.clone());
        let lock = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        for pr in 1..=3 {
            snap.train.cars.push(train::Car {
                pr,
                own: old.clone(),
                head: old.clone(),
                ready_at: "20261129T000000Z".into(),
                ahead: None,
                merge: None,
                asked: None,
                asked_at: None,
                waiting_on: None,
                delegated: false,
                yielded_at: None,
                review_asked: None,
                rebuild: false,
                unproven: false,
                tool_merges: vec![],
            });
        }
        snap.train.pending = Some(train::Pending {
            op,
            pr: 2,
            from: old,
            to: if moved { current } else { main.clone() },
            notes: vec![note.clone()],
            result: if moved {
                Some(main.clone())
            } else {
                Some("closed".into())
            },
            tree: None,
            at: None,
            refused: false,
            failures: 0,
            last_error: None,
            last_error_at: None,
            alerted: false,
            reset_asked_of: None,
        });
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
        b.send(&note).await.unwrap();
        lock.release().await;
        let lock = LandLock::acquire(&b, "alpha", "restart", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, "unused")
            .await
            .unwrap();
        assert_eq!(
            snap.train
                .cars
                .iter()
                .map(|c| (c.pr, c.rebuild))
                .collect::<Vec<_>>(),
            [(1, false), (3, true)]
        );
        assert!(snap.train.pending.is_none());
        let (notes, _) = b
            .read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap();
        assert_eq!(
            notes.iter().filter(|n| n.note.kind == Kind::Note).count(),
            1
        );
        lock.release().await;
    }
}

#[tokio::test]
async fn one_pass_builds_successive_clean_cars_after_read_back() {
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    git(&["switch", "-qc", "one"]);
    std::fs::write(dir.path().join("one"), "one").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    let one = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "two"]);
    std::fs::write(dir.path().join("two"), "two").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "two"]);
    let two = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "main"]);
    std::fs::write(dir.path().join("main"), "main").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "main"]);
    let main = git(&["rev-parse", "HEAD"]);
    git(&["switch", "-q", "one"]);
    git(&["merge", "--no-ff", "-qm", "train", &main]);
    let merge_one = git(&["rev-parse", "HEAD"]);
    let tree_one = git(&["rev-parse", "HEAD^{tree}"]);
    git(&["switch", "-q", "two"]);
    git(&["merge", "--no-ff", "-qm", "train", &merge_one]);
    let merge_two = git(&["rev-parse", "HEAD"]);
    let tree_two = git(&["rev-parse", "HEAD^{tree}"]);
    let b = bus(&h).await;
    let s = settings();
    let url = dir.path().to_str().unwrap();
    let pr = |n: u64, branch: &str, sha: &str| {
        serde_json::json!({"number":n,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":true,"mergeable_state":"clean","head":{"sha":sha,"ref":branch,"repo":{"full_name":s.full("alpha")}},"base":{"ref":"main"},"draft":false}).to_string()
    };
    let main_json = serde_json::json!({"object":{"sha":main}}).to_string();
    let commit_one =
        serde_json::json!({"tree":{"sha":tree_one},"parents":[{"sha":one},{"sha":main}]})
            .to_string();
    let commit_two =
        serde_json::json!({"tree":{"sha":tree_two},"parents":[{"sha":two},{"sha":merge_one}]})
            .to_string();
    let mut gh = FakeGh::default()
        .on("git/refs --input", "{}")
        .once(
            "-X POST",
            &serde_json::json!({"sha":merge_one,"parents":[{"sha":one},{"sha":main}]}).to_string(),
        )
        .on(
            "-X POST",
            &serde_json::json!({"sha":merge_two,"parents":[{"sha":two},{"sha":merge_one}]})
                .to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/one",
            &serde_json::json!({"object":{"sha":one}}).to_string(),
        )
        .on("git-push-if", "")
        .on(
            "git/ref/heads/two",
            &serde_json::json!({"object":{"sha":two}}).to_string(),
        )
        .on(&format!("git/commits/{merge_one}"), &commit_one)
        .on(&format!("git/commits/{merge_two}"), &commit_two)
        .on("git/ref/heads/main", &main_json);
    for _ in 0..4 {
        gh = gh.once("pulls/1", &pr(1, "one", &one));
    }
    gh = gh.on("pulls/1", &pr(1, "one", &merge_one));
    for _ in 0..4 {
        gh = gh.once("pulls/2", &pr(2, "two", &two));
    }
    gh = gh.on("pulls/2", &pr(2, "two", &merge_two));
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, "alpha").await.unwrap();
    for (pr, head) in [(1, one), (2, two)] {
        snap.train.cars.push(train::Car {
            pr,
            own: head.clone(),
            head,
            ready_at: "20261129T000000Z".into(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
    }
    train::write(&b, "alpha", &lock, &mut snap).await.unwrap();
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &AllowMerge,
        &[],
        url,
        false,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#1: made or awaiting merge"]);
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert!(snap.train.pending.is_none());
    let lines = train::step_existing(
        &gh,
        &s,
        &b,
        "alpha",
        &lock,
        &mut snap,
        &WaitFront,
        &[],
        url,
        false,
    )
    .await
    .unwrap()
    .lines;
    assert_eq!(lines, ["#1: gate waiting", "#2: made or awaiting merge"]);
    train::resume(&gh, &s, &b, "alpha", &lock, &mut snap, url)
        .await
        .unwrap();
    assert!(snap.train.pending.is_none());
    assert_eq!(snap.train.cars[0].head, merge_one);
    assert_eq!(snap.train.cars[1].head, merge_two);
    assert_eq!(
        gh.calls()
            .iter()
            .filter(|c| c.contains("-X POST") && c.ends_with("/merges --input -"))
            .count(),
        2,
        "one merge request for each car, however often the pass was resumed"
    );
    lock.release().await;
}

/// A delta receipt arrives before its predecessor lands. The preferred child cannot
/// enter first, even if both PRs target main and the predecessor later closes unmerged.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn stacked_pr_waits_for_predecessor_and_then_uses_its_delta_receipt() {
    use crate::{bot::NoteState, candidates::Candidate, gate};
    use serde_json::json;
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    let s = settings();
    let repo = "alpha";
    let full = s.full(repo);
    let main = "a".repeat(40);
    let parent = "b".repeat(40);
    let after = "c".repeat(40);
    register_pr_author(&bus, repo).await;
    let mut parent_tree = bus.trees().await.unwrap().pop().unwrap();
    parent_tree.task.issue = 8;
    parent_tree.branch = Some("parent".into());
    bus.tree_put(&parent_tree).await.unwrap();
    // The coordinator binds each Ready PR to its author's task before admission.
    for (pr, task) in [(7, 980), (8, 8)] {
        crate::authors::record(&bus, repo, pr, [task], [hgl_ai_proto::Family::Kimi])
            .await
            .unwrap();
    }
    for (pr, head, review_base) in [(7, HEAD, Some(parent.clone())), (8, parent.as_str(), None)] {
        let mut receipt = state::parse_receipt(&fixture("receipt.json")).unwrap();
        receipt.pr = pr;
        receipt.head = head.into();
        receipt.main.clone_from(&main);
        receipt.review_base = review_base;
        let mut note = Note::new(
            receipt.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        note.repo = Some(repo.into());
        note.issue = pr;
        note.head = Some(head.into());
        bus.send(&note).await.unwrap();
    }
    let child_pr = crate::testutil::json("pr-open.json");
    let mut parent_pr = child_pr.clone();
    parent_pr["number"] = json!(8);
    parent_pr["head"]["ref"] = json!("parent");
    parent_pr["head"]["sha"] = json!(parent);
    let github = |base: &str, open: bool| {
        let opens = if open {
            json!([child_pr, parent_pr])
        } else {
            json!([child_pr])
        };
        let gh = FakeGh::default()
            .on("pulls?state=open", &opens.to_string())
            .on(
                &format!("{main}...{HEAD}?per_page=100"),
                &json!({"ahead_by":2,"commits":[{"sha":parent},{"sha":HEAD}]}).to_string(),
            )
            .on(
                &format!("{main}...{parent}?per_page=100"),
                &json!({"ahead_by":1,"commits":[{"sha":parent}]}).to_string(),
            )
            .on(
                &format!("{parent}...{base}?per_page=1"),
                &json!({"status": if base == after {"ahead"} else {"behind"}}).to_string(),
            )
            .on("compare/", r#"{"ahead_by":0}"#)
            .on(
                "git/ref/heads/main",
                &json!({"object":{"sha":base}}).to_string(),
            )
            .on(
                "reviewThreads",
                r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#,
            )
            .on("check-runs", r#"{"total_count":0,"check_runs":[]}"#)
            .on("/status?", r#"{"total_count":0,"statuses":[]}"#)
            .on("/files?", &fixture("pr-files.json"))
            .on(
                "Accept: application/vnd.github.v3.diff",
                &fixture("pr.diff"),
            )
            .on("pulls/7", &child_pr.to_string())
            .on("pulls/8", &parent_pr.to_string());
        auto_land_fixture(gh, &full, base).on("alpha/issues/8", &json!({"number":8,"labels":[],"pull_request":{},"repository_url":format!("https://api.github.com/repos/{full}")}).to_string())
    };
    let evaluate = async |gh: &FakeGh| {
        Box::pin(gate::evaluate(
            gh,
            &s,
            Some(&bus),
            repo,
            7,
            HEAD,
            gate::Pr::from_rest(&child_pr).unwrap(),
            &gate::Opts::default(),
            false,
            None,
            None,
        ))
        .await
        .unwrap()
    };
    let gh = github(&main, true);
    assert!(
        evaluate(&gh)
            .await
            .line
            .contains("stacked on #8 (not landed)")
    );
    let candidate = |number, head: &str| Candidate {
        repo: repo.into(),
        number,
        head: head.into(),
        note: NoteState::Ready,
        ready_at: chrono::DateTime::UNIX_EPOCH,
        url: String::new(),
    };
    let gate = train::GateAdapter {
        gh: &gh,
        settings: &s,
        bus: &bus,
        repo,
        url: "unused",
        builds: None,
    };
    let lock = LandLock::acquire(&bus, repo, "train", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&bus, repo).await.unwrap();
    let added = Box::pin(train::admit(
        &gh,
        &s,
        &bus,
        repo,
        &lock,
        &mut snapshot,
        &[candidate(7, HEAD), candidate(8, &parent)],
        &gate,
        false,
    ))
    .await
    .unwrap();
    assert_eq!(added, [8], "{:?}", gh.calls());
    let closed = evaluate(&github(&main, false)).await;
    assert_eq!(closed.kind(), gate::Kind::Blocked, "{}", closed.line);
    assert!(
        closed
            .line
            .contains("ROLE-11: no clean review receipt at the head"),
        "{}",
        closed.line
    );
    let landed = evaluate(&github(&after, false)).await;
    assert_eq!(landed.kind(), gate::Kind::WouldMerge, "{}", landed.line);
    assert!(landed.line.contains("reviewed head receipt r1/claude"));
}

pub(super) fn test_car(pr: u64, head: &str) -> train::Car {
    train::Car {
        pr,
        own: head.into(),
        ready_at: "20261201T000000Z".into(),
        head: head.into(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    }
}

/// hgl-ai#765 (r5's exact interleaving): a holder confirms the landing lock and passes
/// the snapshot check, then pauses while its lease expires and a successor takes the lock
/// and installs its epoch (without writing train state yet). The store-side landing fence
/// refuses the former holder's train write (error 10071 -> LeaseLost), preserving both
/// `landing.<repo>.t` and `train.<repo>`, and the successor can still advance the train.
#[tokio::test]
async fn a_former_lock_holder_cannot_commit_a_stale_train_update_after_confirm() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let first = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "holder-a",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let mut snap_a = train::read(&a, "alpha").await.unwrap();
    snap_a.train.cars.push(test_car(7, HEAD));
    train::write(&a, "alpha", &first, &mut snap_a)
        .await
        .unwrap();

    // Holder A prepares a second train update: confirms the lock and passes the snapshot
    // check while the lease is still its own, then pauses right before committing.
    snap_a.train.cars.push(test_car(8, &"b".repeat(40)));
    let (fenced_key, legacy_key, stale_value) =
        train::prepare_write(&a, "alpha", &first, &mut snap_a)
            .await
            .unwrap();
    let rev_before = snap_a.revision();

    // Holder A's lease expires; successor B acquires the lock and installs its epoch,
    // without having written train state yet.
    let second = LandLock::acquire(&b, "alpha", "holder-b", Duration::from_secs(10))
        .await
        .unwrap();

    // Holder A resumes and attempts to commit: JetStream refuses it under the landing fence.
    let err = train::commit_fenced_write(&a, &first, &mut snap_a, &fenced_key, &stale_value)
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::LeaseLost(m) if m.contains("fenced") || m.contains("another holder")),
        "expected fenced LeaseLost, got {err:?}"
    );
    assert_eq!(snap_a.revision(), rev_before);
    // A subsequent attempt through `train::write` is also refused.
    assert!(matches!(
        train::write(&a, "alpha", &first, &mut snap_a).await,
        Err(Error::LeaseLost(_))
    ));
    // Neither `landing.alpha.t` nor the console mirror `train.alpha` changed.
    assert_eq!(
        train::read(&b, "alpha")
            .await
            .unwrap()
            .train
            .cars
            .iter()
            .map(|c| c.pr)
            .collect::<Vec<_>>(),
        [7]
    );
    let mirror: train::Train =
        serde_json::from_str(&b.state_get(&legacy_key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(mirror.cars.iter().map(|c| c.pr).collect::<Vec<_>>(), [7]);

    // Successor B reads the preserved state and advances the train cleanly.
    let mut snap_b = train::read(&b, "alpha").await.unwrap();
    snap_b.train.cars.push(test_car(9, &"c".repeat(40)));
    train::write(&b, "alpha", &second, &mut snap_b)
        .await
        .unwrap();
    assert_eq!(
        train::read(&b, "alpha")
            .await
            .unwrap()
            .train
            .cars
            .iter()
            .map(|c| c.pr)
            .collect::<Vec<_>>(),
        [7, 9]
    );
    let mirror: train::Train =
        serde_json::from_str(&b.state_get(&legacy_key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(mirror.cars.iter().map(|c| c.pr).collect::<Vec<_>>(), [7, 9]);

    first.release().await;
    second.release().await;
}

/// Pausing between committing `landing.<repo>.t` and mirroring `train.<repo>` cannot let
/// a superseded holder overwrite the console mirror after a successor takes the lease,
/// and a crash in that gap preserves the committed authoritative state for the successor.
#[tokio::test]
async fn a_former_holder_cannot_overwrite_the_train_mirror_and_crash_preserves_state() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let first = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "holder-a",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let mut snap_a = train::read(&a, "alpha").await.unwrap();
    snap_a.train.cars.push(test_car(7, HEAD));
    train::write(&a, "alpha", &first, &mut snap_a)
        .await
        .unwrap();

    // A commits car #8 to authoritative `landing.alpha.t`, then pauses before mirroring `train.alpha`.
    snap_a.train.cars.push(test_car(8, &"b".repeat(40)));
    let (fenced_key, legacy_key, value_a) = train::prepare_write(&a, "alpha", &first, &mut snap_a)
        .await
        .unwrap();
    train::commit_fenced_write(&a, &first, &mut snap_a, &fenced_key, &value_a)
        .await
        .unwrap();

    // Successor B takes the lease: it reads A's committed authoritative state `[7, 8]`
    // (not the lagging mirror `[7]`), advances to `[7, 8, 9]`, and mirrors `[7, 8, 9]`.
    let second = LandLock::acquire(&b, "alpha", "holder-b", Duration::from_secs(10))
        .await
        .unwrap();
    let mut snap_b = train::read(&b, "alpha").await.unwrap();
    assert_eq!(
        snap_b.train.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [7, 8]
    );
    snap_b.train.cars.push(test_car(9, &"c".repeat(40)));
    train::write(&b, "alpha", &second, &mut snap_b)
        .await
        .unwrap();

    // A resumes and tries to mirror its older `[7, 8]` to `train.alpha`: refused by the fence.
    let err = train::mirror_fenced_write(&a, &first, &legacy_key, &value_a)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::LeaseLost(_)), "{err:?}");
    let mirror: train::Train =
        serde_json::from_str(&b.state_get(&legacy_key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(
        mirror.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [7, 8, 9]
    );

    first.release().await;
    second.release().await;
}

/// Existing state stored in legacy `train.<repo>` before this change is preserved on read,
/// migrated to fenced `landing.<repo>.t` on write, fenced against a superseded holder during
/// migration, and never resurrected if `landing.<repo>.t` is later purged.
#[tokio::test]
async fn legacy_train_state_is_preserved_migrated_under_fence_and_rejects_stale_snapshots() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    a.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    let legacy = train::Train {
        cars: vec![test_car(7, HEAD)],
        pending: None,
        left: vec![],
        view: None,
    };
    let legacy_rev = a
        .state_put("train.alpha", &serde_json::to_string(&legacy).unwrap())
        .await
        .unwrap();
    assert!(
        a.state_get(&train::key("alpha").unwrap())
            .await
            .unwrap()
            .is_none()
    );

    // Read preserves legacy state and its revision; a second reader takes a stale copy.
    let mut stale_legacy = train::read(&b, "alpha").await.unwrap();
    assert_eq!(stale_legacy.revision(), legacy_rev);
    assert_eq!(stale_legacy.train.cars.len(), 1);
    assert_eq!(stale_legacy.train.cars[0].pr, 7);

    // Holder A prepares a migration write and pauses; successor B takes the lease first.
    let first = LandLock::acquire_every(
        &a,
        "lock.land.alpha",
        "holder-a",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let mut snap_a = train::read(&a, "alpha").await.unwrap();
    snap_a.train.cars.push(test_car(8, &"b".repeat(40)));
    let (fenced_key, legacy_key, value_a) = train::prepare_write(&a, "alpha", &first, &mut snap_a)
        .await
        .unwrap();

    let second = LandLock::acquire(&b, "alpha", "holder-b", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(matches!(
        train::commit_fenced_write(&a, &first, &mut snap_a, &fenced_key, &value_a).await,
        Err(Error::LeaseLost(_))
    ));
    assert!(b.state_get(&fenced_key).await.unwrap().is_none());

    // Successor B still sees the preserved legacy state and migrates it cleanly.
    let mut snap_b = train::read(&b, "alpha").await.unwrap();
    assert_eq!(
        snap_b.train.cars.iter().map(|c| c.pr).collect::<Vec<_>>(),
        [7]
    );
    snap_b.train.cars.push(test_car(9, &"c".repeat(40)));
    train::write(&b, "alpha", &second, &mut snap_b)
        .await
        .unwrap();
    assert!(b.state_get(&fenced_key).await.unwrap().is_some());
    assert_eq!(
        train::read(&b, "alpha")
            .await
            .unwrap()
            .train
            .cars
            .iter()
            .map(|c| c.pr)
            .collect::<Vec<_>>(),
        [7, 9]
    );
    let mirror: train::Train =
        serde_json::from_str(&b.state_get(&legacy_key).await.unwrap().unwrap().value).unwrap();
    assert_eq!(mirror.cars.iter().map(|c| c.pr).collect::<Vec<_>>(), [7, 9]);

    // A stale snapshot read from legacy `train.alpha` before migration is refused even
    // under a fresh lock.
    second.release().await;
    let third = LandLock::acquire(&b, "alpha", "holder-c", Duration::ZERO)
        .await
        .unwrap();
    assert!(
        train::write(&b, "alpha", &third, &mut stale_legacy)
            .await
            .is_err()
    );
    third.release().await;

    // Purging `landing.alpha.t` does not resurrect legacy `train.alpha`.
    b.state_del(&fenced_key).await.unwrap();
    let after_purge = train::read(&b, "alpha").await.unwrap();
    assert!(after_purge.train.cars.is_empty());
    assert!(after_purge.revision() > 0);

    // Unreadable `landing.alpha.t` fails closed and never falls back to legacy `train.alpha`.
    b.state_put(&fenced_key, "{").await.unwrap();
    let unreadable = train::read(&b, "alpha").await.err().unwrap();
    assert!(
        unreadable.to_string().contains("unreadable train state"),
        "{unreadable}"
    );
    first.release().await;
}

/// An out-of-band edit to `landing.<repo>.t` while the lock is held stops the holder's
/// fenced write (even after `prepare_write` already passed), and a dotted repository's
/// train key does not disturb its parent repository's fence.
#[tokio::test]
async fn out_of_band_train_edit_fences_holder_and_dotted_repo_is_isolated() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let lock_alpha = LandLock::acquire(&b, "alpha", "alpha-holder", Duration::ZERO)
        .await
        .unwrap();
    let lock_docs = LandLock::acquire(&b, "alpha.docs", "docs-holder", Duration::ZERO)
        .await
        .unwrap();

    // Writing `alpha.docs`'s train does not move `alpha`'s fence.
    let mut docs_snap = train::read(&b, "alpha.docs").await.unwrap();
    docs_snap.train.cars.push(test_car(11, HEAD));
    train::write(&b, "alpha.docs", &lock_docs, &mut docs_snap)
        .await
        .unwrap();

    let mut alpha_snap = train::read(&b, "alpha").await.unwrap();
    alpha_snap.train.cars.push(test_car(7, HEAD));
    train::write(&b, "alpha", &lock_alpha, &mut alpha_snap)
        .await
        .unwrap();

    // `write_under_fence` rejects keys inside `landing.<repo>.` and non-landing locks.
    assert!(matches!(
        lock_alpha
            .write_under_fence(&b, "landing.alpha.7", "{}")
            .await,
        Err(Error::Invalid(_))
    ));
    let non_landing = LandLock::acquire_named(&b, "lock.bot.alpha.7", "x", Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(
        non_landing.write_under_fence(&b, "train.alpha", "{}").await,
        Err(Error::Invalid(_))
    ));
    non_landing.release().await;

    // Prepare a write for `alpha`, then mutate `landing.alpha.t` out of band.
    alpha_snap.train.cars.push(test_car(8, &"b".repeat(40)));
    let (fenced_key, _, value) = train::prepare_write(&b, "alpha", &lock_alpha, &mut alpha_snap)
        .await
        .unwrap();
    b.state_put(&fenced_key, "{\"cars\":[],\"pending\":null,\"left\":[]}")
        .await
        .unwrap();
    let err = train::commit_fenced_write(&b, &lock_alpha, &mut alpha_snap, &fenced_key, &value)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::LeaseLost(_)), "{err:?}");

    // `alpha.docs`'s fence is unaffected.
    docs_snap.train.cars.push(test_car(12, &"c".repeat(40)));
    train::write(&b, "alpha.docs", &lock_docs, &mut docs_snap)
        .await
        .unwrap();

    lock_alpha.release().await;
    lock_docs.release().await;
}

#[tokio::test]
async fn worker_observed_idle_skips_non_yielded_left_while_dry_run_and_yielded_still_inspect() {
    use serde_json::json;
    let Some(r) = GateRig::start(false).await else {
        return;
    };
    let origin = r.seed.parent().unwrap().join("origin.git");
    let url = origin.to_str().unwrap();
    let s = &mut without_receipts(settings(), &["demo"]);
    s.repos = vec!["demo".into()];
    s.gates.get_mut("demo").unwrap().train = true;
    let now = hgl_ai_proto::utc_now_stamp();
    crate::store::put_latest(
        &r.b,
        crate::state::KEY_PRS,
        &format!("# read {now}\n# train-idle\tdemo\n"),
    )
    .await
    .unwrap();

    let left_only = serde_json::from_value::<Vec<train::Left>>(json!([{
        "pr": 181,
        "why": "failed gate",
        "at": "20261202T190000Z"
    }]))
    .unwrap();
    let lock = LandLock::acquire(&r.b, "demo", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&r.b, "demo").await.unwrap();
    snap.train.left = left_only;
    train::write(&r.b, "demo", &lock, &mut snap).await.unwrap();
    lock.release().await;

    let gh = FakeGh::default()
        .on("api graphql", r#"{"data":{"rateLimit":{"remaining":4900,"resetAt":"2100-01-01T00:00:00Z"},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}"#)
        .on("git/ref/heads/main", &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", r.m1));

    let worker = train::step(&gh, s, &r.b, "demo", url, false, None)
        .await
        .unwrap();
    assert!(worker.lines.is_empty());
    assert!(
        gh.calls().is_empty(),
        "worker observed_idle should skip GitHub for non-yielded left: {:?}",
        gh.calls()
    );

    let _dry = train::step(&gh, s, &r.b, "demo", url, true, None)
        .await
        .unwrap();
    assert!(
        !gh.calls().is_empty(),
        "dry_run should still inspect for status output"
    );

    let yielded_left = serde_json::from_value::<Vec<train::Left>>(json!([{
        "pr": 181,
        "why": "yielded",
        "at": "20261202T190000Z",
        "yielded": { "head": r.m1, "from": r.m1, "base": r.m1, "delegated": false }
    }]))
    .unwrap();
    let lock = LandLock::acquire(&r.b, "demo", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&r.b, "demo").await.unwrap();
    snap.train.left = yielded_left;
    train::write(&r.b, "demo", &lock, &mut snap).await.unwrap();
    lock.release().await;

    let gh_yielded = FakeGh::default()
        .on("api graphql", r#"{"data":{"rateLimit":{"remaining":4900,"resetAt":"2100-01-01T00:00:00Z"},"r0":{"pullRequests":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}"#)
        .on("git/ref/heads/main", &format!("{{\"object\":{{\"sha\":\"{}\"}}}}", r.m1));
    let _ = train::step(&gh_yielded, s, &r.b, "demo", url, false, None)
        .await
        .unwrap();
    assert!(
        !gh_yielded.calls().is_empty(),
        "yielded left must still be reconciled on worker passes"
    );
    r.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_defers_auto_land_block_and_pass_cache_deduplicates_without_skipping_signoff() {
    use crate::gate;
    use serde_json::json;

    let Some(r) = GateRig::start_with_slots(2).await else {
        return;
    };
    let repo = crate::tier::LANDING_REPO;
    hgl_ai_build::store::recipe_put(
        &r.b,
        &GATE_RECIPE.replace("\"demo\"", &format!("\"{repo}\"")),
        None,
    )
    .await
    .unwrap();
    let unresolved_head = commit_on(&r.seed, "unresolved", &r.m1, "u.txt", "u\n");
    let risk_head = commit_on(&r.seed, "risky", &r.m1, "r.txt", "r\n");
    let mut s = without_receipts(settings(), &[repo]);
    s.repos = vec![repo.into()];
    s.owner = "owner".into();
    s.note_authors = vec!["octo".into()];
    let rules = s.gates.get_mut(repo).unwrap();
    rules.train = true;
    rules.owner_bar = true;
    rules.checks.clear();
    rules.verdicts = vec![r.name.into()];

    let node = |number: u64, head: &str, secs: u64| {
        json!({
            "number": number, "headRefOid": head, "baseRefName": "main",
            "late": {"nodes": [{
                "author": {"login": "octo"},
                "body": format!("[codex] Ready: {repo}#{number} at {head}"),
                "createdAt": format!("2026-11-29T00:00:0{secs}Z")
            }]}
        })
    };
    let batch = json!({
        "data": {
            "rateLimit": {"remaining": 4900, "resetAt": "2100-01-01T00:00:00Z"},
            "r0": {"pullRequests": {"pageInfo": {"hasNextPage": false}, "nodes": [
                node(7, &r.head, 0),
                node(8, &unresolved_head, 1),
                node(9, &risk_head, 2),
            ]}}
        }
    });
    let full = s.full(repo);
    let pr = |number: u64, head: &str, branch: &str, labels: serde_json::Value| {
        json!({
            "number": number, "state": "open", "merged": false, "merge_commit_sha": null,
            "mergeable": true, "mergeable_state": "clean", "changed_files": 1,
            "labels": labels,
            "head": {"sha": head, "ref": branch, "repo": {"full_name": full}},
            "base": {"ref": "main", "sha": r.m1, "repo": {"full_name": full}},
            "draft": false
        })
        .to_string()
    };
    let open_prs = json!([
        {"number": 7, "state": "open", "head": {"sha": r.head}},
        {"number": 8, "state": "open", "head": {"sha": unresolved_head}},
        {"number": 9, "state": "open", "head": {"sha": risk_head}},
    ])
    .to_string();
    let approved = |head: &str| {
        fixture("comments-clean.json")
            .replace(HEAD, head)
            .replace(&HEAD[..9], &head[..9])
            .replace("\"octo\"", "\"owner\"")
    };
    let owner_signoff =
        json!([{"user":{"login":"owner"},"state":"APPROVED","commit_id":r.head}]).to_string();
    let no_threads = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}}"#;
    let one_unresolved = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{"id":"PRRT_train_2","isResolved":false}]}}}}}"#;
    let compare_for = |head: &str, files: serde_json::Value| {
        json!({
            "ahead_by": 1,
            "commits": [{"sha": head}],
            "files": files
        })
        .to_string()
    };
    let doc_files = json!([{"filename": "crates/gh/src/lib.rs", "status": "modified", "additions": 1, "deletions": 0}]);
    let issue_json = |number: u64, labels: serde_json::Value| {
        json!({
            "number": number,
            "labels": labels,
            "pull_request": {},
            "repository_url": format!("https://api.github.com/repos/{full}")
        })
        .to_string()
    };

    let gh = FakeGh::default()
        .on("query TrainReady", &batch.to_string())
        .on("closingIssuesReferences", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#)
        .on("pullRequest(number: 8", one_unresolved)
        .on("pullRequest(number:", no_threads)
        .on("pulls?state=open", &open_prs)
        .on("pulls/7/files", &doc_files.to_string())
        .on("pulls/8/files", "[]")
        .on("pulls/9/files", &doc_files.to_string())
        .on("pulls/7/reviews", &owner_signoff)
        .on("pulls/8/reviews", &owner_signoff)
        .on("pulls/9/reviews", &json!([{"user":{"login":"owner"},"state":"APPROVED","commit_id":risk_head}]).to_string())
        .on("issues/7/labels?", r#"[{"name":"tier-3"}]"#)
        .on("issues/8/labels?", r#"[{"name":"tier-3"}]"#)
        .on("issues/9/labels?", r#"[{"name":"tier-3"},{"name":"risk-high"}]"#)
        .on("issues/7/events?", "[]")
        .on("issues/8/events?", "[]")
        .on("issues/9/events?", "[]")
        .on("issues/7/comments?", &approved(&r.head))
        .on("issues/8/comments?", &approved(&unresolved_head))
        .on("issues/9/comments?", &approved(&risk_head))
        .on(&format!("repos/{full}/issues/7"), &issue_json(7, json!([{"name":"tier-3"}])))
        .on(&format!("repos/{full}/issues/8"), &issue_json(8, json!([{"name":"tier-3"}])))
        .on(&format!("repos/{full}/issues/9"), &issue_json(9, json!([{"name":"tier-3"},{"name":"risk-high"}])))
        .on("Accept: application/vnd.github.v3.diff", "")
        .on("pulls/7", &pr(7, &r.head, "feat-7", json!([{"name":"tier-3"}])))
        .on("pulls/8", &pr(8, &unresolved_head, "feat-8", json!([{"name":"tier-3"}])))
        .on("pulls/9", &pr(9, &risk_head, "feat-9", json!([{"name":"tier-3"},{"name":"risk-high"}])))
        .on("git/ref/heads/main", &json!({"object":{"sha":r.m1}}).to_string())
        .on(&format!("compare/{}...{}", r.m1, r.head), &compare_for(&r.head, doc_files.clone()))
        .on(&format!("compare/{}...{}", r.m1, unresolved_head), &compare_for(&unresolved_head, json!([])))
        .on(&format!("compare/{}...{}", r.m1, risk_head), &compare_for(&risk_head, doc_files))
        .on("compare/", r#"{"ahead_by":0,"commits":[],"files":[]}"#)
        .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
        .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
    let origin = r.seed.parent().unwrap().join("origin.git");
    let url = origin.to_str().unwrap();
    let builds = controller_builds();

    let lines = train::step(&gh, &s, &r.b, repo, url, false, Some(&builds))
        .await
        .unwrap()
        .lines;
    assert_eq!(lines, ["#7: entered train"]);
    assert!(
        !gh.calls()
            .iter()
            .any(|c| c.contains("issues/8/labels") || c.contains("issues/8/events")),
        "unresolved candidate #8 should not trigger Need::Tier or auto_land_block reads: {:?}",
        gh.calls()
    );
    let runs = hgl_ai_build::store::runs(&r.b, None, false, 5)
        .await
        .unwrap();
    assert_eq!(
        runs.len(),
        1,
        "risk-high #9 must never request a build: {runs:?}"
    );
    assert_eq!(runs[0].head.as_deref(), Some(r.head.as_str()));

    // Verify pass-cache deduplicated compare(main...unresolved) and pulls?state=open across candidates #7 and #9.
    let compare_8 = format!("compare/{}...{unresolved_head}", r.m1);
    let compare_8_count = gh.calls().iter().filter(|c| c.contains(&compare_8)).count();
    assert_eq!(
        compare_8_count,
        1,
        "PassCacheGh should deduplicate compare calls across stack checks: {:?}",
        gh.calls()
    );
    let open_count = gh
        .calls()
        .iter()
        .filter(|c| c.contains("pulls?state=open"))
        .count();
    assert_eq!(open_count, 1, "pulls?state=open should run once per pass");
    assert!(
        gate::has_carried_receipt(&gh, &s, &r.b, repo, 7, &r.head, &r.m1)
            .await
            .is_ok()
    );

    r.stop().await;
}

/// hgl-ai#762: a stacked car whose predecessor leaves fails to reset when the remote
/// rejects the push (simulated via pre-receive hook). Each failure records the classified
/// reason in `train.<repo>` without echoing untrusted text; after 3 consecutive failures
/// the train alerts the controller and asks the author seat to reset with a lease, then
/// recovers once the branch reaches the expected head.
#[tokio::test]
async fn stacked_car_failing_reset_records_classified_error_alerts_and_recovers_after_author_reset()
{
    let Some(h) = hub() else { return };
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let o = Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.path().join("none"))
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap().trim().into()
    };
    git(&["init", "-q", "--template=", "-b", "main"]);
    std::fs::write(dir.path().join("base"), "base\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let main_sha = git(&["rev-parse", "HEAD"]);

    // Car #1 (predecessor) changes a workflow file.
    git(&["switch", "-qc", "car1"]);
    std::fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    std::fs::write(dir.path().join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "car1 workflow"]);
    let ahead_sha = git(&["rev-parse", "HEAD"]);

    // Car #2 (stacked follower) starts from main, has its own commit, then receives a tool merge of car #1.
    git(&["switch", "-q", "main"]);
    git(&["switch", "-qc", "codex/q2-car2"]);
    std::fs::write(dir.path().join("own"), "own\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "car2 own"]);
    let own_sha = git(&["rev-parse", "HEAD"]);
    git(&["merge", "--no-ff", "-qm", "Train merge for #2", &ahead_sha]);
    let merged_sha = git(&["rev-parse", "HEAD"]);

    let remote = tempfile::tempdir().unwrap();
    let url = remote.path().to_str().unwrap();
    git(&["clone", "-q", "--bare", ".", url]);

    // Simulate GitHub rejecting the reset push due to missing `workflow` scope (with untrusted sentinel).
    let hook = remote.path().join("hooks/pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'refusing to allow a Personal Access Token to create or update workflow `.github/workflows/secret-ci.yml` without `workflow` scope' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let b = bus(&h).await;
    let repo = "alpha";
    let mut s = settings();
    s.repos = vec![repo.into()];
    s.gates.entry(repo.into()).or_default().train = true;
    let author_seat = Seat::new("w1").unwrap();
    b.tree_put(&hgl_ai_proto::TreeRecord {
        seat: author_seat.clone(),
        host: "h1".into(),
        task: hgl_ai_proto::TaskKey {
            repo: repo.into(),
            issue: 2,
        },
        review: false,
        path: format!("/w/w1/{repo}-2"),
        branch: Some("codex/q2-car2".into()),
        created_at: "20261202T180000Z".into(),
        size_bytes: 0,
        families: vec![hgl_ai_proto::Family::Kimi],
        class: None,
        class_seq: None,
        class_stream: None,
        created_stream: None,
        seq: Some(1),
        notes_stream: None,
        handoff_seq: None,
        assign_seq: None,
        assign_done_stream: None,
        assign_done_seq: None,
        sequence_start: None,
    })
    .await
    .unwrap();

    // Seed train with car #1 ahead of stacked car #2, then let car #1 leave on checks failure.
    let lock = LandLock::acquire(&b, repo, "seed", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, repo).await.unwrap();
    snap.train.cars = vec![
        train::Car {
            pr: 1,
            own: ahead_sha.clone(),
            ready_at: "2026-12-02T16:20:33+00:00".into(),
            head: ahead_sha.clone(),
            ahead: None,
            merge: None,
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        },
        train::Car {
            pr: 2,
            own: own_sha.clone(),
            ready_at: "2026-12-02T18:26:52+00:00".into(),
            head: merged_sha.clone(),
            ahead: Some(ahead_sha.clone()),
            merge: Some(train::MergeKind::Tool),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![train::ToolMerge {
                from: own_sha.clone(),
                ahead: ahead_sha.clone(),
                head: merged_sha.clone(),
            }],
        },
    ];
    train::write(&b, repo, &lock, &mut snap).await.unwrap();

    // Car #1 leaves on checks failure -> car #2 is marked rebuild = true.
    struct ChecksFailed;
    impl train::Inspect for ChecksFailed {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Failed(
                crate::gate::GateFailure::ChecksFailed,
            ))
        }
    }
    let pr_json = |number: u64, branch: &str, sha: &str| {
        serde_json::json!({
            "number": number,
            "state": "open",
            "merged": false,
            "merge_commit_sha": null,
            "mergeable": true,
            "mergeable_state": "clean",
            "head": {"sha": sha, "ref": branch, "repo": {"full_name": s.full(repo)}},
            "base": {"ref": "main"},
            "draft": false
        })
        .to_string()
    };
    let main_ref = serde_json::json!({"object": {"sha": main_sha}}).to_string();
    let leave_comment = format!(
        "[{}] Train: {repo}#1 at {ahead_sha} gate blocked (train revision {})",
        s.controller_runtime,
        snap.revision()
    );
    let comments_with_leave =
        serde_json::json!([{"user":{"login":s.note_authors[0]},"body":leave_comment}]).to_string();
    let gh_leave = FakeGh::default()
        .on("git/ref/heads/main", &main_ref)
        .on("pulls/1", &pr_json(1, "car1", &ahead_sha))
        .on("-X POST", "{}")
        .on("issues/1/comments", &comments_with_leave);
    train::leave_failed(&gh_leave, &s, &b, repo, &lock, &mut snap, 0, &ChecksFailed)
        .await
        .unwrap();
    assert_eq!(snap.train.cars.len(), 1);
    assert_eq!(snap.train.cars[0].pr, 2);
    assert!(snap.train.cars[0].rebuild);
    lock.release().await;

    // Drain the car #1 departure note from controller inbox so we only inspect #2's alerts.
    let controller_before = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
        .await
        .unwrap()
        .len();

    let empty_graphql = serde_json::json!({
        "data": {
            "rateLimit": {"cost": 1, "remaining": 4999, "resetAt": "2100-01-01T00:00:00Z", "limit": 5000},
            "r0": {"pullRequests": {"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}}}
        }
    })
    .to_string();
    let full = s.full(repo);
    let make_gh = |head_sha: &str| {
        let gh = FakeGh::default()
            .on("ClosingIssues", r#"{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}"#)
            .on("ReviewThreads", r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}"#)
            .on("api graphql", &empty_graphql)
            .on("git/ref/heads/main", &main_ref)
            .on("pulls/2/files", "[]")
            .on("pulls/2", &pr_json(2, "codex/q2-car2", head_sha))
            .on("issues/2/labels", "[]")
            .on("issues/2/events", "[]")
            .on("issues/2/comments", "[]")
            .on(
                "issues/2",
                &serde_json::json!({"number":2,"labels":[],"pull_request":{},"repository_url":format!("https://api.github.com/repos/{full}")}).to_string(),
            )
            .on("compare/", r#"{"ahead_by":0,"commits":[],"files":[]}"#)
            .on("/check-runs?", r#"{"total_count":0,"check_runs":[]}"#)
            .on("/status?", r#"{"total_count":0,"statuses":[]}"#);
        auto_land_fixture(gh, &full, &main_sha)
    };
    let gh_failing = make_gh(&merged_sha);

    // Failures 1 and 2: classified error recorded in landing.<repo>.t & train.<repo>, no alerts yet.
    for expected_failures in 1..=2 {
        let err = train::step(&gh_failing, &s, &b, repo, url, false, None)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "reset of #2 refused: workflow scope required"
        );
        assert!(!err.to_string().contains("secret"));

        let snap = train::read(&b, repo).await.unwrap();
        let pending = snap.train.pending.as_ref().expect("pending reset recorded");
        assert_eq!(pending.op, train::Operation::Reset);
        assert_eq!(pending.failures, expected_failures);
        assert_eq!(
            pending.last_error.as_deref(),
            Some("reset of #2 refused: workflow scope required")
        );
        assert!(pending.last_error_at.is_some());
        assert!(!pending.alerted);
        assert!(pending.reset_asked_of.is_none());

        // Mirror key `train.<repo>` must carry the same classified reason and failure count.
        let mirror: train::Train = serde_json::from_str(
            &b.state_get(&train::legacy_key(repo).unwrap())
                .await
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap();
        assert_eq!(mirror.pending.as_ref().unwrap().failures, expected_failures);
        assert_eq!(
            mirror.pending.as_ref().unwrap().last_error.as_deref(),
            Some("reset of #2 refused: workflow scope required")
        );

        let controller_notes = b
            .read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(controller_notes.len(), controller_before);
        let author_notes = b
            .read_notes(std::slice::from_ref(&author_seat), 1, 20, Duration::ZERO)
            .await
            .unwrap();
        assert!(author_notes.is_empty());
    }

    // Failure 3: alerts controller once AND asks author seat w1 to reset with a lease.
    let err = train::step(&gh_failing, &s, &b, repo, url, false, None)
        .await
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "reset of #2 refused: workflow scope required"
    );
    let snap = train::read(&b, repo).await.unwrap();
    let pending = snap.train.pending.as_ref().unwrap();
    assert_eq!(pending.failures, 3);
    assert!(pending.alerted);
    assert_eq!(pending.reset_asked_of.as_ref(), Some(&author_seat));

    let controller_notes = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(controller_notes.len(), controller_before + 1);
    let alert_body = &controller_notes.last().unwrap().note.body;
    assert!(
        alert_body.contains("reset of #2 refused: workflow scope required")
            && alert_body.contains("3 consecutive times")
            && alert_body.contains("w1"),
        "unexpected controller alert: {alert_body}"
    );
    assert!(!alert_body.contains("secret"));

    let author_notes = b
        .read_notes(std::slice::from_ref(&author_seat), 1, 20, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(author_notes.len(), 1);
    let ask_note = &author_notes[0].note;
    assert_eq!(ask_note.kind, hgl_ai_proto::Kind::Note);
    assert_eq!(ask_note.issue, 2);
    assert!(
        ask_note.body.contains(&format!(
            "--force-with-lease=refs/heads/codex/q2-car2:{merged_sha}"
        )) && ask_note.body.contains(&own_sha)
            && ask_note
                .body
                .contains("reset of #2 refused: workflow scope required"),
        "unexpected author reset note: {}",
        ask_note.body
    );
    assert!(!ask_note.body.contains("secret"));

    // Status surfaces the classified reason and recovery state.
    let status_lines = train::status(&gh_failing, &s, &b, repo).await.unwrap();
    assert!(
        status_lines
            .iter()
            .any(|l| l.contains("workflow scope required") && l.contains("asked w1 to reset")),
        "unexpected status: {status_lines:?}"
    );

    // Step 4 while author has not yet pushed: waits cleanly without duplicating notes or hammering git push.
    let waiting = train::step(&gh_failing, &s, &b, repo, url, false, None)
        .await
        .unwrap();
    assert!(
        waiting
            .lines
            .iter()
            .any(|l| l.contains("waiting for w1 to reset branch")),
        "unexpected wait lines: {:?}",
        waiting.lines
    );
    assert_eq!(
        b.read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
            .await
            .unwrap()
            .len(),
        controller_before + 1
    );
    assert_eq!(
        b.read_notes(std::slice::from_ref(&author_seat), 1, 20, Duration::ZERO)
            .await
            .unwrap()
            .len(),
        1
    );

    // Author resets the branch with the requested lease (remove hook to simulate author token).
    std::fs::remove_file(&hook).unwrap();
    git(&[
        "push",
        "-q",
        &format!("--force-with-lease=refs/heads/codex/q2-car2:{merged_sha}"),
        url,
        &format!("{own_sha}:refs/heads/codex/q2-car2"),
    ]);

    // Step 5 once GitHub shows the branch at own_sha: pending reset settles and rebuild clears.
    let gh_recovered = make_gh(&own_sha);
    train::step(&gh_recovered, &s, &b, repo, url, false, None)
        .await
        .unwrap();
    let recovered = train::read(&b, repo).await.unwrap();
    assert!(recovered.train.pending.is_none());
    assert_eq!(recovered.train.cars.len(), 1);
    assert_eq!(recovered.train.cars[0].head, own_sha);
    assert!(!recovered.train.cars[0].rebuild);
    assert!(recovered.train.cars[0].tool_merges.is_empty());
    assert!(recovered.train.cars[0].ahead.is_none());
}

/// hgl-ai#762 (PC-10 restart + non-reset pending op): a crash after sending the failure
/// alert and before committing `alerted: true` never sends a duplicate alert on restart,
/// and non-reset pending operations also alert the controller after 3 consecutive failures.
#[tokio::test]
async fn pending_failure_alert_is_idempotent_across_restart_and_covers_non_reset_ops() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let repo = "alpha";
    let mut s = settings();
    s.repos = vec![repo.into()];
    s.gates.entry(repo.into()).or_default().train = true;
    let from = "a".repeat(40);
    let to = "b".repeat(40);

    let lock = LandLock::acquire(&b, repo, "seed", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = train::read(&b, repo).await.unwrap();
    snap.train.cars.push(train::Car {
        pr: 9,
        own: from.clone(),
        ready_at: "2026-12-02T00:00:00Z".into(),
        head: from.clone(),
        ahead: None,
        merge: None,
        asked: None,
        asked_at: None,
        waiting_on: None,
        delegated: false,
        yielded_at: None,
        review_asked: None,
        rebuild: false,
        unproven: false,
        tool_merges: vec![],
    });
    snap.train.pending = Some(train::Pending {
        op: train::Operation::Merge,
        pr: 9,
        from: from.clone(),
        to: to.clone(),
        notes: vec![],
        result: None,
        tree: Some("c".repeat(40)),
        at: Some("2026-12-02T00:00:00Z".into()),
        refused: false,
        failures: 0,
        last_error: None,
        last_error_at: None,
        alerted: false,
        reset_asked_of: None,
    });
    train::write(&b, repo, &lock, &mut snap).await.unwrap();

    // Force `pulls/9` to fail with a GitHub API error carrying untrusted text.
    let gh = FakeGh::default().fail("pulls/9", "HTTP 500 secret-github-body");
    for expected in 1..=3 {
        let err = train::resume(&gh, &s, &b, repo, &lock, &mut snap, "unused")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "merge of #9 refused: GitHub API request failed"
        );
        assert!(!err.to_string().contains("secret"));
        assert_eq!(snap.train.pending.as_ref().unwrap().failures, expected);
    }
    assert!(snap.train.pending.as_ref().unwrap().alerted);
    let notes = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0]
            .note
            .body
            .contains("merge of #9 refused: GitHub API request failed")
    );

    // Simulate a crash before `alerted: true` was persisted and retry: no duplicate alert.
    snap.train.pending.as_mut().unwrap().alerted = false;
    snap.train.pending.as_mut().unwrap().failures = 2;
    train::write(&b, repo, &lock, &mut snap).await.unwrap();
    let _ = train::resume(&gh, &s, &b, repo, &lock, &mut snap, "unused")
        .await
        .unwrap_err();
    assert!(snap.train.pending.as_ref().unwrap().alerted);
    let notes_after = b
        .read_notes(std::slice::from_ref(&s.controller), 1, 20, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        notes_after.len(),
        1,
        "alert must not duplicate after restart"
    );
    lock.release().await;
}

/// PR #1957 finding 4 (r23): an author-merged car removed for `BuildFailed` or
/// `BuildNotRun` while its Trial E merge-only review was deferred must fulfill the
/// merge-only review obligation via `Operation::Review` before leaving.
#[tokio::test]
async fn failed_author_merged_car_requests_merge_only_review_before_leaving() {
    use hgl_ai_proto::{
        Family, HostRecord, Kind, Note, ReviewReceipt, Role, Runtime, SeatRecord, Verdict,
        utc_now_stamp,
    };
    for failure in [
        crate::gate::GateFailure::BuildFailed,
        crate::gate::GateFailure::BuildNotRun,
    ] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        register_pr_author(&b, "alpha").await;
        crate::authors::record(&b, "alpha", 980, [980], [Family::Kimi])
            .await
            .unwrap();
        crate::authors::record(&b, "alpha", 7, [980], [Family::Kimi])
            .await
            .unwrap();

        let source = tempfile::tempdir().unwrap();
        let path = source.path();
        let original: String = (1..=40).map(|i| format!("line {i}\n")).collect();
        git(path, &["init", "--quiet", "--template=", "-b", "main"]);
        std::fs::write(path.join("code"), &original).unwrap();
        git(path, &["add", "code"]);
        git(path, &["commit", "-qm", "base"]);
        let base = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "-c", "car", &base]);
        std::fs::write(path.join("code"), original.replace("line 10", "pr")).unwrap();
        git(path, &["commit", "-qam", "pr"]);
        let own = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "main"]);
        std::fs::write(path.join("code"), original.replace("line 30", "main")).unwrap();
        git(path, &["commit", "-qam", "main"]);
        let main = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "car"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        let head = git(path, &["rev-parse", "HEAD"]);

        let s = settings();
        let mut receipt: ReviewReceipt = serde_json::from_str(&fixture("receipt.json")).unwrap();
        receipt.repo = "alpha".into();
        receipt.head.clone_from(&own);
        receipt.main.clone_from(&base);
        receipt.family = Family::Claude;
        receipt.verdict = Verdict::Clean;
        let reviewer = receipt.reviewer.clone();
        b.host_put(&HostRecord {
            host: "test".into(),
            policy: Default::default(),
            power: Default::default(),
            min_free_gb: None,
            free_measured: false,
            seats: vec![SeatRecord {
                profile: None,
                seat: reviewer.clone(),
                role: Role::Reviewer,
                runtime: Runtime::Agy,
                family: Family::Claude,
                model: receipt.model.clone(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 64,
            work_root_free_gb: 200,
            bridge: None,
            accounts_capable: false,
            updated_at: utc_now_stamp(),
            seat_builds: None,
        })
        .await
        .unwrap();
        let mut rnote = Note::new(
            reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        rnote.repo = Some("alpha".into());
        rnote.issue = 7;
        rnote.head = Some(own.clone());
        let seq = b.send(&rnote).await.unwrap().seq;

        let fx = super::forgejo::gate(&s, "alpha");
        let s = fx.s.clone();
        fx.api.set(|r| {
            r.main = main.clone();
            let pr = r.pull(7, &head);
            pr.branch = Some("car".into());
            pr.base = Some(main.clone());
        });

        struct FailedInspect(crate::gate::GateFailure);
        impl train::Inspect for FailedInspect {
            async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
                Ok(train::CarGate::Failed(self.0))
            }
            async fn receipt_carries(&self, _: &train::Car, _: &str) -> crate::Result<bool> {
                Ok(false)
            }
        }
        let inspector = FailedInspect(failure);
        let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        snap.train.cars.push(train::Car {
            pr: 7,
            own: own.clone(),
            head: head.clone(),
            merge: Some(train::MergeKind::Author),
            ready_at: "20261129T000000Z".into(),
            ahead: Some(main.clone()),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();

        let dry = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                true,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(dry, ["#7: would request merge-only review"]);
        assert_eq!(snap.train.cars.len(), 1);

        let pass1 = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(pass1, ["#7: requested merge-only review"]);
        assert_eq!(snap.train.cars.len(), 1);
        assert_eq!(
            snap.train.cars[0].review_asked.as_deref(),
            Some(head.as_str())
        );
        let reviews = b
            .read_page(std::slice::from_ref(&reviewer), seq, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(
            reviews.len(),
            1,
            "expected durable merge-only review: {reviews:?}"
        );
        assert_eq!(reviews[0].note.kind, Kind::Review);
        assert_eq!(reviews[0].note.head.as_deref(), Some(head.as_str()));

        let pass2 = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(pass2, ["#7: left after gate failure"]);
        assert!(snap.train.cars.is_empty());
        lock.release().await;
    }
}

#[tokio::test]
async fn failed_author_merged_car_across_compatible_advance_requests_review_before_leaving() {
    use hgl_ai_proto::{
        Family, HostRecord, Kind, Note, ReviewReceipt, Role, Runtime, SeatRecord, Verdict,
        utc_now_stamp,
    };
    for failure in [
        crate::gate::GateFailure::BuildFailed,
        crate::gate::GateFailure::BuildNotRun,
    ] {
        let Some(hub) = hub() else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "--quiet", "--template=", "-b", "main"]);
        std::fs::write(path.join("code"), "base\n").unwrap();
        git(path, &["add", "code"]);
        git(path, &["commit", "-qm", "base"]);
        let base = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "-c", "car", &base]);
        std::fs::write(path.join("code"), "base\npr\n").unwrap();
        git(path, &["commit", "-qam", "pr"]);
        let own = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "main"]);
        std::fs::write(path.join("main1"), "m1\n").unwrap();
        git(path, &["add", "main1"]);
        git(path, &["commit", "-qm", "m1"]);
        let main1 = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "car"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        let head = git(path, &["rev-parse", "HEAD"]);

        // Compatible advance of main outside `car`'s history (`predict_position` -> `Clean`).
        git(path, &["switch", "main"]);
        std::fs::write(path.join("main2"), "m2\n").unwrap();
        git(path, &["add", "main2"]);
        git(path, &["commit", "-qm", "m2"]);
        let main2 = git(path, &["rev-parse", "HEAD"]);

        let b = bus(&hub).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        // Train is the only automatic reviewer (`review_pools` is empty).
        s.review_pools.clear();
        s.gates.entry("alpha".into()).or_default().train = true;
        register_pr_author(&b, "alpha").await;
        crate::authors::record(&b, "alpha", 7, [1], [Family::Kimi])
            .await
            .unwrap();
        let reviewer = Seat::new("r1").unwrap();
        let mut receipt: ReviewReceipt =
            serde_json::from_str(&fixture("receipt.json").replace(HEAD, &own)).unwrap();
        receipt.repo = "alpha".into();
        receipt.head.clone_from(&own);
        receipt.main.clone_from(&base);
        receipt.family = Family::Claude;
        receipt.reviewer = reviewer.clone();
        receipt.model = "claude-test".into();
        receipt.verdict = Verdict::Clean;
        b.host_put(&HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: "test".into(),
            seats: vec![SeatRecord {
                profile: None,
                seat: reviewer.clone(),
                role: Role::Reviewer,
                runtime: Runtime::Agy,
                family: Family::Claude,
                model: "claude-test".into(),
                effort: None,
                turn: None,
                held: None,
                activity: None,
            }],
            memcap_gb: 64,
            work_root_free_gb: 200,
            min_free_gb: None,
            free_measured: false,
            bridge: None,
            accounts_capable: false,
            updated_at: utc_now_stamp(),
            seat_builds: None,
        })
        .await
        .unwrap();
        let mut rnote = Note::new(
            reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        rnote.repo = Some("alpha".into());
        rnote.issue = 7;
        rnote.head = Some(own.clone());
        let seq = b.send(&rnote).await.unwrap().seq;

        let fx = super::forgejo::gate(&s, "alpha");
        let s = fx.s.clone();
        fx.api.set(|r| {
            r.main = main2.clone();
            let pr = r.pull(7, &head);
            pr.branch = Some("car".into());
            pr.base = Some(main2.clone());
        });

        struct FailedInspect(crate::gate::GateFailure);
        impl train::Inspect for FailedInspect {
            async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
                Ok(train::CarGate::Failed(self.0))
            }
            async fn receipt_carries(&self, _: &train::Car, _: &str) -> crate::Result<bool> {
                Ok(false)
            }
        }
        let inspector = FailedInspect(failure);
        let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        snap.train.cars.push(train::Car {
            pr: 7,
            own: own.clone(),
            head: head.clone(),
            merge: Some(train::MergeKind::Author),
            ready_at: "20261129T000000Z".into(),
            ahead: Some(main1.clone()),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();

        let dry = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                true,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(dry, ["#7: would request merge-only review"]);
        assert_eq!(snap.train.cars.len(), 1);

        let pass1 = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(pass1, ["#7: requested merge-only review"]);
        assert_eq!(snap.train.cars.len(), 1);
        assert_eq!(
            snap.train.cars[0].review_asked.as_deref(),
            Some(head.as_str())
        );
        let reviews = b
            .read_page(std::slice::from_ref(&reviewer), seq, 20)
            .await
            .unwrap()
            .0;
        assert_eq!(
            reviews.len(),
            1,
            "expected durable merge-only review across compatible advance: {reviews:?}"
        );
        assert_eq!(reviews[0].note.kind, Kind::Review);
        assert_eq!(reviews[0].note.head.as_deref(), Some(head.as_str()));

        let pass2 = fx
            .run(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            ))
            .await
            .unwrap()
            .lines;
        assert_eq!(pass2, ["#7: left after gate failure"]);
        assert!(snap.train.cars.is_empty());
        assert_eq!(
            b.read_page(std::slice::from_ref(&reviewer), seq, 20)
                .await
                .unwrap()
                .0
                .len(),
            1,
            "deferred review must be requested once before leaving"
        );
        lock.release().await;
    }
}

/// PR #1957 round 3 P2: when the original reviewer goes offline (absent from live host
/// records), `request_review` preserves the obligation with a durable controller handoff
/// (`Operation::Review`, PC-10 across a restart) and then lets the failed car leave.
#[tokio::test]
async fn offline_reviewer_author_merged_car_across_compatible_advance_hands_off_and_leaves() {
    use hgl_ai_proto::{Kind, Note, ReviewReceipt, Verdict};
    for failure in [
        crate::gate::GateFailure::BuildFailed,
        crate::gate::GateFailure::BuildNotRun,
    ] {
        let Some(hub) = hub() else { return };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "--quiet", "--template=", "-b", "main"]);
        std::fs::write(path.join("code"), "base\n").unwrap();
        git(path, &["add", "code"]);
        git(path, &["commit", "-qm", "base"]);
        let base = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "-c", "car", &base]);
        std::fs::write(path.join("code"), "base\npr\n").unwrap();
        git(path, &["commit", "-qam", "pr"]);
        let own = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "main"]);
        std::fs::write(path.join("main1"), "m1\n").unwrap();
        git(path, &["add", "main1"]);
        git(path, &["commit", "-qm", "m1"]);
        let main1 = git(path, &["rev-parse", "HEAD"]);

        git(path, &["switch", "car"]);
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
        let head = git(path, &["rev-parse", "HEAD"]);

        // Compatible advance of main outside `car`'s history (`predict_position` -> `Clean`).
        git(path, &["switch", "main"]);
        std::fs::write(path.join("main2"), "m2\n").unwrap();
        git(path, &["add", "main2"]);
        git(path, &["commit", "-qm", "m2"]);
        let main2 = git(path, &["rev-parse", "HEAD"]);

        let b = bus(&hub).await;
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.review_pools.clear();
        s.gates.entry("alpha".into()).or_default().train = true;
        register_pr_author(&b, "alpha").await;
        crate::authors::record(&b, "alpha", 7, [1], [hgl_ai_proto::Family::Kimi])
            .await
            .unwrap();
        // Original reviewer has a valid independent clean receipt at `own`, then goes offline
        // (no live HostRecord for `r1`).
        let reviewer = Seat::new("r1").unwrap();
        let mut receipt: ReviewReceipt =
            serde_json::from_str(&fixture("receipt.json").replace(HEAD, &own)).unwrap();
        receipt.repo = "alpha".into();
        receipt.head.clone_from(&own);
        receipt.main.clone_from(&base);
        receipt.family = hgl_ai_proto::Family::Claude;
        receipt.reviewer = reviewer.clone();
        receipt.model = "claude-test".into();
        receipt.verdict = Verdict::Clean;
        let mut rnote = Note::new(
            reviewer,
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&receipt).unwrap(),
        );
        rnote.repo = Some("alpha".into());
        rnote.issue = 7;
        rnote.head = Some(own.clone());
        let seq = b.send(&rnote).await.unwrap().seq;

        let fx = super::forgejo::gate(&s, "alpha");
        let s = fx.s.clone();
        fx.api.set(|r| {
            r.main = main2.clone();
            let pr = r.pull(7, &head);
            pr.branch = Some("car".into());
            pr.base = Some(main2.clone());
        });

        struct FailedInspect(crate::gate::GateFailure);
        impl train::Inspect for FailedInspect {
            async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
                Ok(train::CarGate::Failed(self.0))
            }
            async fn receipt_carries(&self, _: &train::Car, _: &str) -> crate::Result<bool> {
                Ok(false)
            }
        }
        let inspector = FailedInspect(failure);
        let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
            .await
            .unwrap();
        let mut snap = train::read(&b, "alpha").await.unwrap();
        snap.train.cars.push(train::Car {
            pr: 7,
            own: own.clone(),
            head: head.clone(),
            merge: Some(train::MergeKind::Author),
            ready_at: "20261129T000000Z".into(),
            ahead: Some(main1.clone()),
            asked: None,
            asked_at: None,
            waiting_on: None,
            delegated: false,
            yielded_at: None,
            review_asked: None,
            rebuild: false,
            unproven: false,
            tool_merges: vec![],
        });
        train::write(&b, "alpha", &lock, &mut snap).await.unwrap();

        let dry = fx
            .run(Box::pin(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                true,
            )))
            .await
            .unwrap()
            .lines;
        assert_eq!(dry, ["#7: would request merge-only review"]);
        assert_eq!(snap.train.cars.len(), 1);

        // Interrupt after persisting Operation::Review pending intent, before delivery (PC-10).
        let pull_calls = fx
            .api
            .calls()
            .into_iter()
            .filter(|c| c.method == crate::forge::http::Method::Get && c.path.ends_with("/pulls/7"))
            .count();
        fx.api.on(
            crate::forge::http::Method::Get,
            "pulls/7",
            pull_calls + 3,
            crate::testutil::forgejo::Hook::Fail(crate::forge::http::Reply::new(
                502,
                "interrupted before handoff delivery",
            )),
        );
        let first_err = fx
            .run(Box::pin(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut snap,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            )))
            .await;
        assert!(
            first_err.is_err(),
            "expected simulated crash before handoff delivery: {first_err:?}, calls={:?}",
            fx.api.calls()
        );
        let saved = train::read(&b, "alpha").await.unwrap();
        let pending = saved
            .train
            .pending
            .as_ref()
            .expect("durable Operation::Review");
        assert_eq!(pending.op, train::Operation::Review);
        assert_eq!(pending.notes.len(), 1);
        assert_eq!(pending.notes[0].recipient, s.controller);
        assert!(
            pending.notes[0]
                .body
                .contains("Review handoff: alpha#7 at ")
        );
        assert!(saved.train.cars[0].review_asked.is_none());

        // Simulate restart by reloading train state and stepping again: settles durable handoff.
        let mut restarted = train::read(&b, "alpha").await.unwrap();
        let resumed = fx
            .run(Box::pin(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut restarted,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            )))
            .await
            .unwrap()
            .lines;
        assert_eq!(resumed, ["#7: settled or waiting for pending Review"]);
        assert_eq!(restarted.train.cars.len(), 1);
        assert!(restarted.train.pending.is_none());
        assert_eq!(
            restarted.train.cars[0].review_asked.as_deref(),
            Some(head.as_str())
        );
        let handoffs: Vec<_> = b
            .read_page(std::slice::from_ref(&s.controller), seq, 20)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|n| {
                n.note.kind == Kind::Note
                    && n.note.head.as_deref() == Some(head.as_str())
                    && n.note.body.contains("Review handoff: alpha#7 at ")
            })
            .collect();
        assert_eq!(
            handoffs.len(),
            1,
            "controller handoff sent once: {handoffs:?}"
        );
        assert!(
            handoffs[0]
                .note
                .body
                .contains(&format!("route a full review at {head}")),
            "replacement reviewer handoff must request a full round-1 review: {}",
            handoffs[0].note.body
        );
        assert!(
            !handoffs[0].note.body.contains("route a merge-only review"),
            "replacement reviewer handoff must not request a merge-only review: {}",
            handoffs[0].note.body
        );

        // Next pass sees recorded review obligation and lets the failed car leave cleanly.
        let left = fx
            .run(Box::pin(train::step_existing(
                &fx.gh,
                &s,
                &b,
                "alpha",
                &lock,
                &mut restarted,
                &inspector,
                &[],
                path.to_str().unwrap(),
                false,
            )))
            .await
            .unwrap()
            .lines;
        assert_eq!(left, ["#7: left after gate failure"]);
        assert!(restarted.train.cars.is_empty());
        assert_eq!(
            b.read_page(std::slice::from_ref(&s.controller), seq, 20)
                .await
                .unwrap()
                .0
                .into_iter()
                .filter(|n| n.note.body.contains("Review handoff: alpha#7 at "))
                .count(),
            1
        );
        lock.release().await;
    }
}

#[tokio::test]
async fn moved_gpt_car_hands_off_for_fresh_neon_selection_after_sol_fallback() {
    moved_gpt_review("fresh").await;
}

#[tokio::test]
async fn moved_gpt_car_ignores_a_contributors_request_and_receipt() {
    moved_gpt_review("contributor request").await;
    moved_gpt_review("contributor receipt").await;
}

#[tokio::test]
async fn moved_gpt_car_recovers_delivered_and_replaces_unsent_legacy_requests() {
    moved_gpt_review("delivered").await;
    moved_gpt_review("unsent").await;
}

#[tokio::test]
async fn moved_gpt_car_refreshes_only_unsent_legacy_handoffs() {
    moved_gpt_review("handoff delivered").await;
    moved_gpt_review("handoff unsent").await;
}

#[tokio::test]
async fn moved_gpt_car_drops_pending_handoff_after_coordinator_delivery() {
    moved_gpt_review("handoff concurrent").await;
}

#[tokio::test]
async fn moved_gpt_car_renews_an_answered_request_after_main_moves() {
    moved_gpt_review("stale").await;
    moved_gpt_review("sleeping").await;
}

#[tokio::test]
async fn moved_gpt_car_renews_when_an_answer_loses_its_live_binding() {
    for case in [
        "shared effort",
        "shared model",
        "pinned effort",
        "pinned model",
    ] {
        Box::pin(moved_gpt_review(case)).await;
    }
}

#[tokio::test]
async fn moved_gpt_car_only_honors_identity_consistent_direct_findings() {
    for case in ["direct finding", "direct mismatched finding"] {
        Box::pin(moved_gpt_review(case)).await;
    }
}

#[tokio::test]
async fn moved_gpt_car_preserves_verified_independent_direct_coverage() {
    for case in ["direct", "direct wrong key", "direct contributor"] {
        Box::pin(moved_gpt_review(case)).await;
    }
}

#[tokio::test]
async fn moved_gpt_car_renews_a_resolved_objection_once_per_assigned_turn() {
    Box::pin(renew_assigned_turn(false)).await;
}

#[tokio::test]
async fn moved_gpt_car_requires_the_assigned_revision_for_legacy_handoff_completion() {
    Box::pin(renew_assigned_turn(true)).await;
}

async fn renew_assigned_turn(legacy: bool) {
    use crate::gate::policy::{StageReviewers, VerifiedReviews};
    use hgl_ai_proto::{Family, Role, Verdict};

    let (hub, bus) = review_hub().await;
    let fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    let mut s = fx.s.clone();
    authorize_review_hub(&hub, &bus, &mut s);
    s.gates
        .entry("alpha".into())
        .or_default()
        .reviewer_keys
        .insert("r1".into(), bus.nkey_public().unwrap());
    let head = "b".repeat(40);
    let main = "a".repeat(40);
    fx.api.set(|r| {
        r.commit(&"c".repeat(40), &main);
        r.main.clone_from(&main);
        r.pull(7, &head);
    });
    register_author(&bus, "alpha", Family::Gpt).await;
    crate::authors::record(&bus, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let first = "gpt-6.2-sol";
    let next = "gpt-6.3-sol";
    review_host(&bus, &[("r1", "reviewer", "gpt", first)]).await;
    let mut body = state::parse_receipt(&fixture("receipt.json")).unwrap();
    body.family = Family::Gpt;
    body.head.clone_from(&head);
    let reply = |verdict, revision: &str, model: &str, stamp: &str| {
        let mut r = body.clone();
        r.verdict = verdict;
        r.main = revision.into();
        r.model = model.into();
        let mut n = Note::new(
            r.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        n.head = Some(head.clone());
        n.receipt_identity = Some((Role::Reviewer, "gpt".into(), stamp.into()));
        n
    };
    let lock = LandLock::acquire(&bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&bus, "alpha").await.unwrap();
    let mut car = test_car(7, &head);
    car.own = HEAD.into();
    car.merge = Some(train::MergeKind::Author);
    car.review_asked = Some(head.clone());
    snapshot.train.cars.push(car.clone());
    train::write(&bus, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let renew = async |revision: &str| {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
            train::stale_answer(
                &forge,
                &bus,
                &s,
                "alpha",
                &car,
                (revision, revision),
                &mut train::CarGate::Wait,
            )
            .await
            .unwrap()
        })
        .await
    };
    let proof = async |seq| {
        VerifiedReviews::read(
            &bus,
            &s,
            "alpha",
            7,
            (&head, &main),
            std::iter::once((seq, "r1")),
        )
        .await
        .unwrap()
        .is_some()
    };
    let request = async || {
        let mut saved = train::read(&bus, "alpha").await.unwrap();
        fx.run(train::request_review(
            &fx.gh, &s, &bus, "alpha", &lock, &mut saved, 0,
        ))
        .await
        .unwrap();
    };
    bus.send(&reply(Verdict::Findings, &main, first, first))
        .await
        .unwrap();
    assert!(!renew(&main).await);
    bus.send(&reply(Verdict::Clean, &main, first, next))
        .await
        .unwrap();
    assert!(!renew(&main).await);
    let clean = bus
        .send(&reply(Verdict::Clean, &main, first, first))
        .await
        .unwrap()
        .seq;
    assert!(proof(clean).await);
    assert!(!renew(&main).await);
    review_host(&bus, &[("r1", "reviewer", "gpt", next)]).await;
    assert!(!proof(clean).await);
    assert!(renew(&main).await);
    request().await;

    // Neither a stale direct original nor a conflicting current stamp
    // completes the newly published handoff.
    let old = "d".repeat(40);
    let stale = bus
        .send(&reply(Verdict::Clean, &old, next, next))
        .await
        .unwrap()
        .seq;
    assert!(!renew(&main).await);
    request().await;
    bus.send(&reply(Verdict::Clean, &main, next, first))
        .await
        .unwrap();
    assert!(!renew(&main).await);
    request().await;
    let hosts = bus.hosts().await.unwrap();
    let reviewers = StageReviewers {
        settings: &s,
        hosts: &hosts,
        bus: Some(&bus),
        repo: "alpha",
    };
    let turns = reviewers
        .requests(
            &bus,
            7,
            &head,
            &Default::default(),
            &crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap(),
            &mut Some(main.clone()),
        )
        .await
        .unwrap();
    assert_eq!(turns.answered, stale);
    assert!(turns.train_waiting());
    let notes = bus
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap()
        .0;
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.contains("Review handoff:"))
            .count(),
        1
    );

    let mut ask = Note::new(
        s.controller.clone(),
        body.reviewer.clone(),
        Kind::Review,
        "renew",
    );
    ask.repo = Some("alpha".into());
    ask.issue = 7;
    ask.head = Some(head.clone());
    crate::routing::stamp_review(&bus, &s, &mut ask)
        .await
        .unwrap();
    let assigned = bus.send(&ask).await.unwrap().seq;
    let older = "e".repeat(40);
    bus.send(&reply(Verdict::Clean, &older, next, next))
        .await
        .unwrap();
    assert!(!renew(&main).await);
    request().await;
    let notes = bus
        .read_page(std::slice::from_ref(&s.controller), 1, 100)
        .await
        .unwrap()
        .0;
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.note.body.contains("Review handoff:"))
            .count(),
        1
    );
    let pending = reviewers
        .requests(
            &bus,
            7,
            &head,
            &Default::default(),
            &crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap(),
            &mut Some(main.clone()),
        )
        .await
        .unwrap();
    assert!(pending.blocked() && pending.train_waiting());
    let mut fresh = reply(Verdict::Clean, &main, next, next);
    if legacy {
        fresh.receipt_identity = None;
        let mut empty = fresh.clone();
        let mut statement = state::parse_receipt(&empty.body).unwrap();
        statement.evidence.clear();
        empty.body = serde_json::to_string(&statement).unwrap();
        let missing = bus.send(&empty).await.unwrap().seq;
        assert!(!proof(missing).await);
        assert!(!renew(&main).await);
    } else {
        fresh.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
            owner_approval: None,
            stream: Some(bus.notes_tail().await.unwrap().0),
            request: assigned,
            base: "origin/main".into(),
            main: main.clone(),
        }));
    }
    let seq = bus.send(&fresh).await.unwrap().seq;
    assert!(proof(seq).await);
    assert!(!renew(&main).await);
    assert!(renew(&"c".repeat(40)).await);
    bus.send(&reply(Verdict::Findings, &main, next, next))
        .await
        .unwrap();
    assert!(!renew(&"c".repeat(40)).await);
    lock.release().await;
}

#[tokio::test]
async fn moved_gpt_car_replays_a_legacy_answer_after_main_advances_before_assignment() {
    Box::pin(replay_legacy_handoff(InitialHandoff::New)).await;
}

#[tokio::test]
async fn moved_gpt_car_recovers_a_retained_handoff_without_a_base() {
    Box::pin(replay_legacy_handoff(InitialHandoff::Controller)).await;
}

#[tokio::test]
async fn moved_gpt_car_recovers_an_old_coordinator_handoff_in_the_controller_inbox() {
    Box::pin(replay_legacy_handoff(InitialHandoff::OldCoordinator)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_the_assigned_path_when_the_bridge_key_is_also_pinned() {
    Box::pin(replay_legacy_handoff(InitialHandoff::PinnedBridge)).await;
}

#[tokio::test]
async fn moved_gpt_car_preserves_history_when_the_reviewer_leaves_the_host() {
    Box::pin(replay_legacy_handoff(InitialHandoff::Offline)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_a_ready_assignment_pending_after_an_off_main_clean() {
    Box::pin(replay_legacy_handoff(InitialHandoff::Ready)).await;
}

enum InitialHandoff {
    New,
    Controller,
    OldCoordinator,
    PinnedBridge,
    Offline,
    Ready,
}

async fn replay_legacy_handoff(source: InitialHandoff) {
    use crate::gate::policy::VerifiedReviews;
    use hgl_ai_install::{
        nats::Auth,
        users::{Registry, Role},
    };
    use hgl_ai_proto::{Family, Verdict};

    struct Waiting;
    impl train::Inspect for Waiting {
        async fn inspect(&self, _: &train::Car, _: &str) -> crate::Result<train::CarGate> {
            Ok(train::CarGate::Wait)
        }
    }

    // The car already contains all tips, so the pass can renew
    // review without needing another merge first.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let commit = |name| {
        git(path, &["commit", "--allow-empty", "-qm", name]);
        git(path, &["rev-parse", "HEAD"])
    };
    let old = commit("before A");
    let a = commit("A");
    let b = commit("B");
    let c = commit("C");
    let d = commit("D");
    let side = "f".repeat(40);
    git(path, &["switch", "-c", "car"]);
    let head = commit("car");
    let fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    let mut s = fx.s.clone();
    let mut users = Registry::default();
    let admin = users.issue("admin", Role::Admin, false).unwrap();
    let coord = users.issue("coord", Role::Coord, false).unwrap();
    let controller = users
        .issue_for_seat("dispatch", Role::Controller, false, Some(&s.controller))
        .unwrap();
    let worker = users.issue("review", Role::Seat, false).unwrap();
    let hub = hub_with_auth(&Auth::Users(&users)).unwrap();
    let connect = async |c: &str| {
        Bus::connect_with(&hub.url, hgl_ai_bus::parse_credential(c).unwrap())
            .await
            .unwrap()
    };
    let admin = connect(&admin).await;
    admin.provision().await.unwrap();
    let bus = connect(&coord).await;
    let controller = connect(&controller).await;
    let reviewer = connect(&worker).await;
    // The controller control has only a direct pin. PinnedBridge
    // independently registers the same key for the assigned path too.
    review_registry(
        &hub,
        &users,
        &mut s,
        if matches!(source, InitialHandoff::Controller) {
            &[]
        } else {
            &["r1"]
        },
    );
    let revisionless = !matches!(source, InitialHandoff::New);
    let pinned = matches!(
        source,
        InitialHandoff::Controller | InitialHandoff::PinnedBridge
    );
    if pinned {
        s.gates
            .entry("alpha".into())
            .or_default()
            .reviewer_keys
            .insert("r1".into(), reviewer.nkey_public().unwrap());
    }
    register_author(&admin, "alpha", Family::Gpt).await;
    crate::authors::record(&admin, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let model = "gpt-6.2-sol";
    review_host(&admin, &[("r1", "reviewer", "gpt", model)]).await;
    fx.api.set(|r| {
        r.main.clone_from(&a);
        r.commit(&a, &old);
        r.commit(&b, &a);
        r.commit(&c, &b);
        r.commit(&d, &c);
        r.commit(&side, &a);
        r.pull(7, &head).branch = Some("car".into());
    });
    let lock = LandLock::acquire(&bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&bus, "alpha").await.unwrap();
    let mut car = test_car(7, &head);
    car.own.clone_from(&old);
    car.merge = Some(train::MergeKind::Author);
    car.ahead = Some(a.clone());
    let mut handoff = Note::new(
        s.controller.clone(),
        s.controller.clone(),
        Kind::Note,
        format!(
            "[{}] Review handoff: alpha#7 at {head}\n\nSelect an eligible first reviewer for a full review at the new head.",
            s.controller_runtime
        ),
    );
    if matches!(source, InitialHandoff::OldCoordinator) {
        s.controller_runtime = "claude".into();
        handoff.body = format!(
            "[codex] Review handoff: alpha#7 at {head}\n\nSelect an eligible first reviewer for a full review at the new head."
        );
    }
    handoff.repo = Some("alpha".into());
    handoff.issue = 7;
    handoff.head = Some(head.clone());
    car.review_asked = revisionless.then(|| head.clone());
    snapshot.train.cars.push(car);
    train::write(&bus, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let pass = async |dry_run| {
        let mut saved = train::read(&bus, "alpha").await.unwrap();
        fx.run(Box::pin(train::step_existing(
            &fx.gh,
            &s,
            &bus,
            "alpha",
            &lock,
            &mut saved,
            &Waiting,
            &[],
            path.to_str().unwrap(),
            dry_run,
        )))
        .await
        .unwrap()
        .lines
    };
    let handoffs = async || {
        bus.read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|n| {
                n.note.body.contains("Review handoff:")
                    && !n.note.body.ends_with("Wrong signer.")
                    && !n.note.body.starts_with("[unknown]")
            })
            .map(|n| (n.note.sender, n.note.base))
            .collect::<Vec<_>>()
    };
    let mut r = state::parse_receipt(&fixture("receipt.json")).unwrap();
    r.family = Family::Gpt;
    r.model = model.into();
    r.head.clone_from(&head);
    r.verdict = Verdict::Clean;
    let reply = async |revision: &str, direct: bool| {
        let mut r = r.clone();
        r.main = revision.into();
        let mut n = Note::new(
            r.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        n.head = Some(head.clone());
        n.repo = Some("alpha".into());
        n.issue = 7;
        if direct && revision == old && matches!(source, InitialHandoff::PinnedBridge) {
            n.repo = None;
            n.issue = 0;
        }
        if direct {
            n.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), model.into()));
        }
        reviewer.send(&n).await.unwrap().seq
    };
    let proof = async |seq, revision: &str| {
        VerifiedReviews::read(
            &bus,
            &s,
            "alpha",
            7,
            (&head, revision),
            std::iter::once((seq, "r1")),
        )
        .await
        .unwrap()
        .is_some()
    };
    let replay = async || {
        let hosts = bus.hosts().await.unwrap();
        let reviewers = crate::gate::policy::StageReviewers {
            settings: &s,
            hosts: &hosts,
            bus: Some(&bus),
            repo: "alpha",
        };
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
            Box::pin(reviewers.requests(&bus, 7, &head, &Default::default(), &forge, &mut None))
                .await
                .unwrap()
        })
        .await
    };
    let preview = ["#7: would request merge-only review"];
    let execute = ["#7: requested merge-only review"];
    let wait = ["#7: gate waiting"];
    // A reviewer signing either publisher's envelope cannot stall the train.
    for sender in [&s.controller, &s.coord_seat] {
        let mut wrong = handoff.clone();
        wrong.sender = sender.clone();
        wrong.body.push_str(" Wrong signer.");
        reviewer.send(&wrong).await.unwrap();
        assert!(!replay().await.train_waiting());
    }
    if matches!(source, InitialHandoff::OldCoordinator) {
        let mut bad_tag = handoff.clone();
        bad_tag.body = bad_tag.body.replace("[codex]", "[unknown]");
        bus.send(&bad_tag).await.unwrap();
        assert!(!replay().await.train_waiting());
    }
    let initial = if matches!(source, InitialHandoff::Ready) {
        (s.controller.clone(), None)
    } else if revisionless {
        let publisher = if matches!(source, InitialHandoff::Controller) {
            &controller
        } else {
            &bus
        };
        publisher.send(&handoff).await.unwrap();
        (s.controller.clone(), None)
    } else {
        assert_eq!(pass(true).await, preview);
        assert!(handoffs().await.is_empty());
        assert_eq!(pass(false).await, execute);
        (s.coord_seat.clone(), Some(a.clone()))
    };
    if !matches!(source, InitialHandoff::Ready) {
        assert!(replay().await.train_waiting());
        assert_eq!(handoffs().await, std::slice::from_ref(&initial));
    }
    fx.api.set(|r| r.main.clone_from(&b));
    let mut ask = Note::new(
        s.controller.clone(),
        r.reviewer.clone(),
        Kind::Review,
        "full review",
    );
    ask.repo = Some("alpha".into());
    ask.issue = 7;
    ask.head = Some(head.clone());
    crate::routing::stamp_review(&bus, &s, &mut ask)
        .await
        .unwrap();
    controller.send(&ask).await.unwrap();
    if !revisionless || pinned {
        let stale = reply(&old, pinned).await;
        assert!(!proof(stale, &b).await);
        assert!(replay().await.blocked());
    }
    let off_main = reply(&side, false).await;
    assert!(!proof(off_main, &b).await);
    assert!(replay().await.blocked());
    assert_eq!(pass(true).await, wait);
    assert_eq!(pass(false).await, wait);
    let answer = reply(&b, matches!(source, InitialHandoff::PinnedBridge)).await;
    assert!(proof(answer, &b).await);
    assert!(!replay().await.train_waiting());
    assert_eq!(pass(true).await, wait);
    assert_eq!(pass(false).await, wait);
    fx.api.set(|r| r.main.clone_from(&c));
    assert!(!proof(answer, &c).await);
    if matches!(source, InitialHandoff::Offline) {
        review_host(&admin, &[("r1", "implementor", "gpt", model)]).await;
        assert!(!proof(answer, &b).await);
        assert!(!replay().await.train_waiting());
        admin.host_del("review").await.unwrap();
        assert!(!proof(answer, &b).await);
    }
    assert!(!replay().await.train_waiting());
    let preview = ["#7: would request review renewal"];
    let execute = ["#7: requested review renewal"];
    assert_eq!(pass(true).await, preview);
    if matches!(source, InitialHandoff::Ready) {
        assert!(handoffs().await.is_empty());
        assert_eq!(pass(false).await, execute);
        assert_eq!(handoffs().await, [(s.coord_seat.clone(), Some(c))]);
        lock.release().await;
        return;
    }
    assert_eq!(handoffs().await, std::slice::from_ref(&initial));
    assert_eq!(pass(false).await, execute);
    let replacement = replay().await;
    assert!(replacement.train_waiting() && !replacement.blocked());
    fx.api.set(|r| r.main.clone_from(&d));
    if matches!(source, InitialHandoff::Offline) {
        review_host(&admin, &[("r1", "reviewer", "gpt", model)]).await;
    }
    assert_eq!(pass(true).await, wait);
    assert_eq!(pass(false).await, wait);
    ask.body.push_str(" Renew.");
    crate::routing::stamp_review(&bus, &s, &mut ask)
        .await
        .unwrap();
    let renewed = controller.send(&ask).await.unwrap().seq;
    reply(&a, true).await;
    assert!(replay().await.blocked());
    assert_eq!(pass(true).await, wait);
    assert_eq!(pass(false).await, wait);
    assert_eq!(handoffs().await, [initial, (s.coord_seat.clone(), Some(c))]);
    let mut exact = r.clone();
    exact.main.clone_from(&d);
    let mut receipt = Note::new(
        r.reviewer.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&exact).unwrap(),
    );
    receipt.repo = Some("alpha".into());
    receipt.issue = 7;
    receipt.head = Some(head.clone());
    receipt.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), model.into()));
    receipt.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
        owner_approval: None,
        stream: Some(bus.notes_tail().await.unwrap().0),
        request: renewed,
        base: "origin/main".into(),
        main: d.clone(),
    }));
    let current = reviewer.send(&receipt).await.unwrap().seq;
    assert!(proof(current, &d).await);
    assert!(!replay().await.train_waiting());
    assert_eq!(pass(false).await, wait);
    lock.release().await;
}

#[tokio::test]
async fn moved_gpt_car_waits_for_the_exact_delta_predecessor() {
    Box::pin(moved_gpt_review("delta")).await;
}

async fn moved_gpt_review(case: &str) {
    use hgl_ai_proto::Family;
    let (h, b) = review_hub().await;
    let fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    let head = "b".repeat(40);
    fx.api.set(|r| {
        r.pull(7, &head);
    });
    register_author(&b, "alpha", Family::Gpt).await;
    crate::authors::record(&b, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let mut s = fx.s.clone();
    authorize_review_hub(&h, &b, &mut s);
    let sol = Seat::new("r1").unwrap();
    let neon = Seat::new("r2").unwrap();
    let mut prior = state::parse_receipt(&fixture("receipt.json")).unwrap();
    prior.family = Family::Gpt;
    prior.model = "gpt-6.2-sol".into();
    let mut receipt = Note::new(
        sol.clone(),
        s.controller.clone(),
        Kind::Receipt,
        serde_json::to_string(&prior).unwrap(),
    );
    receipt.repo = Some("alpha".into());
    receipt.issue = 7;
    receipt.head = Some(HEAD.into());
    b.send(&receipt).await.unwrap();
    s.review_pools.insert(
        "alpha".into(),
        hgl_ai_config::ReviewPool {
            seats: vec![sol.clone(), neon.clone()],
            ..Default::default()
        },
    );
    crate::testutil::pin_reviewer(&mut s, "alpha", "r2");
    review_host(
        &b,
        &[
            ("r1", "reviewer", "gpt", "gpt-6.2-sol"),
            ("r2", "reviewer", "gemini", "gemini-4-neon"),
        ],
    )
    .await;
    let mut host = b
        .hosts()
        .await
        .unwrap()
        .into_iter()
        .find(|h| h.host == "review")
        .unwrap();
    host.seats[1].runtime = hgl_ai_proto::Runtime::Agy;
    let drift = case.starts_with("shared ") || case.starts_with("pinned ");
    if drift {
        host.seats[0].effort = Some("high".into());
        receipt.receipt_effort = host.seats[0].effort.clone();
    }
    b.host_put(&host).await.unwrap();

    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let mut car = test_car(7, &head);
    car.own = HEAD.to_string();
    car.merge = Some(train::MergeKind::Author);
    snapshot.train.cars.push(car);
    let mut direct = Note::new(
        s.controller.clone(),
        sol.clone(),
        Kind::Review,
        "merge-only review",
    );
    direct.repo = Some("alpha".into());
    direct.issue = 7;
    direct.head = Some(head.clone());
    crate::routing::stamp_review(&b, &s, &mut direct)
        .await
        .unwrap();
    if case.starts_with("contributor") || case == "direct contributor" {
        b.state_put(
            &crate::authors::key("alpha", 7),
            "task 980\nfamily gpt r1 old-model\n",
        )
        .await
        .unwrap();
    }
    if matches!(case, "delivered" | "contributor request") {
        b.send(&direct).await.unwrap();
    }
    if case.starts_with("direct") || case.starts_with("pinned ") {
        let pin = if case == "direct wrong key" {
            "untrusted".to_owned()
        } else {
            b.nkey_public().unwrap()
        };
        s.gates
            .entry("alpha".into())
            .or_default()
            .reviewer_keys
            .insert(sol.to_string(), pin);
    }
    if case.starts_with("direct") {
        fx.api.set(|r| r.main = "a".repeat(40));
        prior.main = "a".repeat(40);
        prior.head = head.clone();
        if case.ends_with("finding") {
            prior.verdict = hgl_ai_proto::Verdict::Findings;
        }
        receipt.body = serde_json::to_string(&prior).unwrap();
        receipt.head = Some(head.clone());
        receipt.issue = 0;
        receipt.repo = None;
        receipt.receipt_identity = Some((
            hgl_ai_proto::Role::Reviewer,
            "gpt".into(),
            prior.model.clone(),
        ));
        if case == "direct mismatched finding" {
            receipt.receipt_identity.as_mut().unwrap().2 = "gpt-6.3-astra".into();
        }
        let seq = b.send(&receipt).await.unwrap().seq;
        if case.ends_with("finding") {
            let reviewers = crate::gate::policy::StageReviewers {
                settings: &s,
                hosts: std::slice::from_ref(&host),
                bus: Some(&b),
                repo: "alpha",
            };
            let turns = Box::pin(reviewers.requests(
                &b,
                7,
                &head,
                &Default::default(),
                &crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap(),
                &mut None,
            ))
            .await
            .unwrap();
            let valid = case == "direct finding";
            assert_eq!(turns.answered, if valid { seq } else { 0 });
            assert_eq!(turns.blocked(), valid);
        }
    }
    let mut superseded = None;
    if drift || matches!(case, "stale" | "sleeping") {
        fx.api.set(|r| r.main = "c".repeat(40));
        superseded = Some(b.send(&direct).await.unwrap().seq);
        direct.body.push_str(" renewed");
        let active = b.send(&direct).await.unwrap().seq;
        receipt.receipt_identity = Some((
            hgl_ai_proto::Role::Reviewer,
            "gpt".into(),
            prior.model.clone(),
        ));
        receipt.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
            owner_approval: None,
            stream: Some(b.notes_tail().await.unwrap().0),
            request: active,
            base: "origin/main".into(),
            main: "a".repeat(40),
        }));
        snapshot.train.cars[0].review_asked = Some(head.clone());
        prior.main = "a".repeat(40);
    }
    if case == "delta" {
        let base = "d".repeat(40);
        let main = "a".repeat(40);
        fx.api.set(|r| {
            r.main.clone_from(&main);
            r.pull(8, &base);
            r.commit(&head, &base);
        });
        direct.review.as_mut().unwrap().review_base = Some(base.clone());
        let active = b.send(&direct).await.unwrap().seq;
        receipt.receipt_identity = Some((
            hgl_ai_proto::Role::Reviewer,
            "gpt".into(),
            prior.model.clone(),
        ));
        receipt.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
            owner_approval: None,
            stream: Some(b.notes_tail().await.unwrap().0),
            request: active,
            base: "origin/main".into(),
            main: main.clone(),
        }));
        prior.review_base = Some(base.clone());
        prior.main.clone_from(&main);
        prior.head.clone_from(&head);
        receipt.head = Some(head.clone());
        receipt.body = serde_json::to_string(&prior).unwrap();
        b.send(&receipt).await.unwrap();
        snapshot.train.cars[0].review_asked = Some(head.clone());
        snapshot.train.cars.insert(0, test_car(8, &base));
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
            let car = &snapshot.train.cars[1];
            for (actual, ahead, renew) in [
                (&main, &base, false),
                (&main, &main, true),
                (&base, &base, false),
            ] {
                assert_eq!(
                    train::stale_answer(
                        &forge,
                        &b,
                        &s,
                        "alpha",
                        car,
                        (actual, ahead),
                        &mut train::CarGate::Wait
                    )
                    .await
                    .unwrap(),
                    renew
                );
            }
            assert!(
                !crate::gate::receipts_on_main(&fx.gh, &s, &b, "alpha", 7)
                    .await
                    .unwrap()
                    .iter()
                    .any(|r| r.receipt.head == head)
            );
        })
        .await;
    }
    if drift || matches!(case, "contributor receipt" | "stale" | "sleeping") {
        prior.head = head.clone();
        receipt.head = Some(head.clone());
        receipt.body = serde_json::to_string(&prior).unwrap();
        let seq = b.send(&receipt).await.unwrap().seq;
        assert!(
            crate::gate::receipts(&b, &s, "alpha", 7)
                .await
                .unwrap()
                .iter()
                .any(|r| r.receipt.head == head)
        );
        if drift {
            for changed in [false, true] {
                if changed {
                    if case.ends_with("effort") {
                        host.seats[0].effort = Some("medium".into());
                    } else {
                        host.seats[0].model = "gpt-6.3-astra".into();
                    }
                    b.host_put(&host).await.unwrap();
                }
                let proof = Box::pin(crate::gate::policy::VerifiedReviews::read(
                    &b,
                    &s,
                    "alpha",
                    7,
                    (&head, &prior.main),
                    std::iter::once((seq, "r1")),
                ))
                .await
                .unwrap();
                assert_eq!(proof.is_some(), !changed, "{case}");
                let renew = fx
                    .run(async {
                        let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
                        train::stale_answer(
                            &forge,
                            &b,
                            &s,
                            "alpha",
                            &snapshot.train.cars[0],
                            (&prior.main, &prior.main),
                            &mut train::CarGate::Wait,
                        )
                        .await
                        .unwrap()
                    })
                    .await;
                assert_eq!(renew, changed, "{case}");
            }
        }
    }
    if case == "sleeping" {
        host.power = hgl_ai_proto::Power::Sleeping {
            since: 1,
            grace_until: 3,
        };
        b.host_put(&host).await.unwrap();
    }
    if let Some(old) = superseded {
        let checkout = receipt.receipt_checkout.as_mut().unwrap();
        checkout.request = old;
        checkout.main = "c".repeat(40);
        prior.main.clone_from(&checkout.main);
        receipt.body = serde_json::to_string(&prior).unwrap();
        b.send(&receipt).await.unwrap();
        assert!(
            fx.run(async {
                let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
                train::stale_answer(
                    &forge,
                    &b,
                    &s,
                    "alpha",
                    &snapshot.train.cars[0],
                    (&prior.main, &prior.main),
                    &mut train::CarGate::Wait,
                )
                .await
            })
            .await
            .unwrap()
        );
    }
    if matches!(case, "delivered" | "unsent") {
        snapshot.train.pending = Some(pending_review(HEAD.into(), &head, direct.clone()));
    }
    if case.starts_with("handoff") {
        let mut handoff = direct.clone();
        handoff.recipient = s.controller.clone();
        handoff.kind = Kind::Note;
        handoff.review = None;
        handoff.body = format!(
            "Review handoff: alpha#7 at {head}\n\nFull Sol review at the new head. Follow ROLE-11 for the Astra final unless simple or small."
        );
        snapshot.train.pending = Some(pending_review(HEAD.into(), &head, handoff.clone()));
        if case == "handoff concurrent" {
            direct.sender = s.controller.clone();
            direct.recipient = neon.clone();
        } else {
            direct = handoff;
        }
    }
    train::write(&b, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    if matches!(case, "handoff delivered" | "handoff concurrent") {
        b.send(&direct).await.unwrap();
    }
    let index = usize::from(case == "delta");
    for _ in 0..2 {
        snapshot = train::read(&b, "alpha").await.unwrap();
        fx.run(train::request_review(
            &fx.gh,
            &s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            index,
        ))
        .await
        .unwrap();
        assert!(snapshot.train.pending.is_none());
        assert_eq!(
            snapshot.train.cars[index].review_asked.as_ref(),
            Some(&head)
        );
    }
    let notes = b
        .read_page(&[s.controller.clone(), sol, neon], 1, 100)
        .await
        .unwrap()
        .0;
    let at_head: Vec<_> = notes
        .iter()
        .filter(|n| n.note.head.as_deref() == Some(&head))
        .collect();
    assert_eq!(
        at_head.len(),
        if drift || matches!(case, "stale" | "sleeping") {
            5
        } else if case.starts_with("contributor")
            || matches!(
                case,
                "delta" | "direct wrong key" | "direct contributor" | "direct mismatched finding"
            )
        {
            2
        } else {
            1
        },
        "{case}"
    );
    if matches!(case, "direct" | "delta" | "direct finding") {
        assert_eq!(at_head.last().unwrap().note.kind, Kind::Receipt);
        lock.release().await;
        return;
    }
    if matches!(
        case,
        "delivered" | "handoff delivered" | "handoff concurrent"
    ) {
        assert_eq!(at_head[0].note, direct);
        lock.release().await;
        return;
    }
    let handoff = &at_head.last().unwrap().note;
    assert!(!handoff.body.contains("Full Sol review"));
    assert_eq!(handoff.kind, Kind::Note);
    assert_eq!(handoff.recipient, s.controller);
    assert!(
        handoff
            .body
            .contains("Prefer AGY Neon, with Sol as fallback")
    );
    lock.release().await;
}

#[tokio::test]
async fn moved_gpt_car_requests_neon_with_sol_fallback_even_with_a_legacy_clean() {
    let (h, b) = review_hub().await;
    let mut fx = crate::testutil::forgejo::Fixture::new(&["alpha"]);
    let head = "b".repeat(40);
    fx.api.set(|r| {
        r.pull(7, &head);
    });
    reviewed(&b, true, hgl_ai_proto::Family::Gpt).await;
    let lock = LandLock::acquire(&b, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&b, "alpha").await.unwrap();
    let mut car = test_car(7, &head);
    car.own = HEAD.to_string();
    car.merge = Some(train::MergeKind::Author);
    snapshot.train.cars.push(car);
    let refused = fx
        .run(train::request_review(
            &fx.gh,
            &fx.s,
            &b,
            "alpha",
            &lock,
            &mut snapshot,
            0,
        ))
        .await
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("unverified train review publisher")
    );
    assert!(snapshot.train.pending.is_none() && snapshot.train.cars[0].review_asked.is_none());
    authorize_review_hub(&h, &b, &mut fx.s);
    fx.run(train::request_review(
        &fx.gh,
        &fx.s,
        &b,
        "alpha",
        &lock,
        &mut snapshot,
        0,
    ))
    .await
    .unwrap();
    let notes = b
        .read_page(std::slice::from_ref(&fx.s.controller), 1, 100)
        .await
        .unwrap()
        .0;
    assert!(notes.iter().any(|n| {
        n.note.head.as_deref() == Some(&head)
            && n.note
                .body
                .contains("Prefer AGY Neon, with Sol as fallback")
    }));
    lock.release().await;
}
