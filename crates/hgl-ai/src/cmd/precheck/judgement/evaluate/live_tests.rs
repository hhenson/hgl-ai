use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use crate::cmd::precheck::judgement::Coordinator;
use hgl_ai_config::Config;
use hgl_ai_gh::exec::{Output, ReadOnly};
use hgl_ai_gh::routing::{CheckRequest, Judgement, JudgementResult, ready_digest};
use hgl_ai_proto::Family;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;

const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
const MAIN_SHA: &str = "2222222222222222222222222222222222222222";
const MOVED: &str = "3333333333333333333333333333333333333333";
/// The GitHub provider's bound on one judgement read.
const MAX_RESPONSE: usize = 512 * 1024;

fn models(names: &[&str]) -> Vec<Model> {
    names
        .iter()
        .map(|name| Model {
            seat: Seat::new(*name).unwrap(),
            binding: Resolved {
                profile: None,
                runtime: Runtime::Codex,
                family: Family::Gpt,
                model: "cheap".into(),
                effort: None,
            },
        })
        .collect()
}

fn settings() -> Settings {
    let mut cfg = Config::new("test");
    cfg.github.repos = vec!["alpha".into()];
    cfg.github.note_authors.push("octo".into());
    Settings::from_config(&cfg).unwrap()
}

fn request() -> Request<'static> {
    Request {
        repo: "alpha",
        pr: 7,
        head: HEAD,
        dry_run: false,
    }
}

async fn seed(b: &Bus) -> u64 {
    let rules = json!({
        "reason": "trial",
        "rules": [{
            "id": "PC-10", "status": "trial", "kind": "judgement",
            "catches": "Interrupted writes", "check": "Is a restart tested?",
            "applies": ["**/*.rs"], "ask": "Report a restart test",
            "example": "Example", "sources": ["issue"],
        }],
    });
    b.precheck_rules_set(&rules.to_string(), 0).await.unwrap()
}

fn pull(head: &str, base: &str, changed_files: usize) -> String {
    json!({
        "number": 7, "state": "open", "merged": false, "draft": false,
        "mergeable": true, "mergeable_state": "clean", "merge_commit_sha": null,
        "head": { "sha": head, "ref": "codex/q7-fix" },
        "base": { "sha": base, "ref": "main" }, "changed_files": changed_files
    })
    .to_string()
}

#[derive(Clone, Copy, Default)]
enum Change {
    #[default]
    Head,
    Main,
    ReadyEdited,
    ReadyDeleted,
    ReadyReplaced,
    ReadyCleared,
}

fn comments(change: Option<Change>) -> String {
    let comment = |id, author, body| {
        json!({
            "id": id, "user": { "login": author }, "body": body,
            "created_at": "2026-11-01T00:00:00Z", "updated_at": "2026-11-01T00:00:00Z"
        })
    };
    let mut ready = comment(
        1,
        "octo",
        format!("[codex] Ready: alpha#7 at {HEAD}\ntrusted evidence"),
    );
    let foreign = comment(
        2,
        "outsider",
        format!("[codex] Ready: alpha#7 at {HEAD}\nforged evidence"),
    );
    let mut comments = vec![foreign];
    match change {
        Some(Change::ReadyDeleted) => {}
        Some(Change::ReadyEdited) => {
            ready["body"] = json!(format!("[codex] Ready: alpha#7 at {HEAD}\nedited evidence"));
            comments.push(ready);
        }
        Some(Change::ReadyReplaced) => {
            let mut replacement = ready.clone();
            replacement["id"] = json!(3);
            comments.extend([ready, replacement]);
        }
        Some(Change::ReadyCleared) => {
            comments.extend([ready, comment(3, "octo", "[coord] Sent back".into())]);
        }
        _ => comments.push(ready),
    }
    serde_json::to_string(&comments).unwrap()
}

