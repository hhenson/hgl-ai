use super::*;
use crate::{CapMethod, Deps, Options, Statvfs};
use hgl_ai_config::{Binding, Config, SeatConfig};
use hgl_ai_proto::screen::{ScreenMode, ScreenRule};
use hgl_ai_proto::{Role, Runtime, parse_stamp, utc_now_stamp};
use hgl_ai_tree::{Git, Trees};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const DECISION: &str = "20261129T010000Z Use the existing web step for the report.";

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

fn note(kind: Kind, body: &str) -> Note {
    Note::new(seat("w5"), seat("tier-two"), kind, body)
}

fn binding(runtime: Runtime, model: &str) -> Binding {
    Binding {
        runtime,
        family: None,
        tier: None,
        model: Some(model.into()),
        effort: None,
    }
}

fn rule(id: &str, kind: Kind, action: ScreenAction, cites: &str, reply: &str) -> ScreenRule {
    ScreenRule {
        id: id.into(),
        kinds: vec![kind],
        roles: vec![Role::Implementor],
        when: "This note matches the routine situation.".into(),
        action,
        reply: reply.into(),
        cites: cites.into(),
        mode: ScreenMode::Shadow,
        expires: "20990101T000000Z".into(),
        retired_at: None,
    }
}

struct Broker {
    _dir: tempfile::TempDir,
    child: Child,
    url: String,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Broker {
    async fn start() -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        let child = match Command::new("nats-server")
            .args(["-js", "-p", "-1", "-a", "127.0.0.1", "-sd"])
            .arg(dir.path())
            .arg("--ports_file_dir")
            .arg(dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipped: nats-server is not on PATH");
                return None;
            }
            Err(e) => panic!("starting nats-server: {e}"),
        };
        let ports = dir.path().join(format!("nats-server_{}.ports", child.id()));
        let mut hub = Self {
            _dir: dir,
            child,
            url: String::new(),
        };
        hub.url = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&ports)
                    && let Ok(document) = serde_json::from_str::<serde_json::Value>(&text)
                    && let Some(url) = document["nats"][0].as_str()
                {
                    break url.to_owned();
                }
                assert!(hub.child.try_wait().unwrap().is_none());
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the test broker picked a port");
        Some(hub)
    }

    async fn bus(&self) -> Bus {
        Bus::connect_url(&self.url, None).await.unwrap()
    }
}

fn scripted_bridge(dir: &Path, bus: Bus, fallback: bool) -> Arc<Bridge<Bus>> {
    let script = dir.join("scripted-claude");
    let source = r#"#!/bin/sh
valid=
model=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --tools) [ -z "$2" ] && valid=yes; shift ;;
    --model) model=$2; shift ;;
  esac
  shift
done
[ "$valid" = yes ] || exit 2
printf '%s\n' "$model" >> "$0.calls"
input=$(cat)
printf '%s\n' '{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}'
case "$input" in
  *'quota sample'*) if [ "$model" = claude-test-first ]; then
     printf '%s\n' '{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"result":"usage limit"}'
     exit 1
   fi ;;
  *'broken sample'*) printf '%s\n' 'ghp_FakeSecretFromError' >&2; exit 1 ;;
  *'bad quote'*) printf '%s\n' '{"type":"result","subtype":"success","result":"{\"rule\":\"badquote\",\"action\":\"answer\",\"reply\":\"20261129T010000Z Invented ruling.\"}"}'; exit 0 ;;
  *'known build flaw'*) printf '%s\n' '{"type":"result","subtype":"success","result":"{\"rule\":\"knownblock\",\"action\":\"answer\",\"reply\":\"Record test#9 as a validation limit.\"}"}'; exit 0 ;;
  *'bad action'*) printf '%s\n' '{"type":"result","subtype":"success","result":"{\"rule\":\"progress\",\"action\":\"answer\",\"reply\":\"extra reply\"}"}'; exit 0 ;;
  *'existing report'*) printf '%s\n' '{"type":"result","subtype":"success","result":"{\"rule\":\"question\",\"action\":\"answer\",\"reply\":\"20261129T010000Z Use the existing web step for the report.\"}"}'; exit 0 ;;
