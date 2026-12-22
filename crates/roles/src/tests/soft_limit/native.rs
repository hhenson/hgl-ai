use super::*;
use hgl_ai_proto::SoftLimitDecision;
use hgl_ai_test_hub::signal::{Gate, Signal};
use tokio::time::{Instant, advance};

fn reply(h: &H, warning: &hgl_ai_proto::Event, decision: SoftLimitDecision) -> u64 {
    h.bus.push(
        "w1",
        answer(
            warning,
            "claude",
            warning.turn.as_deref().unwrap(),
            decision,
        ),
    )
}

fn assign(h: &H) -> u64 {
    h.bus.push(
        "w1",
        note(Kind::Assign, "w1", 42, "[claude] Assign: demo#42 Test turn"),
    )
}

async fn end_before_settlement(
    h: &H,
    a: u64,
    drain: &Gate,
    hold_after_reply: Duration,
) -> hgl_ai_proto::Event {
    let warning = soft_events(h).remove(0);
    let end = reply(h, &warning, SoftLimitDecision::End {});
    h.bus
        .until("the end delivered during cleanup", || {
            h.bus.events(end) == [Ev::Ack]
        })
        .await;
    h.bus.applied(&warning.id).await;
    advance(hold_after_reply).await;
    assert!(h.bus.events(a).is_empty());
    drain.release();
    h.bus
        .until("the assignment settled", || h.bus.events(a) == [Ev::Ack])
        .await;
    warning
}

#[test]
fn a_late_end_while_helpers_drain_preserves_the_successful_turn() {
    // The two pipe readers occupy both blocking threads. The cap waiter can
    // observe the leader's exit only after we release its helper's pipes.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let h = soft_harness();
            let started = Signal::new(&h.calls.join("pid"));
            let drain = Gate::new(&h.calls.join("drain"));
            let exit = Gate::new(&h.calls.join("exit"));
            h.script(
                "codex",
                &format!(
                    r#"echo $$ > '{dir}/pid'
read -r token < '{dir}/exit'
(read -r token < '{dir}/drain') &
cat '{ok}'"#,
                    dir = h.calls.display(),
                    ok = fixture("codex-ok.jsonl")
                ),
            );
            let (tx, j) = h.start(&["w1"]);
            let a = assign(&h);
            let pid: i32 = started.next().await.parse().unwrap();
            advance(SOFT).await;
            h.bus
                .until("the warning", || !soft_events(&h).is_empty())
                .await;
            // SAFETY: getpgid reads the process group of our running fixture.
            let leader = unsafe { libc::getpgid(pid) };
            assert!(leader > 0);
            let exited = hgl_ai_test_hub::exit::Exit::listen(leader as u32).unwrap();
            exit.release();
            exited.wait();
            end_before_settlement(&h, a, &drain, Duration::ZERO).await;
            assert!(h.bus.failed_events().is_empty());
            assert_eq!(h.calls("codex").len(), 1);
            stop_after_fetch(tx, j).await;
        });
}

