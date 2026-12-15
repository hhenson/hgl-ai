use super::*;
#[cfg(feature = "integration-tests")]
use crate::tests::trees_of;
#[cfg(feature = "integration-tests")]
use crate::{Deps, Service};
#[cfg(feature = "integration-tests")]
use hgl_ai_bridge::{CapMethod, Options, Statvfs, holder, testing};
use hgl_ai_config::Config;
#[cfg(feature = "integration-tests")]
use hgl_ai_config::{Binding, SeatConfig};
use hgl_ai_proto::screen::{ScreenMode, ScreenRule};
use hgl_ai_proto::{Role, Runtime, parse_stamp, utc_now_stamp};
#[cfg(feature = "integration-tests")]
use hgl_ai_tree::Git;
#[cfg(feature = "integration-tests")]
use std::os::unix::fs::PermissionsExt;
#[cfg(feature = "integration-tests")]
use std::path::Path;
#[cfg(feature = "integration-tests")]
use std::process::Command;

const DECISION: &str = "20261129T010000Z Use the existing web step for the report.";

fn seat(name: &str) -> Seat {
    Seat::new(name).unwrap()
}

fn note(kind: Kind, body: &str) -> Note {
    Note::new(seat("w5"), seat("tier-two"), kind, body)
}

#[cfg(feature = "integration-tests")]
fn binding(runtime: Runtime, model: &str) -> Binding {
    Binding {
        profile: None,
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
        checks: String::new(),
        does: String::new(),
        escalate: String::new(),
        act_thread: None,
        shadow_reason: None,
    }
}

#[cfg(feature = "integration-tests")]
struct Broker {
    _inner: hgl_ai_test_hub::TestHub,
    url: String,
}

#[cfg(feature = "integration-tests")]
impl Broker {
    async fn start() -> Self {
        let inner = hgl_ai_test_hub::HubOptions::flags()
            .require(true)
            .try_start()
            .expect("nats-server is required on PATH in the integration tier");
        let url = inner.url().to_string();
        Self { _inner: inner, url }
    }

    fn dir(&self) -> &Path {
        self._inner.dir()
    }

    async fn bus(&self) -> Bus {
        Bus::connect_url(&self.url, None).await.unwrap()
    }
}

#[cfg(feature = "integration-tests")]
fn scripted_bridge(dir: &Path, bus: Bus, fallback: bool) -> Arc<Bridge<Bus>> {
    let work = dir.join("data/screen");
    std::fs::create_dir_all(&work).unwrap();
    let script = work.join("scripted-claude");
    let source = r#"#!/bin/sh
[ "$BROWSER:$GH_BROWSER:$GH_PROMPT_DISABLED" = /usr/bin/false:/usr/bin/false:1 ] || exit 2
[ -p /dev/fd/0 ] && ! (exec </dev/tty) 2>/dev/null || exit 2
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
case "$PWD" in */data/screen) ;; *) exit 2 ;; esac
case "$input" in *'"role":"implementor"'*) ;; *) exit 2 ;; esac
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
  *'near digest'*)
    if [ -p "$0.started" ] && [ -p "$0.release" ]; then
      printf 'started\n' > "$0.started"
      IFS= read -r _ < "$0.release"
    fi
    ;;
  *'slow sample'*) touch "$0.started"; sleep 30 ;;
esac
printf '%s\n' '{"type":"result","subtype":"success","result":"```json\n{\"rule\":\"progress\",\"action\":\"close\",\"reply\":\"\"}\n```"}'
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
        cost: None,
        qualities: Vec::new(),
        fallback: vec![],
        memcap_gb: None,
        headless: false,
    });
    let mut bindings = vec![
        binding(Runtime::Agy, "unsupported-agy"),
        binding(Runtime::Codex, "gpt-test"),
        first,
    ];
    if fallback {
        bindings.push(binding(Runtime::Claude, "claude-test-fallback"));
    }
    cfg.screen = Some(hgl_ai_config::Screen {
        credential_file: "unused".into(),
        bindings,
    });
    let trees = trees_of(&cfg, Git::default());
    let deps = Deps {
        closed: Arc::new(hgl_ai_tree::stale::Unknown),
        pr: Arc::new(hgl_ai_tree::stale::Unknown),
        title: Arc::new(|_: &str, _: u64| panic!("the screen has no issue-title lookup")),
        pulls: Arc::new(hgl_ai_tree::stale::Unknown),
        ready: Arc::new(hgl_ai_tree::stale::Unknown),
    };
    let mut opts = Options::from_config(&cfg);
    opts.scripted_cli_root = Some(work);
    std::fs::create_dir_all(dir.join(".claude")).unwrap();
    std::fs::write(
        dir.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture"}}"#,
    )
    .unwrap();
    opts.usage_sources.credentials = hgl_ai_usage::auth::ProbeCredentials::new(Some(dir), |_| None);
    opts.heartbeat_every = Duration::from_millis(100);
    opts.bins.insert(Runtime::Claude, script);
    opts.bins.insert(Runtime::Codex, dir.join("must-not-run"));
    opts.cap_method = Some(CapMethod::Rlimit);
    Bridge::new(cfg, bus, Service::new(trees, deps), Arc::new(Statvfs), opts)
}

