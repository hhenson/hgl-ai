use super::{Hub, platform, text};
use hgl_ai_build::{log, request, store};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, Summary, new_build_id, reply_seat,
};
use std::sync::Arc;
use store::ReceiptGeneration::{Delivery, Expired};

async fn setup(tag: &str) -> (Hub, Bus, BuildJob) {
    let hub = Hub::start(tag).expect("live build handoff tests require nats-server");
    let mut cfg = Config::load(&hub.config).unwrap();
    cfg.power.can_sleep = true;
    cfg.save(&hub.config).unwrap();
    let init = hub.run(&["init"]);
    assert!(init.status.success(), "{}", text(&init));
    let token = std::fs::read_to_string(&cfg.hub.token_file).unwrap();
    let bus = Bus::connect_url(&cfg.hub.url, Some(token.trim().into()))
        .await
        .unwrap();
    let id = new_build_id();
    let job = BuildJob {
        measurement: false,
        worktree_trigger: None,
        at_ready: false,
        train_base: Vec::new(),
        v: 1,
        reply_to: reply_seat(&id).unwrap(),
        id,
        repo: "demo".into(),
        head: "a".repeat(40),
        base: Some("b".repeat(40)),
        issue: 7,
        steps: None,
        recipe_rev: None,
        keep_going: false,
        cold: false,
        worktree: false,
        source: None,
        verdict: None,
        full: false,
        notify: None,
        requester: "controller".into(),
    };
    (hub, bus, job)
}

fn builder(label: &str) -> BuilderRecord {
    serde_json::from_value(serde_json::json!({
        "label": label, "inbox": format!("builder-{label}"), "platform": platform(),
        "executor": "local", "reachable": true, "state": "active", "slots": 1, "busy": 0,
        "updated_at": "now"
    }))
    .unwrap()
}

fn remote_lane(hub: &Hub) -> Arc<hgl_ai_build::service::Lane> {
    let mut cfg = Config::load(&hub.config).unwrap();
    cfg.paths.work_root = hub.dir.0.join("remote").display().to_string();
    hgl_ai_build::service::lanes(&cfg, "ssh".into())
        .unwrap()
        .remove(0)
}

fn save_check(dir: &std::path::Path, run: &mut Summary, bytes: &[u8]) {
    use hgl_ai_proto::build::{StepStatus, StepSummary};
    let logs = match run.attempt {
        Some(n) if n > 1 => dir.join(format!("attempt-{n}")),
        _ => dir.to_owned(),
    };
    std::fs::create_dir_all(&logs).unwrap();
    let path = logs.join("check.log");
    std::fs::write(&path, bytes).unwrap();
    let mut step = StepSummary::new("check", StepStatus::Stopped);
    step.log = Some(path.display().to_string());
    run.steps.push(step);
    store::write_status(dir, run).unwrap();
}