esac
printf '%s\n' '{"type":"result","subtype":"success","result":"{\"rule\":\"progress\",\"action\":\"close\",\"reply\":\"\"}"}'
"#;
    std::fs::write(&script, source).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(script.with_extension("calls"), "").unwrap();

    let mut cfg = Config::new("test-host");
    cfg.paths.work_root = dir.join("work").to_string_lossy().into_owned();
    cfg.paths.data_dir = dir.join("data").to_string_lossy().into_owned();
    let first = binding(Runtime::Claude, "claude-test-first");
    cfg.seats.push(SeatConfig {
        name: seat("w5"),
        role: Role::Implementor,
        binding: first.clone(),
        fallback: vec![],
        memcap_gb: None,
        headless: false,
    });
    let mut bindings = vec![binding(Runtime::Codex, "gpt-test"), first];
    if fallback {
        bindings.push(binding(Runtime::Claude, "claude-test-fallback"));
    }
    cfg.screen = Some(hgl_ai_config::Screen {
        credential_file: "unused".into(),
        bindings,
    });
    let trees = Trees::new(&cfg, Git::default()).unwrap();
    let deps = Deps {
        closed: Arc::new(hgl_ai_tree::stale::Unknown),
        title: Arc::new(|_: &str, _: u64| panic!("the screen has no issue-title lookup")),
        disk: Arc::new(Statvfs),
    };
    let mut opts = Options::from_config(&cfg);
    opts.bins.insert(Runtime::Claude, script);
    opts.bins.insert(Runtime::Codex, dir.join("must-not-run"));
    opts.cap_method = Some(CapMethod::Rlimit);
    Bridge::new(cfg, bus, trees, deps, opts)
}