#[tokio::test(start_paused = true)]
async fn an_end_at_the_agy_handoff_settles_with_its_reason() {
    let mut h = soft_harness();
    let drain = Gate::new(&h.calls.join("drain"));
    let exit = Gate::new(&h.calls.join("exit"));
    h.cfg.seats[0].binding = h.cfg.seats[0].fallback.remove(0);
    h.opts.turn_soft_timeout = Some(Duration::from_secs(1));
    h.opts.turn_timeout = Duration::from_secs(60);
    h.opts.kill_grace = h.opts.turn_timeout * 2;
    let helper = Signal::new(&h.calls.join("helper"));
    let reaping = Signal::new(&h.calls.join("reaping"));
    // TERM to the helper proves the cap has returned the successful models
    // exit and the role is still reaping the probe before launching the agent.
    std::fs::write(
        h.bin.join("agy"),
        format!(
            r#"#!/bin/sh
if [ "$1" != models ]; then touch '{dir}/main'; exit 1; fi
(trap "echo reaping > '{dir}/reaping'; read -r token < '{dir}/drain'; exit 0" TERM
 echo ready > '{dir}/helper'
 read -r token < '{dir}/drain') >/dev/null 2>&1 &
read -r token < '{dir}/exit'
echo fixture-model"#,
            dir = h.calls.display()
        ),
    )
    .unwrap();
    let (tx, j) = h.start(&["w1"]);
    let a = assign(&h);
    assert_eq!(helper.next().await, "ready");
    advance(h.opts.turn_soft_timeout.unwrap()).await;
    h.bus
        .until("probe warning", || !soft_events(&h).is_empty())
        .await;
    exit.release();
    assert_eq!(reaping.next().await, "reaping");
    // Keep the probe in cleanup across the original deadline after delivering end.
    let warning = end_before_settlement(&h, a, &drain, h.opts.turn_timeout).await;
    let failures = h.bus.failed_events();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].note, warning.note);
    assert_eq!(
        failures[0].ending,
        Some(hgl_ai_proto::EventEnding::ControllerEnded {
            reason: "controller test decision".into(),
        })
    );
    assert!(!h.calls.join("main").exists());
    stop_after_fetch(tx, j).await;
}
#[tokio::test(start_paused = true)]
async fn two_renewals_capture_new_progress_in_the_same_invocation() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    let gate = h.calls.join("action");
    let started = Signal::new(&h.calls.join("started"));
    let action = Gate::new(&gate);
    let release = Gate::new(&h.calls.join("release"));
    h.script("codex", &format!(
        r#"echo ready > '{started}'
read -r token < '{gate}'
echo '{{"type":"item.completed","item":{{"type":"command_execution","command":"cargo check -p renewed","exit_code":0}}}}'
read -r token < '{release}'
cat '{ok}'"#,
        started=h.calls.join("started").display(),gate = gate.display(), release = h.calls.join("release").display(), ok = fixture("codex-ok.jsonl")
    ));
    let (tx, j) = h.start(&["w1"]);
    let a = assign(&h);
    assert_eq!(started.next().await, "ready");
    assert!(soft_events(&h).is_empty());
    advance(SOFT).await;
    h.bus
        .until("warning one", || soft_events(&h).len() == 1)
        .await;
    for count in [1, 2] {
        let warning = &soft_events(&h)[count - 1];
        assert!(
            !warning
                .progress
                .as_deref()
                .unwrap()
                .contains("cargo check -p renewed")
        );
        let seq = reply(&h, warning, SoftLimitDecision::GoOn { after_secs: 120 });
        h.bus
            .until("go-on delivered", || h.bus.events(seq) == [Ev::Ack])
            .await;
        h.bus.applied(&warning.id).await;
        if count == 2 {
            action.release();
            h.opts.captured_command.notified().await;
        }
        advance(Duration::from_secs(119)).await;
        tokio::task::yield_now().await;
        assert_eq!(soft_events(&h).len(), count, "early warning");
        advance(Duration::from_secs(1)).await;
        h.bus
            .until("the renewed warning", || soft_events(&h).len() > count)
            .await;
    }
    let warnings = soft_events(&h);
    assert_eq!(warnings.len(), 3);
    assert!(
        warnings
            .iter()
            .all(|w| w.turn.is_some() && w.turn == warnings[0].turn)
    );
    assert_eq!(
        warnings
            .iter()
            .map(|w| &w.id)
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    assert!(
        warnings[2]
            .progress
            .as_deref()
            .unwrap()
            .contains("ran cargo check -p renewed")
    );
    release.release();
    h.bus
        .until("the assignment settled", || h.bus.events(a) == [Ev::Ack])
        .await;
    assert!(h.bus.failed_events().is_empty());
    assert_eq!(h.calls("codex").len(), 1);
    stop_after_fetch(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_delayed_launch_and_renewal_keep_the_original_cap_deadline() {
    use crate::soft_limit::{Control, beside, event};
    use hgl_ai_bridge::proc::{self, Ended, Limits, Stop};
    use tokio::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let ready = Signal::new(&dir.path().join("ready"));
    let _hold = Gate::new(&dir.path().join("hold"));
    let spec = proc::testing::sh("echo ready > ready; read -r token < hold", dir.path());
    let (launch, launched) = tokio::sync::oneshot::channel();
    let bus = FakeBus::default();
    let started = Instant::now();
    let launch_at = started + SOFT * 2;
    let hard_at = started + SOFT * 5;
    let (stop, stopped) = watch::channel(Stop::None);
    let (answers, replies) = mpsc::unbounded_channel();
    let control = Control {
        turn_id: "turn-1".into(),
        started,
        hard_at,
        stop,
        replies,
    };
    let limits = Limits {
        deadline: hard_at,
        mem_bytes: 256 << 20,
        cpus: None,
        kill_grace: Duration::from_millis(100),
        max_line: 1024,
        method: Some(CapMethod::Rlimit),
    };
    let publishing = bus.clone();
    let run = tokio::spawn(async move {
        let turn = async {
            launched.await.unwrap();
            let marker = dir.path().file_name().unwrap().to_str().unwrap();
            proc::run(
                &spec,
                limits,
                stopped,
                None,
                marker,
                None,
                |_| {},
                None,
                None,
            )
            .await
        };
        beside(turn, &publishing, Some(SOFT), SOFT, control, |seq, _| {
            event(&seat("w1"), "turn-1", seq, None, None, "progress".into())
        })
        .await
    });
    advance(SOFT).await;
    bus.until("the soft warning before launch", || {
        !bus.events_published().is_empty()
    })
    .await;
    assert!(futures::poll!(std::pin::pin!(ready.next())).is_pending());
    let answer = |warning: &hgl_ai_proto::Event, decision| hgl_ai_proto::SoftLimitAnswer {
        v: hgl_ai_proto::SOFT_LIMIT_ANSWER_VERSION,
        turn: "turn-1".into(),
        warning: warning.id.clone(),
        decision,
        reason: "controller decision".into(),
    };
    answers
        .send(answer(
            &bus.events_published()[0],
            SoftLimitDecision::GoOn { after_secs: 90 },
        ))
        .unwrap();
    bus.applied(&bus.events_published()[0].id).await;
    advance(launch_at - Instant::now()).await;
    launch.send(()).unwrap();
    assert_eq!(ready.next().await, "ready");
    advance(SOFT * 2).await;
    bus.until("the renewed warning", || bus.events_published().len() == 2)
        .await;
    advance(hard_at - Instant::now() - Duration::from_secs(1)).await;
    assert!(!run.is_finished());
    // Queue end without yielding. The role next polls its inbox at hard_at.
    answers
        .send(answer(
            &bus.events_published()[1],
            SoftLimitDecision::End {},
        ))
        .unwrap();
    advance(Duration::from_secs(1)).await;
    let result = run.await.unwrap();
    assert_eq!(result.ended, Ended::TimedOut);
    assert!(result.reaped);
}