#[derive(Default)]
struct ScriptedGh {
    reads: AtomicUsize,
    ready_reads: AtomicUsize,
    change: AtomicBool,
    change_kind: Change,
    change_before_request: bool,
    fail_pull: Option<usize>,
    pr_base: Option<(&'static str, usize)>,
    comparison: Option<String>,
}

impl Gh for ScriptedGh {
    async fn exec(&self, args: Vec<String>, _input: Option<Vec<u8>>) -> hgl_ai_gh::Result<Output> {
        let path = args.last().expect("GitHub endpoint");
        let changed = self.change.load(SeqCst);
        let main = if changed && matches!(self.change_kind, Change::Main) {
            MOVED
        } else {
            MAIN_SHA
        };
        let stdout = if path.ends_with("/pulls/7") {
            let read = self.reads.fetch_add(1, SeqCst) + 1;
            if self.fail_pull == Some(read) {
                return Ok(Output {
                    ok: false,
                    stderr: "foreign diagnostic".into(),
                    ..Output::default()
                });
            }
            let head = if changed && matches!(self.change_kind, Change::Head) {
                MOVED
            } else {
                HEAD
            };
            let (base, count) = self.pr_base.unwrap_or((MAIN_SHA, 1));
            pull(head, base, count)
        } else if path.ends_with("/git/ref/heads/main") {
            json!({"object":{"sha":main}}).to_string()
        } else if path.ends_with(&format!("/compare/{main}...{HEAD}?per_page=1")) {
            if let Some(response) = &self.comparison {
                return Ok(Output {
                    ok: true,
                    stdout: response.clone(),
                    ..Output::default()
                });
            }
            json!({"files": [{"filename": "crates/main.rs", "additions": 1, "deletions": 0,
                "patch": "@@ -0,0 +1 @@\n+write state"}]})
            .to_string()
        } else if path.ends_with("/issues/7/comments?per_page=100") {
            let read = self.ready_reads.fetch_add(1, SeqCst);
            let changed = changed || (self.change_before_request && read > 0);
            comments(changed.then_some(self.change_kind))
        } else {
            return Err(Error::Invalid(
                "unexpected judgement GitHub endpoint".into(),
            ));
        };
        Ok(Output {
            ok: true,
            stdout,
            stderr: String::new(),
        })
    }
}

struct FakeRunner<'a> {
    calls: AtomicUsize,
    entered: Notify,
    resume: Option<&'a Notify>,
    change: Option<&'a AtomicBool>,
}

impl<'a> FakeRunner<'a> {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            entered: Notify::new(),
            resume: None,
            change: None,
        }
    }
}

impl Runner for FakeRunner<'_> {
    async fn run(&self, _: &Bus, _: &RunId, model: &Model, prompt: &str) -> Result<Reply> {
        self.calls.fetch_add(1, SeqCst);
        self.entered.notify_one();
        if let Some(resume) = self.resume {
            resume.notified().await;
        }
        if let Some(change) = self.change {
            change.store(true, SeqCst);
        }
        assert!(prompt.contains("trusted evidence"));
        assert!(!prompt.contains("forged evidence"));
        assert!(prompt.contains("write state"));
        let input: Value = serde_json::from_str(prompt.lines().last().unwrap()).unwrap();
        let text = json!({
            "repo": input["repo"], "pr": input["pr"], "head": input["head"],
            "rules_version": input["rules_version"], "model": input["model"],
            "verdict": "findings",
            "findings": [{"rule":"PC-10","file":"crates/main.rs","line":1,
                "quote":"write state","why":"Missing restart test"}],
        });
        let status = match model.seat.as_str() {
            "timeout" => RunStatus::TimedOut,
            "failed" => RunStatus::Failed,
            _ => RunStatus::Complete,
        };
        Ok(Reply {
            status,
            text: text.to_string(),
            tokens: Some(Tokens {
                input: 42,
                output: 10,
                ..Tokens::default()
            }),
        })
    }
}

#[tokio::test]
async fn judgement_restarts_between_run_records_and_retains_failures() {
    let Some(h) = hub() else { return };
    let a = bus(&h).await;
    let rev = seed(&a).await;
    let runner = FakeRunner::new();
    let models = models(&["timeout", "failed", "terra"]);
    let s = settings();
    let dry_run = Request {
        dry_run: true,
        ..request()
    };
    let plan = evaluate(
        &ReadOnly(ScriptedGh::default()),
        &a,
        &s,
        &dry_run,
        &models,
        &runner,
    )
    .await
    .unwrap();
    assert_eq!(plan.rules_version, Some(rev));
    assert_eq!(plan.checked_rules, ["PC-10"]);
    assert_eq!(runner.calls.load(SeqCst), 0);
    assert!(
        a.state_keys("precheck.judgement.")
            .await
            .unwrap()
            .is_empty()
    );

    // Pull request reads: the revision, the comparison's own, the recheck, then one before
    // and one after each model. The sixth fails before the second model.
    let gh = ReadOnly(ScriptedGh {
        fail_pull: Some(6),
        ..ScriptedGh::default()
    });
    let req = request();
    let err = evaluate(&gh, &a, &s, &req, &models, &runner)
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("foreign diagnostic"));
    assert_eq!(runner.calls.load(SeqCst), 1);
    drop(a);

    let b = bus(&h).await;
    let report = evaluate(&gh, &b, &s, &req, &models, &runner).await.unwrap();
    assert_eq!(runner.calls.load(SeqCst), 3);
    assert_eq!(report.rules_version, Some(rev));
    assert_eq!(report.checked_rules, ["PC-10"]);
    let runs = serde_json::to_value(report).unwrap();
    for (idx, status) in ["timed_out", "failed", "complete"].iter().enumerate() {
        assert_eq!(&runs["runs"][idx]["status"], *status);
        assert_eq!(runs["runs"][idx]["tokens"]["input"], 42);
    }
    assert_eq!(runs["runs"][0]["verdict"], Value::Null);
    assert_eq!(runs["runs"][2]["verdict"], "findings");
    assert_eq!(runs["runs"][2]["main"], MAIN_SHA);
    assert_eq!(runs["runs"][2]["ready_comment"], 1);
    let replay = evaluate(&gh, &b, &s, &req, &models, &runner).await.unwrap();
    assert_eq!(serde_json::to_value(replay).unwrap(), runs);
    assert_eq!(runner.calls.load(SeqCst), 3);
}