fn assert_only_numbered_log_available(hub: &Hub, id: &str) {
    let out = hub.run(&["build", "log", id, "check"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(out.stdout.is_empty(), "{}", text(&out));
    assert!(
        text(&out).contains("build log is unavailable"),
        "{}",
        text(&out)
    );
    let prior = hub.run(&["build", "log", id, "attempt-1/check"]);
    assert!(prior.status.success(), "{}", text(&prior));
    assert_eq!(prior.stdout, b"original\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn implicit_builder_log_follows_the_job_away_from_local_logs() {
    let (hub, bus, job) = setup("moved-logs").await;
    let local = hub.dir.0.join("work/builder/logs/source").join(&job.id);
    let lane = remote_lane(&hub);
    let remote = lane.logs.join(&job.id);
    let mut first = request::queued(&job, &builder("source"));
    first.status = BuildStatus::Running;
    first.attempt = Some(1);
    save_check(&local, &mut first, b"old");
    let mut next = request::handoff(&job, &lane.record(), &first);
    next.status = BuildStatus::Pass;
    save_check(&remote, &mut next, b"current");
    store::run_put(&bus, &next).await.unwrap();

    // A second job has returned to the remote builder for attempt 3.
    // Its disk still names attempt 1, and the local attempt 2 ran no check.
    let mut returning = job.clone();
    returning.id = new_build_id();
    returning.reply_to = reply_seat(&returning.id).unwrap();
    let mut original = request::queued(&returning, &lane.record());
    original.status = BuildStatus::Running;
    original.attempt = Some(1);
    save_check(&lane.logs.join(&returning.id), &mut original, b"original");
    let mut middle = request::handoff(&returning, &builder("source"), &original);
    middle.status = BuildStatus::Running;
    store::write_status(&local.with_file_name(&returning.id), &middle).unwrap();
    let back = request::handoff(&returning, &lane.record(), &middle);
    assert_eq!(back.attempt, Some(3));
    store::run_put(&bus, &back).await.unwrap();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let serve = tokio::spawn(log::serve(Arc::new(bus), lane, rx));
    for (name, expected) in [
        ("check", "current"),
        ("attempt-2/check", "current"),
        ("attempt-1/check", "old"),
    ] {
        let out = hub.run(&["build", "log", &job.id, name]);
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
    let explicit = hub
        .cmd(&["build", "log", &job.id, "check", "--log-dir"])
        .arg(&local)
        .output()
        .unwrap();
    assert!(explicit.status.success(), "{}", text(&explicit));
    assert_eq!(explicit.stdout, b"old\n");
    assert_only_numbered_log_available(&hub, &returning.id);
    stop.send(true).unwrap();
    serve.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redelivered_log_requires_the_new_attempt_except_for_old_clients() {
    let (hub, bus, job) = setup("redelivered-logs").await;
    let lane = remote_lane(&hub);
    let dir = lane.logs.join(&job.id);
    let mut first = request::queued(&job, &lane.record());
    first.status = BuildStatus::Running;
    first.attempt = Some(1);
    save_check(&dir, &mut first, b"original");

    // Same builder, no local copy at the requester. Only the hub has advanced.
    let mut next = request::handoff(&job, &lane.record(), &first);
    next.status = BuildStatus::Running;
    assert_eq!(next.attempt, Some(2));
    store::run_put(&bus, &next).await.unwrap();
    let bus = Arc::new(bus);
    let (stop, rx) = tokio::sync::watch::channel(false);
    let serve = tokio::spawn(log::serve(bus.clone(), lane, rx));
    assert_only_numbered_log_available(&hub, &job.id);

    // The original request omits expected_attempt and still reads the saved status.
    let old = log::request(
        &bus,
        Seat::new("w1").unwrap(),
        &next.host,
        &job.id,
        Some("check".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(old, b"original");
    let (requests, _) = bus
        .read_page(&[log::address(&next.host).unwrap()], 1, 3)
        .await
        .unwrap();
    let attempts: Vec<_> = requests
        .iter()
        .map(|msg| {
            let body: serde_json::Value = serde_json::from_str(&msg.note.body).unwrap();
            body.get("expected_attempt").cloned()
        })
        .collect();
    // Plain CLI, numbered CLI, old client.
    assert_eq!(attempts, [Some(serde_json::json!(2)), None, None]);

    save_check(&dir, &mut next, b"replacement");
    let out = hub.run(&["build", "log", &job.id, "check"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(out.stdout, b"replacement\n");
    stop.send(true).unwrap();
    serve.await.unwrap().unwrap();
}

#[tokio::test]
async fn old_log_server_ignores_the_hub_attempt() {
    use hgl_ai_proto::{Kind, Note};
    #[derive(serde::Deserialize)]
    struct OldRequest {
        id: String,
        step: Option<String>,
        bytes: Option<String>,
        reply: Seat,
    }

    let (hub, bus, job) = setup("old-log-server").await;
    let mut run = request::queued(&job, &builder("lab1"));
    run.attempt = Some(2);
    store::run_put(&bus, &run).await.unwrap();
    let addr = log::address(&run.host).unwrap();
    let mut inbox = bus.inbox(&addr).await.unwrap();
    let mut cli = tokio::process::Command::from(hub.cmd(&["build", "log", &job.id, "check"]));
    let output = cli.output();
    tokio::pin!(output);
    let msg = tokio::select! {
        out = &mut output => panic!("CLI exited before requesting the log: {}", text(&out.unwrap())),
        batch = inbox.fetch(1, std::time::Duration::MAX) => batch.unwrap().pop().unwrap(),
    };
    let body: serde_json::Value = serde_json::from_str(&msg.note.body).unwrap();
    assert_eq!(body["expected_attempt"], 2);
    let req: OldRequest = serde_json::from_value(body).unwrap();
    assert_eq!(req.id, job.id);
    assert_eq!(req.step.as_deref(), Some("check"));
    assert_eq!(req.bytes, None);
    let reply = Note::new(
        addr,
        req.reply,
        Kind::Note,
        r#"{"data":"b2xk","error":null}"#,
    );
    bus.send(&reply).await.unwrap();
    msg.ack().await.unwrap();
    let out = output.await.unwrap();
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(out.stdout, b"old\n");
}

async fn deliver(bus: &Bus, job: &BuildJob, lane: &BuilderRecord) -> u64 {
    static NEXT_DELIVERY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = NEXT_DELIVERY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let note = request::note(Seat::new("controller").unwrap(), lane, job).unwrap();
    bus.send_with_id(&note, &format!("handoff-delivery-{}-{seq}", job.id))
        .await
        .unwrap()
        .seq
}

async fn handoff(bus: &Bus, job: &BuildJob, through: u64, from: &str, to: Option<&str>) {
    let moved = request::BuildMove {
        job: job.clone(),
        through,
        from: Some(from.into()),
        to: to.map(String::from),
    };
    bus.state_put(
        &request::move_key(&job.id),
        &serde_json::to_string(&moved).unwrap(),
    )
    .await
    .unwrap();
}

fn assert_cli(hub: &Hub, args: &[&str], code: i32, host: &str, status: BuildStatus) {
    let out = hub.run(args);
    assert_eq!(out.status.code(), Some(code), "{}", text(&out));
    let result: Summary =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", text(&out)));
    assert_eq!((result.host.as_str(), result.status), (host, status));
}

#[tokio::test]
async fn detached_during_drain_returns_the_durable_id_beyond_the_held_limit() {
    use std::time::Duration;
    let (hub, bus, mut fixture) = setup("full-drain").await;
    store::recipe_put(
        &bus,
        "repo='demo'\n[[step]]\nname='check'\nrun='true'\n",
        None,
    )
    .await
    .unwrap();
    let lane = builder("lab1");
    bus.builder_put(&lane).await.unwrap();
    bus.state_put("mode", "drain").await.unwrap();
    let mut inbox = bus.inbox(&lane.inbox).await.unwrap();
    for i in 0..64 {
        fixture.id = format!("20261213-000000-{i:06x}");
        fixture.reply_to = reply_seat(&fixture.id).unwrap();
        deliver(&bus, &fixture, &lane).await;
    }
    let mut held = Vec::new();
    while held.len() < 64 {
        let batch = inbox.fetch(64 - held.len(), Duration::MAX).await.unwrap();
        assert!(!batch.is_empty());
        held.extend(batch);
    }
    let out = hub.run(&[
        "--json",
        "build",
        "run",
        "demo",
        "--platform",
        platform(),
        "--head",
        &fixture.head,
        "--detach",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let reply: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["builder"], lane.label);
    let pending = bus.builder_pending_jobs(&lane.inbox).await.unwrap();
    assert_eq!(pending.len(), 1);
    let job = &pending[0].0;
    assert_eq!(reply["id"], job.id);
    assert_eq!(job.head, fixture.head);
    assert!(store::run_get(&bus, &job.id).await.unwrap().is_none());
    assert_eq!(inbox.ack_pending().await.unwrap(), 64);
}

#[tokio::test]
async fn wait_fences_a_delayed_receipt_even_after_return_to_the_same_builder() {
    let (hub, bus, job) = setup("delayed-receipt").await;
    let old = builder("lab1");
    let spare = builder("spare");
    let first = deliver(&bus, &job, &old).await;
    assert!(
        request::owns_delivery(&bus, &job, &old.label, first)
            .await
            .unwrap()
    );
    handoff(&bus, &job, first, &old.label, Some(&spare.label)).await;
    let second = deliver(&bus, &job, &spare).await;
    handoff(&bus, &job, second, &spare.label, Some(&old.label)).await;
    let third = deliver(&bus, &job, &old).await;

    assert!(first < second && second < third);

    // The original publisher resumes after its ownership check. Another
    // delayed publisher arrives last. The run KV may already be trimmed.
    let mut result = request::queued(&job, &old);
    for (lane, seq, status) in [
        (&old, first, BuildStatus::Pass),
        (&old, third, BuildStatus::Fail),
        (&spare, second, BuildStatus::Pass),
    ] {
        result.host.clone_from(&lane.label);
        result.status = status;
        store::publish_receipt(
            &bus,
            &lane.inbox,
            &job.reply_to,
            &result,
            job.issue,
            Some(Delivery(seq)),
        )
        .await
        .unwrap();
    }
    let wait = ["--json", "build", "wait", &job.id, "--timeout", "5s"];
    assert_cli(&hub, &wait, 1, &old.label, BuildStatus::Fail);

    // If the last lane expires, its earlier receipt cannot occupy recovery's
    // publication ID. Replaying terminal publication must produce just one note.
    handoff(&bus, &job, third, &old.label, None).await;
    result.host.clone_from(&old.label);
    result.status = BuildStatus::NotRun;
    for _ in 0..2 {
        store::publish_receipt(
            &bus,
            &old.inbox,
            &job.reply_to,
            &result,
            job.issue,
            Some(Expired(third)),
        )
        .await
        .unwrap();
    }
    assert_cli(&hub, &wait, 3, &old.label, BuildStatus::NotRun);
    let notes = bus
        .read_notes(&[job.reply_to], 1, 10, std::time::Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(notes.len(), 4);
}

#[tokio::test]
async fn status_reads_the_committed_run_while_a_sleeping_builder_has_a_local_final() {
    let (hub, bus, job) = setup("local-final").await;
    let old = builder("lab1");
    let mut result = request::queued(&job, &old);
    result.status = BuildStatus::Running;
    store::run_put(&bus, &result).await.unwrap();
    result.status = BuildStatus::Pass;
    let log_dir = hub.dir.0.join("work/builder/logs/lab1").join(&job.id);
    store::write_final(&log_dir, &result).unwrap();
    let status = ["--json", "build", "status", &job.id];
    assert_cli(&hub, &status, 0, &old.label, BuildStatus::Running);
    let seq = deliver(&bus, &job, &old).await;
    let spare = builder("spare");
    handoff(&bus, &job, seq, &old.label, Some(&spare.label)).await;
    store::run_put(&bus, &request::queued(&job, &spare))
        .await
        .unwrap();
    assert_cli(&hub, &status, 0, &spare.label, BuildStatus::Queued);
}

#[tokio::test]
async fn late_verdict_after_return_to_the_same_builder_cannot_judge_or_skip_the_build() {
    use super::{Proc, git};
    use hgl_ai_gh::builds::{VerdictState, verdict_state};
    use hgl_ai_proto::build::verdict_key;
    use std::{process::Stdio, time::Duration};

    let (hub, bus, mut job) = setup("late-verdict").await;
    let seed = hub.dir.0.join("seed");
    let remotes = hub.dir.0.join("remotes");
    std::fs::create_dir_all(&seed).unwrap();
    std::fs::create_dir_all(&remotes).unwrap();
    git(&seed, &["init", "--quiet", "-b", "main"]);
    git(&seed, &["commit", "--quiet", "--allow-empty", "-m", "base"]);
    git(
        &remotes,
        &[
            "clone",
            "--quiet",
            "--bare",
            seed.to_str().unwrap(),
            "demo.git",
        ],
    );
    job.head = git(&seed, &["rev-parse", "HEAD"]);
    job.base = Some(job.head.clone());
    job.verdict = Some(platform().into());
    let (_, rev) = store::recipe_put(
        &bus,
        "repo='demo'\n[[step]]\nname='check'\nrun='exit 0'\n",
        None,
    )
    .await
    .unwrap();
    let key = verdict_key(&job.repo, job.issue, platform(), &job.head, &job.head, rev);
    let gate = || {
        verdict_state(
            Some(&bus),
            None,
            &job.repo,
            job.issue,
            platform(),
            &job.head,
            &job.head,
        )
    };
    let a = builder("lab1");
    let b = builder("spare");
    let first = deliver(&bus, &job, &a).await;
    assert!(
        request::owns_delivery(&bus, &job, &a.label, first)
            .await
            .unwrap()
    );
    let (_, legacy_revision) = bus.state_last(&key).await.unwrap();
    let verdict_revision = bus
        .verdict_get(&key)
        .await
        .unwrap()
        .map_or(0, |e| e.revision);
    handoff(&bus, &job, first, &a.label, Some(&b.label)).await;
    let second = deliver(&bus, &job, &b).await;
    handoff(&bus, &job, second, &b.label, Some(&a.label)).await;
    let third = deliver(&bus, &job, &a).await;
    store::run_put(&bus, &request::queued(&job, &a))
        .await
        .unwrap();

    // A's first CAS completes after its label has returned. Both mirrors must
    // remain eligible for replacement, including an older untagged verdict.
    let legacy = format!("{} {} fail {} lab1 r{rev}", job.head, job.head, job.id);
    let stale = format!("{legacy}@{first}");
    bus.verdict_update(&key, &stale, verdict_revision)
        .await
        .unwrap();
    let observed = gate().await.unwrap();
    assert!(
        matches!(observed, VerdictState::Building(_)),
        "{observed:?}"
    );
    bus.state_update(&key, &legacy, legacy_revision)
        .await
        .unwrap();
    assert!(matches!(gate().await.unwrap(), VerdictState::Building(_)));

    let _builder = Proc(
        hub.cmd(&["builder", "run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let (reply, _) = bus
        // A watchdog: the builder provisions its lane before it takes the job (BUILD-19).
        .next_build_reply(&job.reply_to, third, Duration::from_secs(120))
        .await
        .unwrap()
        .expect("replacement receipt");
    let summary = store::parse_receipt(&reply.note, &job.id).unwrap();
    assert_eq!(summary.status, BuildStatus::Pass, "{:?}", summary.reason);
    assert_eq!(summary.steps.len(), 1);
    let tree = git(&seed, &["rev-parse", "HEAD^{tree}"]);
    // The base is the head itself, so the merged tree is also the base's (hgl-ai#2932).
    let pass = format!(
        "{} {} pass {} lab1 r{rev}@{third} tree={tree} base-tree={tree}",
        job.head, job.head, job.id
    );
    assert_eq!(gate().await.unwrap(), VerdictState::Pass(pass.clone()));
    assert_eq!(bus.state_get(&key).await.unwrap().unwrap().value, pass);
    assert_eq!(bus.verdict_get(&key).await.unwrap().unwrap().value, pass);
}

#[tokio::test]
async fn remote_run_drains_displaced_receipts_before_judging_the_current_delivery() {
    use hgl_ai_proto::build::run_key;
    use std::{process::Stdio, time::Duration};

    for expired in [true, false] {
        let (hub, bus, fixture) = setup("run-displaced").await;
        store::recipe_put(
            &bus,
            "repo='demo'\n[[step]]\nname='check'\nrun='exit 0'\n",
            None,
        )
        .await
        .unwrap();
        let old = builder("lab1");
        let spare = builder("spare");
        bus.builder_put(&old).await.unwrap();
        let run = hub
            .cmd(&[
                "--json",
                "build",
                "run",
                "demo",
                "--platform",
                platform(),
                "--head",
                &fixture.head,
                "--timeout",
                "15s",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (request, _) = bus
            .next_build_reply(&old.inbox, 0, Duration::from_secs(10))
            .await
            .unwrap()
            .unwrap();
        let job: BuildJob = serde_json::from_str(&request.note.body).unwrap();
        bus.builder_del(&old.label).await.unwrap();
        handoff(&bus, &job, request.seq, &old.label, Some(&spare.label)).await;
        let second = deliver(&bus, &job, &spare).await;
        handoff(&bus, &job, second, &spare.label, Some(&old.label)).await;
        let third = deliver(&bus, &job, &old).await;
        handoff(
            &bus,
            &job,
            third,
            &old.label,
            (!expired).then_some(spare.label.as_str()),
        )
        .await;
        bus.build_del(&run_key(&job.id)).await.unwrap();

        // No builders are registered. These three replies arrive together and
        // precede the current result on the same reply address.
        for (lane, seq) in [(&old, request.seq), (&spare, second), (&old, third)] {
            let mut s = request::queued(&job, lane);
            s.status = BuildStatus::Pass;
            store::publish_receipt(
                &bus,
                &lane.inbox,
                &job.reply_to,
                &s,
                job.issue,
                Some(Delivery(seq)),
            )
            .await
            .unwrap();
        }
        let (lane, generation, status) = if expired {
            (&old, Expired(third), BuildStatus::NotRun)
        } else {
            (
                &spare,
                Delivery(deliver(&bus, &job, &spare).await),
                BuildStatus::Fail,
            )
        };
        let mut s = request::queued(&job, lane);
        s.status = status;
        store::publish_receipt(
            &bus,
            &lane.inbox,
            &job.reply_to,
            &s,
            job.issue,
            Some(generation),
        )
        .await
        .unwrap();
        let out = run.wait_with_output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(status.exit_code()),
            "{}",
            text(&out)
        );
        let result: Summary = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!((result.status, result.host), (status, lane.label.clone()));
    }
}

#[tokio::test]
async fn builder_commits_final_run_before_publishing_reply_or_notify() {
    // Simulate a restart after the publication fence, so the refusal
    // exercises the final write even with the earlier fence in place.
    resume_with_run_writes_refused(true).await;
}

#[tokio::test]
async fn builder_retries_the_publication_fence_before_publishing_reply_or_notify() {
    resume_with_run_writes_refused(false).await;
}

async fn resume_with_run_writes_refused(sealed: bool) {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (hub, bus, mut job) = setup("commit-before-receipt").await;
    let notify = Seat::new("w5").unwrap();
    job.notify = Some(notify.clone());
    let lane = builder("lab1");
    let mut s = request::queued(&job, &lane);
    s.status = BuildStatus::Running;
    if sealed {
        s.reason = Some("publishing build result".into());
    }
    store::run_put(&bus, &s).await.unwrap();

    // Resume a locally completed delivery. Reject writes in the run bucket
    // while keeping reads of the run, the handoff journal and receipt publishes available.
    let dir = hub.dir.0.join("work/builder/logs/lab1").join(&job.id);
    s.status = BuildStatus::Pass;
    s.reason = None;
    store::write_final(&dir, &s).unwrap();
    std::fs::write(dir.join("request.json"), serde_json::to_vec(&job).unwrap()).unwrap();
    let cfg = Config::load(&hub.config).unwrap();
    let token = std::fs::read_to_string(&cfg.hub.token_file).unwrap();
    let client = async_nats::ConnectOptions::with_token(token.trim().into())
        .connect(&cfg.hub.url)
        .await
        .unwrap();
    let js = async_nats::jetstream::new(client);
    let stream = js.get_stream("KV_HGL_BUILD").await.unwrap();
    let normal = stream.cached_info().config.clone();
    let mut limited = normal.clone();
    limited.max_message_size = 64;
    js.update_stream(&limited).await.unwrap();
    let seq = deliver(&bus, &job, &lane).await;
    let start_builder = |stderr| {
        tokio::process::Command::from(hub.cmd(&["builder", "run"]))
            .env("HGL_AI_LOG", "warn")
            .stdout(Stdio::null())
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut builder = start_builder(Stdio::piped());
    let mut events = BufReader::new(builder.stderr.take().unwrap()).lines();
    let failure = if sealed {
        format!("writing run {}:", job.id)
    } else {
        format!("checking the stop request of {}:", job.id)
    };
    // A watchdog, not a deadline: a macOS session lane provisions its own rustup home at
    // its start before it takes the job (BUILD-19).
    tokio::time::timeout(Duration::from_secs(120), async {
        let mut attempts = 0;
        while let Some(line) = events.next_line().await.unwrap() {
            if line.contains(&failure) {
                attempts += 1;
                if attempts == 2 {
                    return;
                }
            }
        }
        panic!("builder exited before retrying {failure}");
    })
    .await
    .unwrap_or_else(|_| panic!("builder did not retry {failure}"));
    let recipients = [job.reply_to.clone(), notify];
    assert_eq!(
        store::run_get(&bus, &job.id).await.unwrap().unwrap().status,
        BuildStatus::Running
    );
    assert!(
        bus.read_notes(&recipients, seq, 10, Duration::ZERO)
            .await
            .unwrap()
            .is_empty(),
        "receipt published before final run commit"
    );

    // Stop between the local final and hub commit. JetStream redelivers the
    // same sequence to a fresh builder, which resumes the saved result.
    // SAFETY: the PID belongs to this test's live builder child.
    assert_eq!(
        unsafe { libc::kill(builder.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let status = tokio::time::timeout(Duration::from_secs(15), builder.wait())
        .await
        .expect("builder stopped")
        .unwrap();
    assert!(status.success());
    js.update_stream(&normal).await.unwrap();
    let mut restarted = start_builder(Stdio::inherit());
    for seat in &recipients {
        let (reply, msg_id) = bus
            .next_build_reply(seat, seq, Duration::from_secs(30))
            .await
            .unwrap()
            .expect("committed receipt");
        assert_eq!(msg_id, Some(format!("build-receipt-{seq}-{seat}")));
        assert_eq!(
            store::parse_receipt(&reply.note, &job.id).unwrap().status,
            BuildStatus::Pass
        );
        assert_eq!(
            store::run_get(&bus, &job.id).await.unwrap().unwrap().status,
            BuildStatus::Pass
        );
    }
    let revisions = bus
        .build_history(&hgl_ai_proto::build::run_key(&job.id))
        .await
        .unwrap();
    let runs: Vec<_> = revisions
        .iter()
        .map(|e| serde_json::from_slice::<Summary>(&e.value).unwrap())
        .collect();
    let (last, pending) = runs.split_last().unwrap();
    assert_eq!(last.status, BuildStatus::Pass);
    assert_eq!(last.reason, None);
    assert_eq!(pending.len(), if sealed { 1 } else { 2 });
    assert!(pending.iter().all(|r| r.status == BuildStatus::Running));
    assert_eq!(
        pending.last().unwrap().reason.as_deref(),
        Some("publishing build result")
    );
    assert_eq!(
        bus.read_notes(&recipients, seq, 10, Duration::ZERO)
            .await
            .unwrap()
            .len(),
        2
    );
    restarted.kill().await.unwrap();
}

#[tokio::test]
async fn auto_places_across_platforms_counts_pending_and_preserves_a_pin() {
    use hgl_ai_proto::build::Platform;
    let (hub, bus, fixture) = setup("auto-platform").await;
    store::recipe_put(
        &bus,
        "repo='demo'\n[[step]]\nname='check'\nrun='true'\nplatforms=['linux','macos']\n",
        None,
    )
    .await
    .unwrap();
    let mut full = builder("first");
    full.platform = Platform::Linux;
    let mut free = builder("second");
    free.platform = Platform::Macos;
    for lane in [&full, &free] {
        bus.builder_put(lane).await.unwrap();
    }
    // Scripted drain holds both inboxes for inspection without a worker.
    bus.state_put("mode", "drain").await.unwrap();
    deliver(&bus, &fixture, &full).await;
    for (args, expected) in [(vec![], &free), (vec!["--builder", "first"], &full)] {
        let mut cmd = vec![
            "--json",
            "build",
            "run",
            "demo",
            "--platform",
            "auto",
            "--steps",
            "check",
            "--head",
            &fixture.head,
            "--detach",
        ];
        cmd.extend(args);
        let out = hub.run(&cmd);
        assert!(out.status.success(), "{}", text(&out));
        let sent: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(sent["builder"], expected.label);
        let job = request::load(&bus, expected.clone())
            .await
            .unwrap()
            .queued
            .into_iter()
            .find(|q| q.job.id == sent["id"])
            .unwrap();
        assert_eq!(job.automatic, expected.label == free.label);
    }
    let out = hub.run(&["build", "list", "--limit", "1"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("linux 2, macos 1"), "{}", text(&out));
}