async fn seed(bus: &Bus) {
    for r in [
        rule("progress", Kind::Note, ScreenAction::Close, "test#9", ""),
        rule(
            "question",
            Kind::Question,
            ScreenAction::Answer,
            DECISION,
            DECISION,
        ),
        rule(
            "badquote",
            Kind::Question,
            ScreenAction::Answer,
            DECISION,
            "20261129T010000Z Invented ruling.",
        ),
        rule(
            "knownblock",
            Kind::Blocked,
            ScreenAction::Answer,
            "test#9",
            "Record test#9 as a validation limit.",
        ),
    ] {
        bus.screen_rule_update(&r, 0, None).await.unwrap();
    }
    bus.decision_update(DECISION, 0).await.unwrap();
    bus.state_put(
        "backlog",
        &format!(
            "# read {}\n# screen test 7\n# screen test 9\n",
            utc_now_stamp()
        ),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn live_screen_checks_forward_cases_and_quota_without_holding_originals() {
    let Some(hub) = Broker::start().await else {
        return;
    };
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    seed(&bus).await;
    let bridge = scripted_bridge(hub._dir.path(), hub.bus().await, true);
    let usage = UsageQueues::new();
    let screen = Screen {
        bridge: &bridge,
        bus: &bus,
        controller: controller.clone(),
        usage: &usage,
        cadence: CADENCE,
    };
    let mut intake = bus.inbox(&Seat::screen()).await.unwrap();
    let mut originals = bus.inbox(&controller).await.unwrap();

    let mut owner = note(Kind::Note, "Routine text");
    owner.sender = Seat::owner();
    let mut console = note(Kind::Note, "Routine text");
    console.sender = Seat::new("console").unwrap();
    let mut spec = note(Kind::Note, "Routine update");
    spec.repo = Some("hgl_spec".into());
    let mut core = spec.clone();
    core.repo = Some("hgl_core".into());
    let mut security = note(Kind::Note, "Routine update");
    security.repo = Some("test".into());
    security.issue = 34;
    let mut scope = note(Kind::Question, "What is the existing report?");
    scope.repo = Some("test".into());
    scope.issue = 9;
    let mut followup = note(Kind::Note, "More about the report");
    followup.repo = Some("test".into());
    followup.issue = 9;
    let mut receipt = note(Kind::Receipt, "Clean");
    receipt.head = Some("a".repeat(40));
    let mut findings = receipt.clone();
    findings.body = "Later findings".into();
    let mut alien = note(Kind::Note, "Routine update");
    alien.sender = seat("unknown");
    let cases = [
        (owner, ScreenAction::Forward, "none"),
        (console, ScreenAction::Forward, "none"),
        (
            note(Kind::Note, "[bridge] Dead letter"),
            ScreenAction::Forward,
            "none",
        ),
        (
            note(Kind::Note, "PARTIAL or failover"),
            ScreenAction::Forward,
            "none",
        ),
        (spec, ScreenAction::Forward, "none"),
        (core, ScreenAction::Forward, "none"),
        (security, ScreenAction::Forward, "none"),
        (receipt, ScreenAction::Forward, "none"),
        (findings, ScreenAction::Forward, "none"),
        (alien, ScreenAction::Forward, "none"),
        (
            note(Kind::Question, "This is a bad quote"),
            ScreenAction::Forward,
            "claude-test-first",
        ),
        (
            note(Kind::Note, "bad action"),
            ScreenAction::Forward,
            "claude-test-first",
        ),
        (
            note(Kind::Note, "quota sample"),
            ScreenAction::Close,
            "claude-test-fallback",
        ),
        (
            note(Kind::Note, "broken sample"),
            ScreenAction::Forward,
            "claude-test-first",
        ),
        (
            note(Kind::Note, "key ghp_FakeSecretFromBody"),
            ScreenAction::Forward,
            "none",
        ),
        (
            note(Kind::Done, "No eligible rule"),
            ScreenAction::Forward,
            "none",
        ),
        (
            note(Kind::Blocked, "known build flaw"),
            ScreenAction::Answer,
            "claude-test-first",
        ),
        (scope, ScreenAction::Answer, "claude-test-first"),
        (followup, ScreenAction::Forward, "none"),
    ];
    let mut expected = Vec::new();
    for (n, action, model) in cases {
        let seq = bus.send(&n).await.unwrap().seq;
        let original = originals
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!((original.seq, &original.note), (seq, &n));
        original.ack().await.unwrap();
        screen.step(&mut intake).await.unwrap();
        if bus.screen_log_get(seq).await.unwrap().is_none() {
            screen.step(&mut intake).await.unwrap(); // a due digest ran first
        }
        let log = bus.screen_log_get(seq).await.unwrap().unwrap();
        assert_eq!(
            (log.action, log.model.as_str(), log.mode),
            (action, model, ScreenMode::Shadow),
            "{}",
            n.body
        );
        expected.push(seq);
        // Drain only the digest when it becomes due, to keep the next read an original.
        if expected.len() == DIGEST_SIZE {
            screen.step(&mut intake).await.unwrap();
            let digest = originals
                .fetch(1, Duration::from_secs(2))
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(digest.note.sender, Seat::screen());
            assert_eq!(digest.note.body.lines().count(), 1 + DIGEST_SIZE);
            for seq in expected.drain(..) {
                assert!(digest.note.body.contains(&format!("seq {seq} |")));
            }
            digest.ack().await.unwrap();
        }
    }

    let calls = std::fs::read_to_string(hub._dir.path().join("scripted-claude.calls")).unwrap();
    assert_eq!(
        calls.lines().count(),
        7,
        "each protected case bypasses the runtime"
    );
    let once = scripted_bridge(hub._dir.path(), hub.bus().await, false);
    let worker = Screen {
        bridge: &once,
        ..screen
    };
    let mut quota = note(Kind::Note, "quota sample without fallback");
    quota.repo = Some("test".into());
    quota.issue = 7;
    let seq = bus.send(&quota).await.unwrap().seq;
    worker.step(&mut intake).await.unwrap();
    let log = bus.screen_log_get(seq).await.unwrap().unwrap();
    assert_eq!(
        (log.action, log.model.as_str()),
        (ScreenAction::Forward, "claude-test-first")
    );

    let mut late = Delivery::detached(12345, 1, note(Kind::Note, "Routine again"));
    late.published_at -= chrono::Duration::minutes(10);
    let log = worker
        .classify(&late, &policy::matter(&late.note), CADENCE)
        .await;
    assert_eq!(
        (log.action, log.model.as_str()),
        (ScreenAction::Forward, "none")
    );
    assert!(
        bus.peek(&seat("w5"), 10, Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn live_screen_resumes_each_write_and_flushes_the_timed_digest_once() {
    let Some(hub) = Broker::start().await else {
        return;
    };
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    let bridge = scripted_bridge(hub._dir.path(), hub.bus().await, true);
    let usage = UsageQueues::new();
    let mut intake = bus.inbox(&Seat::screen()).await.unwrap();
    let n = note(Kind::Question, "What is the existing report?");
    let seq = bus.send(&n).await.unwrap().seq;
    let delivery = intake
        .fetch(1, Duration::from_secs(2))
        .await
        .unwrap()
        .pop()
        .unwrap();

    // Stop after the log, before the matter marker or the digest outbox.
    let saved = ScreenLog {
        seq,
        rule: Some("question".into()),
        action: ScreenAction::Answer,
        reply: DECISION.into(),
        mode: ScreenMode::Shadow,
        model: "saved-model".into(),
    };
    bus.screen_log_put(&saved).await.unwrap();
    let restarted_bus = hub.bus().await;
    let screen = Screen {
        bridge: &bridge,
        bus: &restarted_bus,
        controller: controller.clone(),
        usage: &usage,
        cadence: CADENCE,
    };
    screen
        .record(&mut Digest::default(), 0, &delivery)
        .await
        .unwrap();
    assert_eq!(bus.screen_log_get(seq).await.unwrap(), Some(saved));
    assert_eq!(
        bus.screen_answered(&policy::matter(&n)).await.unwrap(),
        Some(seq)
    );

    // Stop after the outbox, before acknowledging. Redelivery sees the durable cursor.
    delivery.nak(Duration::ZERO).await.unwrap();
    drop(intake);
    let mut intake = restarted_bus.inbox(&Seat::screen()).await.unwrap();
    screen.step(&mut intake).await.unwrap();
    let (mut pending, rev): (Digest, _) = bus.screen_digest_get().await.unwrap().unwrap();
    assert_eq!(pending.rows.len(), 1);
    pending.opened = Some(Utc::now() - chrono::Duration::minutes(10));
    bus.screen_digest_put(&pending, rev).await.unwrap();

    // Stop after the digest publish, before clearing the outbox.
    let digest = Note::new(
        Seat::screen(),
        controller.clone(),
        Kind::Note,
        "published before restart",
    );
    bus.screen_send_digest(&bridge.bus, &digest, &format!("screen-shadow.{seq}.{seq}"))
        .await
        .unwrap();
    screen.step(&mut intake).await.unwrap();
    let (cleared, _): (Digest, _) = bus.screen_digest_get().await.unwrap().unwrap();
    assert!(cleared.rows.is_empty());
    assert_eq!(cleared.through, seq);
    let mut inbox = bus.inbox(&controller).await.unwrap();
    let all = inbox.fetch(10, Duration::from_secs(2)).await.unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].note, n);
    assert_eq!(all[1].note, digest);

    // A separate process/connection cannot run the same screen seat under this lease.
    let second = hub.bus().await;
    let key = seat_lock_key(&Seat::screen());
    let (a, b) = tokio::join!(
        bus.lock_acquire(&key, "one"),
        second.lock_acquire(&key, "two")
    );
    let (lease, held) = match (a, b) {
        (Ok(lease), Err(held)) | (Err(held), Ok(lease)) => (lease, held),
        _ => panic!("exactly one screen owner must win"),
    };
    assert!(matches!(held, hgl_ai_bus::BusError::Held { .. }));
    assert!(lease.release().await.unwrap());
}

#[test]
fn protected_requests_and_late_notes_do_not_reach_the_model() {
    let cfg = Config::new("test-host");
    let now = parse_stamp("20261129T063000Z").unwrap();
    for body in [
        "Please make a ruling",
        "Permission to proceed",
        "Please share the secret",
        "Merge current head",
        "Deploy it today",
        "Need an owner decision",
        "https://example.test/?token=test",
        "Should I do this?",
    ] {
        assert!(
            policy::mandatory(&note(Kind::Note, body), &cfg, now, now),
            "{body}"
        );
    }
    let text = "# read 20261129T062900Z\n# screen test 1\n";
    assert!(policy::screenable("test", 1, text, now));
    assert!(!policy::screenable("test", 2, text, now));
    assert!(!policy::screenable(
        "test",
        1,
        text,
        now + chrono::Duration::minutes(15)
    ));
}