#[cfg(feature = "integration-tests")]
async fn seed(bus: &Bus) {
    for r in [
        rule("progress", Kind::Note, ScreenAction::Close, "test#9", ""),
        rule(
            "question",
            Kind::Note,
            ScreenAction::Answer,
            "test#9",
            DECISION,
        ),
    ] {
        bus.screen_rule_update(&r, 0, None).await.unwrap();
    }
    let decisions = format!(
        "{DECISION}\n{}",
        "A newer entry for the audit.\n".repeat(22)
    );
    assert!(!policy::tail(&decisions).contains(&DECISION.to_owned()));
    bus.decision_update(&decisions, 0).await.unwrap();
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

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_screen_checks_forward_cases_and_quota_without_holding_originals() {
    let hub = Broker::start().await;
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    seed(&bus).await;
    let bridge = scripted_bridge(hub.dir(), hub.bus().await, true);
    let usage = UsageQueues::new();
    let (_serve, mut stop) = watch::channel(false);
    let screen = Screen {
        bridge: &bridge,
        bus: &bus,
        controller: controller.clone(),
        usage: &usage,
        cadence: CADENCE,
        digest_due: None,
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
    let mut scope = note(Kind::Note, "What is the existing report?");
    scope.repo = Some("test".into());
    scope.issue = 9;
    let mut followup = note(Kind::Note, "More about the report");
    followup.repo = Some("test".into());
    followup.issue = 9;
    let mut receipt = note(Kind::Receipt, "Clean");
    receipt.head = Some("a".repeat(40));
    let mut findings = receipt.clone();
    findings.body = "Later findings".into();
    // A handled note makes a later note of the same sender and repository a follow-up
    // (item 7), so the case that is handled has a repository of its own.
    let mut quota_sample = note(Kind::Note, "quota sample");
    quota_sample.repo = Some("quota".into());
    let mut alien = note(Kind::Note, "Routine update");
    alien.sender = seat("unknown");
    let cases = [
        (owner, ScreenAction::Wake, "none"),
        (console, ScreenAction::Wake, "none"),
        (
            note(Kind::Note, "[bridge] Dead letter"),
            ScreenAction::Wake,
            "none",
        ),
        (
            note(Kind::Note, "Need a ruling on the release"),
            ScreenAction::Wake,
            "none",
        ),
        // Notes on the spec repositories are no longer on the fixed list.
        (spec, ScreenAction::Close, "claude-test-first"),
        (core, ScreenAction::Close, "claude-test-first"),
        (security, ScreenAction::Wake, "none"),
        (receipt, ScreenAction::Wake, "none"),
        (findings, ScreenAction::Wake, "none"),
        (alien, ScreenAction::Wake, "none"),
        // A question, a blocked or an answer never reaches the model.
        (
            note(Kind::Question, "This is a bad quote"),
            ScreenAction::Wake,
            "none",
        ),
        (
            note(Kind::Note, "bad action"),
            ScreenAction::Wake,
            "claude-test-first",
        ),
        (quota_sample, ScreenAction::Close, "claude-test-fallback"),
        (
            note(Kind::Note, "broken sample"),
            ScreenAction::Wake,
            "claude-test-first",
        ),
        (
            note(Kind::Note, "key ghp_FakeSecretFromBody"),
            ScreenAction::Wake,
            "none",
        ),
        (
            note(Kind::Done, "No eligible rule"),
            ScreenAction::Wake,
            "none",
        ),
        (
            note(Kind::Blocked, "known build flaw"),
            ScreenAction::Wake,
            "none",
        ),
        (
            note(Kind::Answer, "existing report"),
            ScreenAction::Wake,
            "none",
        ),
        (scope, ScreenAction::Answer, "claude-test-first"),
        (followup, ScreenAction::Wake, "none"),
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
        screen.step(&mut intake, &mut stop).await.unwrap();
        if bus.screen_log_get(seq).await.unwrap().is_none() {
            screen.step(&mut intake, &mut stop).await.unwrap(); // a due digest ran first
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
            screen.step(&mut intake, &mut stop).await.unwrap();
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

    let calls =
        std::fs::read_to_string(hub.dir().join("data/screen/scripted-claude.calls")).unwrap();
    assert_eq!(
        calls.lines().count(),
        7,
        "each protected case bypasses the runtime"
    );
    // Removing the screen account's credential must stop the next model call.
    std::fs::remove_file(hub.dir().join(".claude/.credentials.json")).unwrap();
    assert!(
        screen
            .ask(0, "signed out", Duration::from_secs(2))
            .await
            .unwrap()
            .1
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(hub.dir().join("data/screen/scripted-claude.calls")).unwrap(),
        calls
    );

    let once = scripted_bridge(hub.dir(), hub.bus().await, false);
    let worker = Screen {
        bridge: &once,
        ..screen
    };
    let mut quota = note(Kind::Note, "quota sample without fallback");
    quota.repo = Some("test".into());
    quota.issue = 7;
    let seq = bus.send(&quota).await.unwrap().seq;
    worker.step(&mut intake, &mut stop).await.unwrap();
    let log = bus.screen_log_get(seq).await.unwrap().unwrap();
    assert_eq!(
        (log.action, log.model.as_str()),
        (ScreenAction::Wake, "claude-test-first")
    );

    let mut late = Delivery::detached(12345, 1, note(Kind::Note, "Routine again"));
    late.published_at -= chrono::Duration::minutes(10);
    let log = worker.classify(&late, &policy::matter(&late.note)).await;
    assert_eq!(
        (log.action, log.model.as_str()),
        (ScreenAction::Wake, "none")
    );
    assert!(
        bus.peek(&seat("w5"), 10, Duration::ZERO)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Fixed-list item 7: a later note on a matter the first stage handled goes to the main
/// controller, whichever action it took. A wake handled nothing.
#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_a_follow_up_after_each_handled_action_is_fixed_list_item_7() {
    let hub = Broker::start().await;
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    let bridge = scripted_bridge(hub.dir(), hub.bus().await, true);
    let usage = UsageQueues::new();
    let screen = Screen {
        bridge: &bridge,
        bus: &bus,
        controller: controller.clone(),
        usage: &usage,
        cadence: CADENCE,
        digest_due: None,
    };
    let mut intake = bus.inbox(&Seat::screen()).await.unwrap();
    let cases = [
        (ScreenAction::Close, "", true),
        (ScreenAction::Answer, "Use the existing step.", true),
        (ScreenAction::Review, "", true),
        (ScreenAction::Sendback, "", true),
        (ScreenAction::LandAsk, "", true),
        (ScreenAction::Batch, "", true),
        (ScreenAction::Wake, "", false),
    ];
    for (n, (action, reply, handled)) in cases.into_iter().enumerate() {
        // One matter for each action: a repository and issue of its own.
        let mut first = note(Kind::Note, "routine progress");
        first.repo = Some("test".into());
        first.issue = 100 + n as u64;
        let matter = policy::matter(&first);
        let seq = bus.send(&first).await.unwrap().seq;
        let delivery = intake
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(delivery.seq, seq);
        let saved = ScreenLog {
            seq,
            rule: (action != ScreenAction::Wake).then(|| "progress".into()),
            action,
            reply: reply.into(),
            mode: ScreenMode::Shadow,
            model: "saved-model".into(),
        };
        bus.screen_log_put(&saved).await.unwrap();
        let (mut digest, revision) = bus
            .screen_digest_get()
            .await
            .unwrap()
            .unwrap_or_else(|| (Digest::default(), 0));
        screen
            .record(&mut digest, revision, &delivery)
            .await
            .unwrap();
        delivery.ack().await.unwrap();

        let mut next = first.clone();
        next.body = "more on it".into();
        bus.send(&next).await.unwrap();
        let later = intake
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            screen.forced(&later, &matter).await,
            Some(handled),
            "{action:?}"
        );
        later.ack().await.unwrap();
    }
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_screen_resumes_each_write_and_flushes_the_timed_digest_once() {
    let hub = Broker::start().await;
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    let bridge = scripted_bridge(hub.dir(), hub.bus().await, true);
    let usage = UsageQueues::new();
    let (_serve, mut stop) = watch::channel(false);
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
        digest_due: None,
    };
    screen
        .record(&mut Digest::default(), 0, &delivery)
        .await
        .unwrap();
    assert_eq!(bus.screen_log_get(seq).await.unwrap(), Some(saved));
    assert_eq!(
        bus.screen_answered(&policy::matter(&n))
            .await
            .unwrap()
            .map(|a| a.seq),
        Some(seq)
    );

    // Stop after the outbox, before acknowledging. Redelivery sees the durable cursor.
    delivery.nak(Duration::ZERO).await.unwrap();
    drop(intake);
    let mut intake = restarted_bus.inbox(&Seat::screen()).await.unwrap();
    screen.step(&mut intake, &mut stop).await.unwrap();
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
    bus.screen_send_digest(bridge.bus(), &digest, &format!("screen-shadow.{seq}.{seq}"))
        .await
        .unwrap();
    screen.step(&mut intake, &mut stop).await.unwrap();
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

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_screen_recovers_a_dead_lease_and_naks_on_shutdown_or_lease_loss() {
    for lease_loss in [false, true] {
        let hub = Broker::start().await;
        let admin = hub.bus().await;
        let controller = seat("tier-two");
        admin
            .provision_for(Default::default(), Some(&controller))
            .await
            .unwrap();
        seed(&admin).await;
        let bridge = scripted_bridge(hub.dir(), hub.bus().await, true);
        let key = seat_lock_key(&Seat::screen());
        let mut dead = Command::new("true").spawn().unwrap();
        let pid = dead.id();
        dead.wait().unwrap();
        let stale = format!(
            "test-host pid {pid} (bridge) id {}",
            testing::host_id(&bridge)
        );
        let _stale = admin.lock_acquire(&key, &stale).await.unwrap();
        let (shutdown, stopped) = watch::channel(false);
        let worker = tokio::spawn(run_screen(
            bridge.clone(),
            hub.bus().await,
            controller.clone(),
            stopped,
        ));
        let seq = admin
            .send(&note(Kind::Note, "slow sample"))
            .await
            .unwrap()
            .seq;
        let started = hub.dir().join("data/screen/scripted-claude.started");
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                assert!(!worker.is_finished());
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // The local file lock prevents another service on this host from adopting
        // a lease whose holder points at this process.
        let (_other_stop, other_stopped) = watch::channel(false);
        assert!(matches!(
            run_screen(bridge.clone(), hub.bus().await, controller.clone(), other_stopped).await,
            Err(BridgeError::Invalid(message)) if message == "the local screen seat is already held"
        ));

        let mut intake = admin.shadow_inbox(&controller).await.unwrap();
        let check_blocked =
            tokio::time::timeout(Duration::from_secs(2), intake.fetch(1, Duration::ZERO))
                .await
                .unwrap()
                .unwrap();
        assert!(check_blocked.is_empty());
        let replacement = if lease_loss {
            let held = holder::holder(&bridge.config().host, testing::host_id(&bridge), "bridge");
            Some(
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        match admin.lock_take_over(&key, "replacement", &held).await {
                            Ok(lease) => break lease,
                            Err(hgl_ai_bus::BusError::Held { holder, .. }) if holder == held => {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            Err(error) => panic!("unexpected takeover error: {error}"),
                        }
                    }
                })
                .await
                .expect("replacement did not acquire the lease before the deadline"),
            )
        } else {
            shutdown.send_replace(true);
            None
        };
        let end = tokio::time::timeout(Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end.is_err(), lease_loss);
        let retried = intake
            .fetch(1, Duration::from_secs(2))
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!((retried.seq, retried.delivered), (seq, 2));
        assert!(admin.screen_log_get(seq).await.unwrap().is_none());
        retried.ack().await.unwrap();
        if let Some(lease) = replacement {
            assert!(lease.release().await.unwrap());
        }
    }
}

#[cfg(feature = "integration-tests")]
fn make_fifo(path: &Path) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let cpath = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `cpath` is a valid NUL-terminated path for `mkfifo`.
    assert_eq!(
        unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) },
        0,
        "mkfifo {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

#[cfg(feature = "integration-tests")]
#[tokio::test]
async fn live_due_digest_does_not_cut_short_a_fresh_turn() {
    use std::io::{BufRead, BufReader, Write};

    let hub = Broker::start().await;
    let bus = hub.bus().await;
    let controller = seat("tier-two");
    bus.provision_for(Default::default(), Some(&controller))
        .await
        .unwrap();
    seed(&bus).await;
    let mut intake = bus.shadow_inbox(&controller).await.unwrap();
    let mut originals = bus.inbox(&controller).await.unwrap();
    let bridge = scripted_bridge(hub.dir(), hub.bus().await, true);
    let started_path = hub.dir().join("data/screen/scripted-claude.started");
    let release_path = hub.dir().join("data/screen/scripted-claude.release");
    make_fifo(&started_path);
    make_fifo(&release_path);
    // Open both FIFOs read+write so neither side blocks on open and dropping the
    // release handle on unwind still unblocks the child process (hgl-ai#1961).
    let started_fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&started_path)
        .unwrap();
    let mut started_unblock = started_fifo.try_clone().unwrap();
    let mut release_fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&release_path)
        .unwrap();

    let usage = UsageQueues::new();
    let (_serve, mut stop) = watch::channel(false);
    let due = Arc::new(tokio::sync::Notify::new());
    let screen = Screen {
        bridge: &bridge,
        bus: &bus,
        controller,
        usage: &usage,
        cadence: CADENCE,
        digest_due: Some(due.clone()),
    };
    let old = bus
        .send(&note(Kind::Done, "Earlier update"))
        .await
        .unwrap()
        .seq;
    // With `digest_due` set, `screen.step` waits directly on the broker delivery event
    // (`Duration::MAX`) rather than returning on a short `FETCH_POLL` expiry.
    screen.step(&mut intake, &mut stop).await.unwrap();
    assert!(bus.screen_log_get(old).await.unwrap().is_some());
    let fresh = bus
        .send(&note(Kind::Note, "near digest"))
        .await
        .unwrap()
        .seq;
    for _expected in [old, fresh] {
        let original = originals
            .fetch(1, Duration::MAX)
            .await
            .unwrap()
            .pop()
            .unwrap();
        original.ack().await.unwrap();
    }
    let (stepped, ()) = tokio::join!(
        async {
            let res = screen.step(&mut intake, &mut stop).await;
            if res.is_err() {
                let _ = started_unblock.write_all(b"error\n");
            }
            res
        },
        async {
            let line = tokio::task::spawn_blocking(move || {
                let mut reader = BufReader::new(started_fifo);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                line
            })
            .await
            .unwrap();
            assert_eq!(line.trim(), "started");
            // The fresh turn is actively running inside `Screen::record`; trigger the
            // due digest flush and observe it while `fresh` is still unrecorded.
            due.notify_one();
            let digest = originals
                .fetch(1, Duration::MAX)
                .await
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(digest.note.sender, Seat::screen());
            assert!(digest.note.body.contains(&format!("seq {old} |")));
            assert!(bus.screen_log_get(fresh).await.unwrap().is_none());
            digest.ack().await.unwrap();
            release_fifo.write_all(b"go\n").unwrap();
            release_fifo.flush().unwrap();
        }
    );
    stepped.unwrap();
    assert_eq!(
        bus.screen_log_get(fresh).await.unwrap().unwrap().action,
        ScreenAction::Close
    );
}

