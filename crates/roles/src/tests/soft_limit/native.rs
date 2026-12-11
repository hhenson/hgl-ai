use super::*;
use hgl_ai_proto::SoftLimitDecision;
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

async fn end_before_settlement(h: &H, a: u64, hold_after_reply: Duration) -> hgl_ai_proto::Event {
    let warning = soft_events(h).remove(0);
    let end = reply(h, &warning, SoftLimitDecision::End {});
    paused_until("the end delivered during cleanup", || {
        h.bus.events(end) == [Ev::Ack]
    })
    .await;
    // The delivery ack follows enqueueing the reply. Give the role a poll to
    // accept it before advancing the cleanup clock.
    tokio::task::yield_now().await;
    advance(hold_after_reply).await;
    assert!(h.bus.events(a).is_empty());
    std::fs::write(h.calls.join("drain"), "").unwrap();
    paused_until("the assignment settled", || h.bus.events(a) == [Ev::Ack]).await;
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
            h.script(
                "codex",
                &format!(
                    r#"echo $$ > '{dir}/pid'
while [ ! -e '{dir}/exit' ]; do sleep 0.05; done
(while [ -d '{dir}' ] && [ ! -e '{dir}/drain' ]; do sleep 0.05; done) &
cat '{ok}'"#,
                    dir = h.calls.display(),
                    ok = fixture("codex-ok.jsonl")
                ),
            );
            let (tx, j) = h.start(&["w1"]);
            let a = assign(&h);
            let pid = h.calls.join("pid");
            paused_until("the agent running", || pid.exists()).await;
            advance(SOFT).await;
            paused_until("the warning", || !soft_events(&h).is_empty()).await;
            let pid = std::fs::read_to_string(pid)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            // SAFETY: getpgid reads the process group of our running fixture.
            let leader = unsafe { libc::getpgid(pid) };
            assert!(leader > 0);
            std::fs::write(h.calls.join("exit"), "").unwrap();
            paused_until("the successful group leader exited", || {
                !hgl_ai_seats::proc::alive(leader)
            })
            .await;
            end_before_settlement(&h, a, Duration::ZERO).await;
            assert!(h.bus.failed_events().is_empty());
            assert_eq!(h.calls("codex").len(), 1);
            stop_paused(tx, j).await;
        });
}