#[tokio::test]
async fn judgement_excludes_two_concurrent_runs_with_the_same_key() {
    let Some(h) = hub() else { return };
    let (a, b) = (bus(&h).await, bus(&h).await);
    seed(&a).await;
    let first = ReadOnly(ScriptedGh::default());
    let second = ReadOnly(ScriptedGh::default());
    let resume = Notify::new();
    let runner = FakeRunner {
        resume: Some(&resume),
        ..FakeRunner::new()
    };
    let models = models(&["terra"]);
    let req = request();
    let s = settings();
    let call = evaluate(&first, &a, &s, &req, &models, &runner);
    let race = async {
        runner.entered.notified().await;
        let second_runner = FakeRunner::new();
        let report = evaluate(&second, &b, &s, &req, &models, &second_runner).await;
        resume.notify_one();
        assert!(report.unwrap().runs.is_empty());
        assert_eq!(second_runner.calls.load(SeqCst), 0);
    };
    let (first, ()) = tokio::time::timeout(
        Duration::from_secs(10),
        Box::pin(async { tokio::join!(call, race) }),
    )
    .await
    .unwrap();
    assert_eq!(first.unwrap().runs.len(), 1);
    assert_eq!(runner.calls.load(SeqCst), 1);
}

#[tokio::test]
async fn judgement_discards_findings_after_a_head_or_main_change() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    seed(&b).await;
    for (change_kind, seat) in [(Change::Head, "terra"), (Change::Main, "hydrogen")] {
        let gh = ReadOnly(ScriptedGh {
            change_kind,
            ..ScriptedGh::default()
        });
        let runner = FakeRunner {
            change: Some(&gh.0.change),
            ..FakeRunner::new()
        };
        let models = models(&[seat]);
        let report = evaluate(&gh, &b, &s, &request(), &models, &runner)
            .await
            .unwrap();
        assert_eq!(report.runs[0].status, RunStatus::Stale);
        let runs = serde_json::to_value(report).unwrap();
        assert_eq!(runs["runs"][0]["verdict"], Value::Null);
        assert_eq!(runs["runs"][0]["findings"], json!([]));
        assert_eq!(runs["runs"][0]["tokens"]["input"], 42);
        let next = evaluate(&gh, &b, &s, &request(), &models, &runner).await;
        if matches!(change_kind, Change::Main) {
            let next = next.unwrap();
            assert_eq!(next.runs[0].main, MOVED);
            assert_eq!(next.runs[0].status, RunStatus::Complete);
            assert_eq!(runner.calls.load(SeqCst), 2);
        } else {
            assert!(next.is_err());
            assert_eq!(runner.calls.load(SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn judgement_rechecks_trusted_ready_before_and_after_a_model_turn() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    seed(&b).await;
    let req = request();
    let preflight = ReadOnly(ScriptedGh {
        change_kind: Change::ReadyCleared,
        change_before_request: true,
        ..ScriptedGh::default()
    });
    let runner = FakeRunner::new();
    assert!(
        evaluate(&preflight, &b, &s, &req, &models(&["before"]), &runner)
            .await
            .is_err()
    );
    assert_eq!(runner.calls.load(SeqCst), 0);
    assert!(
        b.state_keys("precheck.judgement.")
            .await
            .unwrap()
            .is_empty()
    );

    for (change_kind, seat) in [
        (Change::ReadyEdited, "edit"),
        (Change::ReadyDeleted, "delete"),
        (Change::ReadyReplaced, "replace"),
        (Change::ReadyCleared, "clear"),
    ] {
        let gh = ReadOnly(ScriptedGh {
            change_kind,
            ..ScriptedGh::default()
        });
        let runner = FakeRunner {
            change: Some(&gh.0.change),
            ..FakeRunner::new()
        };
        let report = evaluate(&gh, &b, &s, &req, &models(&[seat, "later"]), &runner)
            .await
            .unwrap();
        assert_eq!(report.runs.len(), 1);
        assert_eq!(runner.calls.load(SeqCst), 1);
        let run = &report.runs[0];
        assert_eq!(run.status, RunStatus::Stale);
        assert_eq!(run.verdict, None);
        assert!(run.findings.is_empty());
        assert_eq!(run.tokens.unwrap().input, 42);
    }
}

struct Hub {
    _inner: hgl_ai_test_hub::TestHub,
    url: String,
}

fn hub() -> Option<Hub> {
    let inner = hgl_ai_test_hub::HubOptions::flags()
        .require(cfg!(feature = "integration-tests"))
        .try_start()?;
    let url = inner.url().to_string();
    Some(Hub { _inner: inner, url })
}

async fn bus(hub: &Hub) -> Bus {
    let bus = Bus::connect_url(&hub.url, None).await.unwrap();
    bus.provision().await.unwrap();
    bus
}

fn check_request(version: u64) -> CheckRequest {
    CheckRequest {
        seq: 17,
        repo: "alpha".into(),
        pr: 7,
        head: HEAD.into(),
        main: MAIN_SHA.into(),
        rules_version: version,
        ready_comment: 1,
        ready_digest: ready_digest(
            1,
            &format!("[codex] Ready: alpha#7 at {HEAD}\ntrusted evidence"),
        ),
    }
}

#[tokio::test]
async fn judgement_proves_scope_exit_only_for_a_complete_current_ready() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let req = check_request(seed(&b).await);
    let s = settings();
    let coordinator = Coordinator::for_test(models(&["terra"]), false, FakeRunner::new());
    let unmatched = json!({"files": [{
        "filename": "README.md", "additions": 1, "deletions": 0,
        "patch": "@@ -0,0 +1 @@\n+document behavior"
    }]})
    .to_string();

    let gh = ReadOnly(ScriptedGh {
        comparison: Some(unmatched.clone()),
        ..Default::default()
    });
    assert!(
        matches!(coordinator.check(&gh, &b, &s, req.clone()).await.unwrap(),
        JudgementResult::Finished(result)
            if result.checked_rules.contains("PC-10") && result.findings.is_empty())
    );
    let mut edited = req.clone();
    edited.ready_digest = "0".repeat(64);
    assert!(
        matches!(coordinator.check(&gh, &b, &s, edited).await.unwrap(),
        JudgementResult::Finished(result) if result.checked_rules.is_empty())
    );

    let incomplete = ReadOnly(ScriptedGh {
        comparison: Some(unmatched),
        pr_base: Some((MAIN_SHA, 2)),
        ..Default::default()
    });
    assert!(
        matches!(coordinator.check(&incomplete, &b, &s, req).await.unwrap(),
        JudgementResult::Finished(result) if result.checked_rules.is_empty())
    );
    assert!(
        b.state_keys("precheck.judgement.")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn judgement_uses_current_main_when_pr_base_and_count_lag() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let req = check_request(seed(&b).await);
    let s = settings();
    let gh = ReadOnly(ScriptedGh {
        pr_base: Some((MOVED, 9)),
        ..Default::default()
    });
    let enforcing = Coordinator::for_test(models(&["terra"]), false, FakeRunner::new());
    assert!(
        matches!(enforcing.check(&gh, &b, &s, req.clone()).await.unwrap(),
        JudgementResult::Finished(f) if f.findings.contains_key("PC-10") && f.checked_rules.contains("PC-10"))
    );

    let shadow = Coordinator::for_test(models(&["hydrogen"]), true, FakeRunner::new());
    shadow.check(&gh, &b, &s, req).await.unwrap();
    shadow.shadow_pass(&gh, &b, &s).await.unwrap();
    assert!(b.state_get("precheck.shadow.17").await.unwrap().is_none());
    let keys = b.state_keys("precheck.judgement.").await.unwrap();
    assert_eq!(keys.len(), 2);
    for key in keys {
        let record = b.state_get(&key).await.unwrap().unwrap();
        let run: Run = serde_json::from_str(&record.value).unwrap();
        assert_eq!(run.main, MAIN_SHA);
        assert_eq!(run.status, RunStatus::Complete);
    }
}

#[tokio::test]
async fn lagging_pr_file_count_cannot_prove_a_capped_comparison_complete() {
    let Some(h) = hub() else { return };
    let bus = bus(&h).await;
    seed(&bus).await;
    let limit = hgl_ai_gh::forge::github::COMPARE_FILE_LIMIT;
    let files: Vec<_> = (0..limit)
        .map(|i| {
            json!({
                "filename": format!("src/{i}.rs"), "additions": 0, "deletions": 0
            })
        })
        .collect();
    let gh = ReadOnly(ScriptedGh {
        pr_base: Some((MOVED, limit)),
        comparison: Some(json!({"files": files}).to_string()),
        ..Default::default()
    });
    let req = Request {
        dry_run: true,
        ..request()
    };
    let error = evaluate(
        &gh,
        &bus,
        &settings(),
        &req,
        &models(&["terra"]),
        &FakeRunner::new(),
    )
    .await
    .unwrap_err();
    assert!(error.is::<UnusableEvidence>());
}

#[tokio::test]
async fn shadow_acknowledges_unusable_evidence_without_another_read() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let req = check_request(seed(&b).await);
    let s = settings();
    let shadow = Coordinator::for_test(models(&["hydrogen"]), true, FakeRunner::new());
    for comparison in [
        json!({"files":[]}).to_string(),
        "x".repeat(MAX_RESPONSE + 1),
    ] {
        let gh = ReadOnly(ScriptedGh {
            comparison: Some(comparison),
            ..Default::default()
        });
        shadow.check(&gh, &b, &s, req.clone()).await.unwrap();
        assert!(b.state_get("precheck.shadow.17").await.unwrap().is_some());
        shadow.shadow_pass(&gh, &b, &s).await.unwrap();
        assert!(b.state_get("precheck.shadow.17").await.unwrap().is_none());
        let reads = gh.0.reads.load(SeqCst);
        assert!(reads > 0);
        shadow.shadow_pass(&gh, &b, &s).await.unwrap();
        assert_eq!(gh.0.reads.load(SeqCst), reads);
    }
    assert!(
        b.state_keys("precheck.judgement.")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn shadow_request_survives_restart_and_only_enforcing_runs_return_findings() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let version = seed(&b).await;
    let s = settings();
    let gh = ReadOnly(ScriptedGh::default());
    let req = check_request(version);
    let producer = Coordinator::for_test(models(&["terra", "hydrogen"]), true, FakeRunner::new());
    assert!(
        matches!(producer.check(&gh,&b,&s,req.clone()).await.unwrap(),JudgementResult::Finished(f) if f.findings.is_empty() && f.checked_rules.is_empty())
    );
    assert_eq!(gh.0.reads.load(SeqCst), 0);
    let queue = b.state_get("precheck.shadow.17").await.unwrap().unwrap();
    let consumer = Coordinator::for_test(models(&["terra", "hydrogen"]), true, FakeRunner::new());
    // Fail on initial evidence, then after the model but before recording.
    // Neither read failure acknowledges the request or poisons the run key.
    // (Reads: the revision, the comparison's own, the recheck, before and after the model.)
    for read in [1, 5] {
        let transient = ReadOnly(ScriptedGh {
            fail_pull: Some(read),
            ..ScriptedGh::default()
        });
        consumer.shadow_pass(&transient, &b, &s).await.unwrap();
        assert_eq!(
            b.state_get("precheck.shadow.17")
                .await
                .unwrap()
                .unwrap()
                .revision,
            queue.revision
        );
        assert!(
            b.state_keys("precheck.judgement.")
                .await
                .unwrap()
                .is_empty()
        );
    }
    consumer.shadow_pass(&gh, &b, &s).await.unwrap();
    assert!(b.state_get("precheck.shadow.17").await.unwrap().is_none());
    assert_eq!(b.state_keys("precheck.judgement.").await.unwrap().len(), 2);
    b.state_put("precheck.shadow.17", &queue.value)
        .await
        .unwrap();
    consumer.shadow_pass(&gh, &b, &s).await.unwrap();
    assert_eq!(b.state_keys("precheck.judgement.").await.unwrap().len(), 2);
    let mut obsolete = req.clone();
    obsolete.ready_digest = "0".repeat(64);
    producer.check(&gh, &b, &s, obsolete).await.unwrap();
    consumer.shadow_pass(&gh, &b, &s).await.unwrap();
    assert!(b.state_get("precheck.shadow.17").await.unwrap().is_none());
    let enforcing = Coordinator::for_test(models(&["terra"]), false, FakeRunner::new());
    assert!(
        matches!(enforcing.check(&gh,&b,&s,req).await.unwrap(),JudgementResult::Finished(f) if f.findings.contains_key("PC-10") && f.checked_rules.contains("PC-10"))
    );
}

#[tokio::test]
async fn remote_judgement_reuses_mailbox_reply_and_rechecks_head_and_rules() {
    use crate::cmd::precheck::judgement::remote::scripted_timeout;
    use hgl_ai_proto::precheck::{ModelStatus, RunReply};

    for change in ["none", "head", "rules"] {
        let Some(h) = hub() else { return };
        let coord = bus(&h).await;
        let worker = Bus::connect_url(&h.url, None).await.unwrap();
        let version = seed(&coord).await;
        let gh = ScriptedGh {
            change_kind: Change::Head,
            ..Default::default()
        };
        let models = models(&["fast"]);
        let runner = scripted_timeout(Duration::from_secs(5));
        let settings = settings();
        let req = request();
        let check = check_request(version);
        let run = evaluate_at(
            &gh,
            &coord,
            &settings,
            &req,
            &models,
            &runner,
            Some((&check, false)),
        );
        let answer = async {
            let id = loop {
                if let Some(id) = worker.precheck_requests().await.unwrap().pop() {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let queued = worker.precheck_request_get(&id).await.unwrap().unwrap();
            assert!(worker.precheck_claim(&id).await.unwrap());
            assert!(!queued.request.prompt.contains("forged evidence"));
            let answer = FakeRunner::new()
                .run(&worker, &id, &models[0], &queued.request.prompt)
                .await
                .unwrap();
            if change == "head" {
                gh.change.store(true, SeqCst);
            }
            if change == "rules" {
                let (rules, rev) = coord.precheck_rules_get().await.unwrap().unwrap();
                worker.precheck_rules_set(&rules, rev).await.unwrap();
            }
            worker
                .precheck_reply_create(
                    &id,
                    &RunReply {
                        status: ModelStatus::Complete,
                        text: answer.text,
                        tokens: answer.tokens,
                    },
                )
                .await
                .unwrap();
            id
        };
        let (report, id) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, answer) })
                .await
                .unwrap();
        let report = report.unwrap();
        let status = if change == "none" {
            RunStatus::Complete
        } else {
            RunStatus::Stale
        };
        assert_eq!(report.runs[0].status, status);
        if change == "none" {
            // Rewind to the durable worker reply and reconstruct coordinator state.
            let key = format!("precheck.judgement.{}", id.digest);
            let entry = coord.state_get(&key).await.unwrap().unwrap();
            coord.state_update(&key, "", entry.revision).await.unwrap();
            let reopened = Bus::connect_url(&h.url, None).await.unwrap();
            let report = evaluate_at(
                &gh,
                &reopened,
                &settings,
                &req,
                &models,
                &runner,
                Some((&check, false)),
            )
            .await
            .unwrap();
            assert_eq!(report.runs[0].status, RunStatus::Complete);
            assert!(!worker.precheck_claim(&id).await.unwrap());
        }
    }
}

#[tokio::test]
async fn remote_judgement_with_no_worker_records_a_timeout_without_a_verdict() {
    use crate::cmd::precheck::judgement::remote::scripted_timeout;
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let version = seed(&b).await;
    let req = check_request(version);
    let report = evaluate_at(
        &ScriptedGh::default(),
        &b,
        &settings(),
        &request(),
        &models(&["fast"]),
        &scripted_timeout(Duration::from_millis(200)),
        Some((&req, false)),
    )
    .await
    .unwrap();
    assert_eq!(report.runs[0].status, RunStatus::TimedOut);
    let JudgementResult::Finished(evaluation) = report.routing_result(&req, false) else {
        panic!("missing worker should finish the round");
    };
    assert!(evaluation.findings.is_empty());
    assert!(evaluation.checked_rules.is_empty());
    assert!(evaluation.missing_round);
}

// ---------------------------------------------------------------------------------------
// The judgement on a Forgejo pull request (hgl-ai#838): a loopback Forgejo over HTTP, and
// every GitHub call failing
// ---------------------------------------------------------------------------------------

/// Every GitHub call fails, counted.
#[derive(Default)]
struct NoGithub(AtomicUsize);

impl Gh for NoGithub {
    async fn exec(&self, _: Vec<String>, _: Option<Vec<u8>>) -> hgl_ai_gh::Result<Output> {
        self.0.fetch_add(1, SeqCst);
        Err(Error::Invalid("GitHub is unreachable".into()))
    }
}

/// Where pull request 7's head forks from `main`, as the loopback Forgejo shows it.
#[derive(Clone, Copy)]
struct Fork {
    /// The head's parent, where it left `main`.
    parent: &'static str,
    /// The merge base Forgejo recorded for the pull request.
    merge_base: &'static str,
}

/// The head forks from `main` as it is now.
const ON_MAIN: Fork = Fork {
    parent: MAIN_SHA,
    merge_base: MAIN_SHA,
};
/// A commit `main` has moved on from.
const OLDER: &str = "4444444444444444444444444444444444444444";
/// The pull request is behind `main`: its head forks from an older `main`, and Forgejo
/// recorded that merge base (its `base.sha` is `main` now). Every open pull request on a
/// busy forge is in this state.
const BEHIND_MAIN: Fork = Fork {
    parent: OLDER,
    merge_base: OLDER,
};
/// Forgejo recorded a merge base other than that of `main` and the head.
const OTHER_MERGE_BASE: Fork = Fork {
    parent: OLDER,
    merge_base: "5555555555555555555555555555555555555555",
};

/// Forgejo's answer for `full`'s pull request 7 at [`HEAD`], `main` at [`MAIN_SHA`], two
/// files changed: its status, body and `X-Total-Count`.
fn forgejo_answer(full: &str, fork: Fork, target: &str) -> (u16, String, Option<usize>) {
    let rel = target
        .strip_prefix(&format!("/api/v1/repos/{full}"))
        .unwrap_or_default();
    let (path, query) = rel.split_once('?').unwrap_or((rel, ""));
    let list = |v: Value| {
        let n = v.as_array().map_or(0, Vec::len);
        (200, v.to_string(), Some(n))
    };
    match path {
        "/pulls/7" => (
            200,
            json!({
                "number": 7, "state": "open", "merged": false, "draft": false,
                "mergeable": true, "merge_commit_sha": null, "title": "A change",
                "head": {"ref": "codex/q7-fix", "sha": HEAD, "repo": {"full_name": full}},
                "base": {"ref": "main", "sha": MAIN_SHA, "repo": {"full_name": full}},
                "merge_base": fork.merge_base, "changed_files": 2,
                "additions": 2, "deletions": 1,
            })
            .to_string(),
            None,
        ),
        "/branches/main" => (
            200,
            json!({"name": "main", "commit": {"id": MAIN_SHA}}).to_string(),
            None,
        ),
        "/issues/7/comments" => list(serde_json::from_str(&comments(None)).unwrap()),
        "/pulls/7/files" => list(json!([
            {"filename": "crates/main.rs", "status": "added", "additions": 1, "deletions": 0},
            {"filename": "docs/notes.md", "status": "modified", "additions": 1, "deletions": 1},
        ])),
        // The head's one commit `main` lacks, and where it forks.
        "/commits" if query.contains(&format!("sha={HEAD}&not={MAIN_SHA}")) => {
            list(json!([{"sha": HEAD, "parents": [{"sha": fork.parent}]}]))
        }
        "/pulls/7.diff" => (
            200,
            "diff --git a/crates/main.rs b/crates/main.rs\nnew file mode 100644\n\
             --- /dev/null\n+++ b/crates/main.rs\n@@ -0,0 +1 @@\n+write state\n\
             diff --git a/docs/notes.md b/docs/notes.md\n\
             --- a/docs/notes.md\n+++ b/docs/notes.md\n@@ -1 +1 @@\n-old note\n+new note\n"
                .into(),
            None,
        ),
        _ => (404, json!({"message": "not found"}).to_string(), None),
    }
}

/// [`forgejo_answer`] on a loopback port: its base URL and every request target it saw.
async fn loopback_forgejo(full: String, fork: Fork) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (log, full) = (log.clone(), full.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let target = head.split(' ').nth(1).unwrap_or_default().to_owned();
                log.lock().unwrap().push(target.clone());
                let (status, body, total) = forgejo_answer(&full, fork, &target);
                let kind = if target.contains(".diff") {
                    "text/plain"
                } else {
                    "application/json"
                };
                let mut reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                if let Some(n) = total {
                    reply.push_str(&format!("X-Total-Count: {n}\r\n"));
                }
                reply.push_str("\r\n");
                reply.push_str(&body);
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base, seen)
}

/// One judgement of pull request 7 on a loopback Forgejo forking as `fork` from `main`,
/// with every GitHub call failing: its result, the model turns taken and the request
/// targets the forge saw (each checked to be the repository's).
async fn judgement_on_forgejo(fork: Fork) -> Option<(Result<Report>, usize, Vec<String>)> {
    use hgl_ai_gh::forge::{ForgeProvider, ResolvedRepo, RoleCredential};
    let h = hub()?;
    let b = bus(&h).await;
    let version = seed(&b).await;
    let mut s = settings();
    let owner = s.owner_for("alpha").to_owned();
    let full = format!("{owner}/alpha");
    let (base, seen) = loopback_forgejo(full.clone(), fork).await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("forgejo.token");
    std::fs::write(&token, "loopback-token\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    s.resolved_repos.insert(
        s.repo_name("alpha"),
        ResolvedRepo::new(
            "alpha",
            ForgeProvider::Forgejo,
            owner,
            base.clone(),
            format!("{base}/api/v1"),
            format!("{base}/{full}.git"),
        ),
    );
    s.repo_credentials.insert(
        s.repo_name("alpha"),
        RoleCredential {
            role: Some("coordinator".into()),
            token_file: Some(token),
            landing_token_file: None,
        },
    );
    let gh = NoGithub::default();
    let runner = FakeRunner::new();
    let result = evaluate_at(
        &gh,
        &b,
        &s,
        &request(),
        &models(&["terra"]),
        &runner,
        Some((&check_request(version), false)),
    )
    .await;
    assert_eq!(gh.0.load(SeqCst), 0, "GitHub was asked");
    let seen = seen.lock().unwrap().clone();
    let prefix = format!("/api/v1/repos/{full}/");
    assert!(seen.iter().all(|t| t.starts_with(&prefix)), "{seen:?}");
    Some((result, runner.calls.load(SeqCst), seen))
}

/// The run's grounded finding on `crates/main.rs`, its own section of a two-file diff.
fn assert_grounded(report: &Report) {
    assert_eq!(report.checked_rules, ["PC-10"]);
    let runs = serde_json::to_value(report).unwrap();
    assert_eq!(runs["runs"][0]["status"], "complete", "{runs}");
    assert_eq!(runs["runs"][0]["verdict"], "findings");
    assert_eq!(runs["runs"][0]["findings"][0]["file"], "crates/main.rs");
    assert_eq!(runs["runs"][0]["ready_comment"], 1);
    assert_eq!(runs["runs"][0]["main"], MAIN_SHA);
}

/// The judgement pre-check of a Forgejo pull request reads its pull request, `main`, its
/// Ready and its patches from the forge, never GitHub, and records a grounded finding.
#[tokio::test]
async fn judgement_on_a_forgejo_pull_request_reads_the_forge_with_github_failing() {
    let Some((result, turns, seen)) = judgement_on_forgejo(ON_MAIN).await else {
        return;
    };
    assert_grounded(&result.unwrap());
    assert_eq!(turns, 1);
    assert!(
        seen.iter().any(|t| t.ends_with("/pulls/7.diff")),
        "{seen:?}"
    );
}

/// A pull request behind `main` (its head forks from an older `main`, the merge base
/// Forgejo recorded) is judged from its own diff, each section matched to its file.
#[tokio::test]
async fn judgement_on_a_forgejo_pull_request_behind_main_uses_its_own_diff() {
    let Some((result, turns, seen)) = judgement_on_forgejo(BEHIND_MAIN).await else {
        return;
    };
    assert_grounded(&result.unwrap());
    assert_eq!(turns, 1);
    assert!(
        seen.iter().any(|t| t.ends_with("/pulls/7.diff")),
        "{seen:?}"
    );
}

/// Forgejo's diff is the pull request's own comparison: with a recorded merge base other
/// than that of `main` and the head, the comparison is incomplete, the evidence unusable,
/// and no diff is read and no model is asked.
#[tokio::test]
async fn judgement_on_a_forgejo_pull_request_with_another_merge_base_is_unusable() {
    let Some((result, turns, seen)) = judgement_on_forgejo(OTHER_MERGE_BASE).await else {
        return;
    };
    let error = result.err().expect("an incomplete comparison is refused");
    assert!(error.is::<UnusableEvidence>(), "{error}");
    assert_eq!(turns, 0);
    assert!(!seen.iter().any(|t| t.contains(".diff")), "{seen:?}");
}