#[test]
fn protected_requests_and_late_notes_do_not_reach_the_model() {
    let cfg = Config::new("test-host");
    let now = parse_stamp("20261129T063000Z").unwrap();
    let arrival = |published, handled_before| policy::Arrival {
        subject: "hgl.notes.tier-two",
        published,
        now,
        handled_before,
    };
    let forced = |note: &Note| policy::mandatory(note, &cfg, &arrival(now, false));
    for body in [
        "Please make a ruling",
        "Permission to proceed",
        "Please share the secret",
        "Deploy it today",
        "Need an owner decision",
        "Please force-merge #246",
        "https://example.test/?token=test",
        "Should I do this?",
    ] {
        assert!(forced(&note(Kind::Note, body)), "{body}");
    }
    // The flow the first stage owns is no longer on the list, wherever it is written.
    for (kind, body, repo) in [
        (Kind::Ready, "Ready: hgl_core#4 head abc", Some("hgl_core")),
        (Kind::Receipt, "clean", None),
        (Kind::Note, "Review hgl_spec work", Some("hgl_spec")),
        (Kind::Note, "Please land #246", None),
        (Kind::Note, "Merge current head", None),
    ] {
        let mut n = note(kind, body);
        n.repo = repo.map(str::to_owned);
        assert!(!forced(&n), "{body}");
    }
    let mut landed = note(Kind::Note, "[coord] Landed: an ordinary PR");
    landed.sender = seat(&cfg.github.coord_seat);
    assert!(!forced(&landed));
    landed.body = "[coord] Escalated to controller: alpha#7".into();
    assert!(forced(&landed));
    // Bounds that keep a note out of a prompt, and a second note on a handled matter.
    let routine = note(Kind::Note, "routine");
    assert!(!forced(&routine));
    assert!(policy::mandatory(&routine, &cfg, &arrival(now, true)));
    let stale = now - chrono::Duration::minutes(10);
    assert!(policy::mandatory(&routine, &cfg, &arrival(stale, false)));
    assert!(forced(&note(Kind::Note, &"x ".repeat(5000))));
    let mut operator = note(Kind::Note, "routine");
    operator.sender = seat("operator");
    assert!(forced(&operator));
    let test_seed = format!("SU{}", "A".repeat(56));
    for wrapped in [
        format!("Found `{test_seed}`"),
        format!("Found \"{test_seed}\","),
        format!("Found key:{test_seed}."),
    ] {
        assert!(forced(&note(Kind::Note, &wrapped)));
    }
    let text = "# read 20261129T062900Z\n# screen test 1\n";
    assert!(policy::screenable("test", 1, text, now));
    assert!(policy::screenable(
        "test",
        1,
        text,
        now + chrono::Duration::minutes(18)
    ));
    assert!(!policy::screenable("test", 2, text, now));
    assert!(!policy::screenable(
        "test",
        1,
        text,
        now + chrono::Duration::minutes(19)
    ));
}