#[tokio::test(start_paused = true)]
async fn an_end_at_the_agy_handoff_settles_with_its_reason() {
    let mut h = soft_harness();
    h.cfg.seats[0].binding = h.cfg.seats[0].fallback.remove(0);
    h.opts.turn_soft_timeout = Some(Duration::from_secs(1));
    h.opts.turn_timeout = Duration::from_secs(60);
    h.opts.kill_grace = h.opts.turn_timeout * 2;
    // TERM to the helper proves the cap has returned the successful models
    // exit and the role is still reaping the probe before launching the agent.
    std::fs::write(
        h.bin.join("agy"),
        format!(
            r#"#!/bin/sh
if [ "$1" != models ]; then touch '{dir}/main'; exit 1; fi
(trap "touch '{dir}/reaping'" TERM
 touch '{dir}/helper'
 while [ -d '{dir}' ] && [ ! -e '{dir}/drain' ]; do sleep 0.05; done) >/dev/null 2>&1 &
while [ ! -e '{dir}/exit' ]; do sleep 0.05; done
echo fixture-model"#,
            dir = h.calls.display()
        ),
    )
    .unwrap();
    let (tx, j) = h.start(&["w1"]);
    let a = assign(&h);
    paused_until("the probe and its warning", || {
        h.calls.join("helper").exists() && !soft_events(&h).is_empty()
    })
    .await;
    std::fs::write(h.calls.join("exit"), "").unwrap();
    paused_until("the successful probe reaping its helper", || {
        h.calls.join("reaping").exists()
    })
    .await;
    // Keep the probe in cleanup across the original deadline after delivering end.
    let warning = end_before_settlement(&h, a, h.opts.turn_timeout).await;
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
    stop_paused(tx, j).await;
}
#[tokio::test(start_paused = true)]
async fn two_renewals_capture_new_progress_in_the_same_invocation() {
    let mut h = soft_harness();
    h.cfg.turns.seats = vec![seat("w1")];
    let gate = h.calls.join("action");
    h.script("codex", &format!(
        r#"while [ ! -e '{gate}' ]; do sleep 0.05; done
echo '{{"type":"item.completed","item":{{"type":"command_execution","command":"cargo check -p renewed","exit_code":0}}}}'
while [ ! -e '{release}' ]; do sleep 0.05; done
cat '{ok}'"#,
        gate = gate.display(), release = h.calls.join("release").display(), ok = fixture("codex-ok.jsonl")
    ));
    let (tx, j) = h.start(&["w1"]);
    let a = assign(&h);
    paused_until("the agent running", || !h.calls("codex").is_empty()).await;
    assert!(soft_events(&h).is_empty());
    advance(SOFT).await;
    paused_until("warning one", || soft_events(&h).len() == 1).await;
    for count in [1, 2] {
        let warning = &soft_events(&h)[count - 1];
        assert!(
            !warning
                .progress
                .as_deref()
                .unwrap()
                .contains("cargo check -p renewed")
        );
        let sent = Instant::now();
        let seq = reply(&h, warning, SoftLimitDecision::GoOn { after_secs: 120 });
        paused_until("go-on delivered", || h.bus.events(seq) == [Ev::Ack]).await;
        if count == 2 {
            std::fs::write(&gate, "").unwrap();
            let logs = h.work().join("w1/demo-42/log");
            paused_until("the new action captured", || {
                std::fs::read_dir(&logs).unwrap().flatten().any(|file| {
                    std::fs::read_to_string(file.path())
                        .is_ok_and(|s| s.contains("cargo check -p renewed"))
                })
            })
            .await;
        }
        advance(Duration::from_secs(119) - sent.elapsed()).await;
        tokio::task::yield_now().await;
        assert_eq!(soft_events(&h).len(), count, "early warning");
        advance(Duration::from_secs(1)).await;
        paused_until("the renewed warning", || soft_events(&h).len() > count).await;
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
    std::fs::write(h.calls.join("release"), "").unwrap();
    paused_until("the assignment settled", || h.bus.events(a) == [Ev::Ack]).await;
    assert!(h.bus.failed_events().is_empty());
    assert_eq!(h.calls("codex").len(), 1);
    stop_paused(tx, j).await;
}

#[tokio::test(start_paused = true)]
async fn a_delayed_launch_and_renewal_keep_the_original_cap_deadline() {
    use crate::soft_limit::{Control, beside, event};
    use hgl_ai_bridge::proc::{self, Ended, Limits, Stop};
    use tokio::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let ready = dir.path().join("ready");
    let spec = proc::testing::sh(": > ready; exec sleep 60", dir.path());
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
        kill_grace: Duration::from_millis(100),
        max_line: 1024,
        method: Some(CapMethod::Rlimit),
    };
    let publishing = bus.clone();
    let run = tokio::spawn(async move {
        let turn = async {
            tokio::time::sleep_until(launch_at).await;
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
    paused_until("the soft warning before launch", || {
        !bus.events_published().is_empty()
    })
    .await;
    assert!(!ready.exists());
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
    tokio::task::yield_now().await;
    advance(launch_at - Instant::now()).await;
    paused_until("the delayed process running", || ready.exists()).await;
    advance(SOFT * 2).await;
    paused_until("the renewed warning", || bus.events_published().len() == 2).await;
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
    // The watchdog allows less virtual time than the launch delay.
    paused_until("the original hard cap reaped the process", || {
        run.is_finished()
    })
    .await;
    let result = run.await.unwrap();
    assert_eq!(result.ended, Ended::TimedOut);
    assert!(result.reaped);
}
