use super::{Hub, platform, text};
use hgl_ai_build::{request, store};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hgl_ai_proto::Seat;
use hgl_ai_proto::build::{
    BuildJob, BuildStatus, BuilderRecord, Summary, new_build_id, reply_seat,
};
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
        verdict: None,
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

async fn deliver(bus: &Bus, job: &BuildJob, lane: &BuilderRecord) -> u64 {
    let note = request::note(Seat::new("controller").unwrap(), lane, job).unwrap();
    bus.send_with_id(&note, &new_build_id()).await.unwrap().seq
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
        .next_build_reply(&job.reply_to, third, Duration::from_secs(30))
        .await
        .unwrap()
        .expect("replacement receipt");
    let summary = store::parse_receipt(&reply.note, &job.id).unwrap();
    assert_eq!(summary.status, BuildStatus::Pass, "{:?}", summary.reason);
    assert_eq!(summary.steps.len(), 1);
    let pass = format!(
        "{} {} pass {} lab1 r{rev}@{third}",
        job.head, job.head, job.id
    );
    assert_eq!(gate().await.unwrap(), VerdictState::Pass(pass.clone()));
    assert_eq!(bus.state_get(&key).await.unwrap().unwrap().value, pass);
    assert_eq!(bus.verdict_get(&key).await.unwrap().unwrap().value, pass);
}