#[test]
fn rules_apply_to_the_flow_and_never_to_the_fixed_kinds() {
    let now = Utc::now();
    let eligible = |rule: &ScreenRule, kind| policy::eligible(rule, kind, Role::Implementor, now);
    for action in [
        ScreenAction::Close,
        ScreenAction::Review,
        ScreenAction::Sendback,
        ScreenAction::LandAsk,
        ScreenAction::Batch,
    ] {
        for kind in [Kind::Ready, Kind::Receipt, Kind::Note, Kind::Done] {
            assert!(eligible(&rule("r", kind, action, "hgl-ai#1751", ""), kind));
        }
    }
    // A rule that names a question, a blocked or an answer holds no authority over it.
    for kind in [Kind::Question, Kind::Blocked, Kind::Answer] {
        for action in [ScreenAction::Close, ScreenAction::Answer] {
            let reply = if action == ScreenAction::Answer {
                "text"
            } else {
                ""
            };
            assert!(!eligible(&rule("r", kind, action, DECISION, reply), kind));
        }
    }

    let proposal = |rule: &str, action| {
        serde_json::from_value::<policy::Proposal>(serde_json::json!(
            {"rule": rule, "action": action, "reply": ""}
        ))
        .unwrap()
    };
    let ctx = |rule: &ScreenRule| policy::Context {
        rules: vec![(rule.clone(), 1)],
        decisions: Vec::new(),
        role: Role::Implementor,
        backlog: None,
    };
    let review = rule("r1", Kind::Ready, ScreenAction::Review, "hgl-ai#1751", "");
    let seq = 7;
    let ok = policy::check(
        seq,
        &ctx(&review),
        &ctx(&review),
        false,
        proposal("r1", "review"),
        "m".into(),
    )
    .unwrap();
    assert_eq!(
        (ok.action, ok.rule.as_deref(), ok.mode),
        (ScreenAction::Review, Some("r1"), ScreenMode::Shadow)
    );
    // The fixed list on the answer: the same valid answer is refused.
    assert!(
        policy::check(
            seq,
            &ctx(&review),
            &ctx(&review),
            true,
            proposal("r1", "review"),
            "m".into()
        )
        .is_none()
    );
    // And a model that names another action, or no rule, gets nothing.
    for bad in [proposal("r1", "land-ask"), proposal("r1", "wake")] {
        assert!(policy::check(seq, &ctx(&review), &ctx(&review), false, bad, "m".into()).is_none());
    }

    let answer = || hgl_ai_bus::ScreenAnswer {
        seq: 1,
        answered_at: now,
    };
    let mut later = Delivery::detached(2, 1, note(Kind::Note, "Another update"));
    assert!(policy::is_followup(&later, answer()));
    later.published_at = now + chrono::Duration::minutes(10);
    assert!(!policy::is_followup(&later, answer()));
    later.note.repo = Some("test".into());
    later.note.issue = 9;
    assert!(policy::is_followup(&later, answer()));
}

#[test]
fn overlapping_bridge_snapshots_do_not_make_the_same_sender_ambiguous() {
    let sender = Seat::new("w1").unwrap();
    let claim = HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "example-host".into(),
        bridge: None,
        seats: vec![hgl_ai_proto::SeatRecord {
            profile: None,
            seat: sender.clone(),
            role: Role::Implementor,
            family: hgl_ai_proto::Family::Gpt,
            runtime: Runtime::Codex,
            model: "example".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }],
        memcap_gb: 1,
        work_root_free_gb: 1,
        min_free_gb: None,
        free_measured: false,
        updated_at: utc_now_stamp(),
        accounts_capable: true,
        seat_builds: None,
    };
    let mut other = claim.clone();
    assert_eq!(
        advertised_role(&[claim.clone(), other.clone()], &sender, None),
        Some(Role::Implementor)
    );
    other.seats[0].role = Role::Reviewer;
    assert_eq!(
        advertised_role(&[claim.clone(), other.clone()], &sender, None),
        None
    );
    other.bridge = Some(hgl_ai_proto::BridgeInstance {
        running_version: String::new(),
        running_commit: None,
        started_at: String::new(),
        id: "abcd1234.replacement".into(),
        pid: 42,
        upgrading: false,
        draining_since: None,
    });
    assert_eq!(
        advertised_role(
            &[claim.clone(), other],
            &sender,
            Some("example-host pid 42 (bridge) id abcd1234")
        ),
        Some(Role::Reviewer)
    );
    let mut other = claim.clone();
    other.host = "other-host".into();
    assert_eq!(advertised_role(&[claim, other], &sender, None), None);
}

#[test]
fn builder_refusal_alerts_on_protected_subjects_are_mandatory_forwarded() {
    let controller = seat("tier-two");
    let mut cfg = Config::new("test");
    cfg.github.controller = controller.to_string();
    let now = parse_stamp("20261207T120000Z").unwrap();
    let mut alert = Note::new(
        seat("builder-lab1"),
        controller.clone(),
        Kind::Note,
        "[builder] refused job: incompatible recipe",
    );
    alert.repo = Some("hgl-ai".into());
    let delivery = Delivery::detached_with(42, 1, controller.builder_subject(), None, alert);
    assert!(
        hgl_ai_proto::is_protected_build_subject(&delivery.subject),
        "protected builder delivery carries its broker subject"
    );
    let arrival = |subject| policy::Arrival {
        subject,
        published: now,
        now,
        handled_before: false,
    };
    assert!(
        policy::mandatory(&delivery.note, &cfg, &arrival(&delivery.subject)),
        "screen policy must mandatory-forward builder alerts"
    );
    // A verdict of the gate arrives on the ordinary subject and is not on the list.
    let verdict = Note::new(
        seat("r-1a2b"),
        controller.clone(),
        Kind::Note,
        "build pass for hgl-ai#9",
    );
    assert!(!policy::mandatory(
        &verdict,
        &cfg,
        &arrival(&controller.subject())
    ));
}
