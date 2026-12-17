//! r5's 27 probes on hgl-ai#241 (review 6101701880), one or more per finding (`F1` to
//! `F13`), against a live hub with GitHub scripted. Hub failures are injected with
//! `test.fault.<what>` ([`crate::progress::fault`]).

use super::*;
use crate::lock::LandLock;

#[path = "intent_r5_257.rs"]
mod r257;

async fn fault(b: &Bus, what: &str, on: bool) {
    let key = format!("test.fault.{what}");
    if on {
        store::put_latest(b, &key, "on").await.unwrap();
    } else {
        b.state_del(&key).await.unwrap();
    }
}

fn closed_open_pr() -> String {
    let mut closed = crate::testutil::json("pr-open.json");
    closed["state"] = "closed".into();
    closed.to_string()
}

/// F4: an intent written before `sent` existed (or by an attempt that stopped before
/// recording its request) is not deleted by a refused retry.
#[tokio::test]
async fn f4_a_recovered_intent_survives_a_refused_retry() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let raw = serde_json::json!({"head": HEAD, "done": [], "updated_at": "20260101T000000Z"});
    store::put_latest(&b, &crate::progress::key("alpha", 7), &raw.to_string())
        .await
        .unwrap();
    let gh = scripted(
        answer(false, "", "gh: Rate limit exceeded (HTTP 403)"),
        None,
        &open(),
    );
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(matches!(r, Err(Error::RateLimited(_))), "{r:?}");
    assert!(record(&b).await.is_some(), "the earlier intent is kept");
    // A 4xx refusal keeps it too: its request may be in.
    let gh = scripted(
        answer(false, "", "gh: Validation Failed (HTTP 422)"),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(record(&b).await.is_some(), "kept after a refusal");
}

/// F7: a failed poll of another request does not retire the one recorded.
#[tokio::test]
async fn f7_an_unrelated_poll_failure_keeps_the_recorded_uuid() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut rec = Progress::intent(HEAD);
    rec.sent = true;
    rec.uuid = Some("earlier-request".into());
    put(&b, &rec).await;
    let gh = scripted(
        answer(true, PENDING, ""),
        Some(r#"{"status":"failed"}"#),
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    let kept = record(&b).await.expect("kept");
    assert_eq!(
        kept.uuid.as_deref(),
        Some("earlier-request"),
        "{}",
        l.outcome.line
    );
}

/// F7: a queued request may still merge: kept, WAIT.
#[tokio::test]
async fn f7_an_enqueued_request_keeps_the_intent() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(
        answer(true, PENDING, ""),
        Some(r#"{"status":"enqueued"}"#),
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
    assert!(record(&b).await.is_some_and(|p| p.sent), "kept");
}

/// F9: refused credentials or a rate limit on the poll reach the caller typed; the intent
/// is kept, sent, with its uuid.
#[tokio::test]
async fn f9_a_poll_stop_reaches_the_caller() {
    for msg in [
        "gh: bad credentials (HTTP 401)",
        "gh: API rate limit exceeded (HTTP 403)",
    ] {
        let Some((_h, b, s)) = setup().await else {
            return;
        };
        let gh = scripted(answer(true, PENDING, ""), None, &open());
        gh.rules
            .lock()
            .unwrap()
            .insert(0, ("merge-async/u-1".into(), answer(false, "", msg), false));
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
        assert!(
            matches!(l, Err(Error::Auth(_) | Error::RateLimited(_))),
            "{msg}: {l:?}"
        );
        let rec = record(&b).await.expect("kept");
        assert_eq!(
            (rec.sent, rec.uuid.as_deref()),
            (true, Some("u-1")),
            "{msg}"
        );
    }
}

/// F10: row 8 at the read back: closed with nothing claimed after EOF: the intent goes.
#[tokio::test]
async fn f10_the_read_back_retires_an_obsolete_intent() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(answer(false, "", EOF), None, &closed_open_pr());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(record(&b).await.is_none(), "{}", l.outcome.line);
    // Open at another head after the request: obsolete too.
    let moved = fixture("pr-open.json").replace(HEAD, &"b".repeat(40));
    let gh = scripted(answer(false, "", EOF), None, &moved);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(
        l.outcome.line.contains("not at the intended"),
        "{}",
        l.outcome.line
    );
    assert!(record(&b).await.is_none());
}

/// F6: row 12 precedes the controller's gate: a draft leaves the intent the controller's.
#[tokio::test]
async fn f6_takeover_precedes_a_gate_that_does_not_allow() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut rec = Progress::intent(HEAD).of(Lander::Coordinator);
    rec.sent = true;
    rec.uuid = Some("u-1".into());
    put(&b, &rec).await;
    let mut pr = crate::testutil::json("pr-open.json");
    pr["draft"] = true.into();
    let gh = entry_reads_gh(0, |g| g.once("pulls/7", &pr.to_string()));
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    let rec = record(&b).await.unwrap();
    assert_eq!(
        (rec.by, rec.sent, rec.uuid.as_deref()),
        (Lander::Controller, true, Some("u-1")),
        "{}",
        l.outcome.line
    );
    assert_eq!(posts(&gh, "merge-async"), 0);
}

/// F2: the pin scan without the wrapper's lock reads only; a dry run changes nothing, and
/// an acting sync deletes an obsolete pin intent only under the lock (here held by
/// another lander: kept).
#[tokio::test]
async fn f2_the_pin_scan_deletes_only_under_the_wrapper_lock() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let rec = Progress::intent(&"e".repeat(40));
    for dry in [false, true] {
        crate::progress::put_for_test(&b, &s.wrapper, 60, &rec)
            .await
            .unwrap();
        let lock = LandLock::acquire(&b, &s.wrapper, "other-lander", Duration::ZERO)
            .await
            .unwrap();
        let out = crate::pins::sync(
            &pins_current_gh(60, MERGE),
            &s,
            Some(&b),
            &Default::default(),
            dry,
        )
        .await;
        let state = crate::progress::read(&b, &s.wrapper, 60).await.unwrap();
        lock.release().await;
        assert_eq!(state, Some(rec.clone()), "dry={dry}: {out:?}");
    }
    // The lock free: an acting sync deletes it under the lock.
    let out = crate::pins::sync(
        &pins_current_gh(60, MERGE),
        &s,
        Some(&b),
        &Default::default(),
        false,
    )
    .await;
    assert!(
        crate::progress::read(&b, &s.wrapper, 60)
            .await
            .unwrap()
            .is_none(),
        "{out:?}"
    );
}

/// F12: a hold raised during the steps after the merge stops the rest: no notes, no
/// comment, the record kept; PARTIAL.
#[tokio::test]
async fn f12_a_hold_stops_later_steps() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: merged_late(),
        bus: bus(&h).await,
        trigger: "git/ref/heads/main",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(gh.fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert!(landed_notes(&b).await.is_empty());
    assert_eq!(posts(&gh.gh, "issues/7/comments"), 0);
    // The fencing design: hub writes are not held (`main` may be written: a late but true
    // value); the GitHub read after the hold is a failed read, so no notes, no comment.
    let rec = record(&b).await.expect("kept");
    assert!(rec.merge().is_some() && !rec.has(crate::progress::NOTES));
}

/// F13: the dry run has the run's preflight: a hold, or another lander's merged landing,
/// with no GitHub call.
#[tokio::test]
async fn f13_the_plan_has_the_preflight() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    put(
        &b,
        &Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator),
    )
    .await;
    let gh = entry_reads_gh(1, |g| g);
    let l = land::plan(
        &gh,
        &s,
        Some(&b),
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    crate::progress::delete_for_test(&b, "alpha", 7)
        .await
        .unwrap();
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = entry_reads_gh(1, |g| g);
    let l = land::plan(
        &gh,
        &s,
        Some(&b),
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// `gh` that parks the first poll of `u-1`, saying what the record held then.
struct ObservePoll {
    gh: FakeGh,
    bus: Bus,
    seen: std::sync::Mutex<Option<Progress>>,
    entered: tokio::sync::Notify,
}

impl crate::exec::Gh for ObservePoll {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").contains("merge-async/u-1") {
            *self.seen.lock().unwrap() = record(&self.bus).await;
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        self.gh.exec(args, stdin).await
    }
}

/// F4: the acceptance is recorded before the poll: an attempt stopped while polling leaves
/// the intent sent with its uuid, and a 422 on the retry keeps it.
#[tokio::test]
async fn f4_the_acceptance_survives_an_interrupted_poll() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = ObservePoll {
        gh: scripted(answer(true, PENDING, ""), Some(PENDING), &open()),
        bus: bus(&h).await,
        seen: Default::default(),
        entered: Default::default(),
    };
    let o = opts(Lander::Controller);
    let lock = LandLock::acquire(&b, "alpha", "first", Duration::ZERO)
        .await
        .unwrap();
    tokio::select! {
        _ = gh.entered.notified() => {},
        early = land::merge_locked(&gh, &s, &b, "alpha", 7, HEAD, &o, &lock) => {
            panic!("returned before the poll: {early:?}")
        }
    }
    lock.release().await;
    let seen = gh
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("a record while polling");
    assert_eq!((seen.sent, seen.uuid.as_deref()), (true, Some("u-1")));
    let retry = scripted(
        answer(false, "", "gh: Validation Failed (HTTP 422)"),
        None,
        &open(),
    );
    land::merge_once(&retry, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert!(record(&b).await.is_some(), "kept after the 422");
}

/// `gh` that, at the first call ending with `trigger`, takes the lock as a second lander
/// (when `lock_change`) and writes `new_record`.
struct ChangeDuringRead {
    gh: FakeGh,
    bus: Bus,
    trigger: &'static str,
    lock_change: bool,
    new_record: Progress,
    held: tokio::sync::Mutex<Option<LandLock>>,
    once: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for ChangeDuringRead {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").ends_with(self.trigger)
            && !self.once.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            if self.lock_change {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match LandLock::acquire(&self.bus, "alpha", "second", Duration::ZERO).await {
                        Ok(lock) => {
                            *self.held.lock().await = Some(lock);
                            break;
                        }
                        Err(Error::Locked(_)) if Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            }
            put(&self.bus, &self.new_record).await;
        }
        self.gh.exec(args, stdin).await
    }
}

/// F1: a former lease holder whose lease expired during a slow call (the merge request,
/// or the entry read) neither overwrites nor deletes its successor's record.
#[tokio::test]
async fn f1_an_expired_holder_neither_overwrites_nor_deletes() {
    for at_entry in [false, true] {
        let Some(h) = hub() else { return };
        let b = Bus::connect_url(&h.url, None).await.unwrap();
        b.provision_with(ProvisionOptions {
            locks_max_age: Duration::from_secs(1),
        })
        .await
        .unwrap();
        authored_and_reviewed(&b).await;
        let second = Bus::connect_url(&h.url, None).await.unwrap();
        let mut s = settings();
        s.repos = vec!["alpha".into()];
        s.pins = vec![];
        let next = Progress::intent(HEAD).of(Lander::Coordinator);
        let gh = ChangeDuringRead {
            gh: if at_entry {
                FakeGh::default().on("pulls/7", &closed_open_pr())
            } else {
                scripted(answer(false, "", EOF), None, &open())
            },
            bus: second,
            trigger: if at_entry {
                "pulls/7"
            } else {
                "merge-async --input -"
            },
            new_record: next.clone(),
            lock_change: true,
            held: Default::default(),
            once: Default::default(),
        };
        put(&b, &Progress::intent(HEAD)).await;
        let held = LandLock::acquire_every(
            &b,
            "lock.land.alpha",
            "first",
            Duration::ZERO,
            Duration::from_secs(100),
        )
        .await
        .unwrap();
        let l = land::merge_locked(
            &gh,
            &s,
            &b,
            "alpha",
            7,
            HEAD,
            &opts(Lander::Controller),
            &held,
        )
        .await;
        assert!(gh.once.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            matches!(l, Err(Error::LeaseLost(_))),
            "at_entry={at_entry}: {l:?}"
        );
        assert_eq!(record(&b).await, Some(next), "at_entry={at_entry}");
        held.release().await;
        if let Some(l) = gh.held.lock().await.take() {
            l.release().await;
        }
    }
}

/// F1, row 18: a conflicting merge written during the request is not overwritten; the
/// attempt stops with no `landed.log` line and no notes.
#[tokio::test]
async fn f1_the_read_back_keeps_a_conflicting_record() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let conflict = Progress::recorded(HEAD, Some(&"b".repeat(40)));
    let gh = ChangeDuringRead {
        gh: entry_reads_gh(1, |g| g),
        bus: bus(&h).await,
        trigger: "merge-async --input -",
        lock_change: false,
        new_record: conflict.clone(),
        held: Default::default(),
        once: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert_eq!(record(&b).await, Some(conflict), "{l:?}");
    assert_eq!(logged(&b).await, 0);
    assert!(landed_notes(&b).await.is_empty());
}

/// F10: a pull request read without `state` is a failed read (row 19): the intent kept.
#[tokio::test]
async fn f10_a_missing_state_is_no_evidence() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    for drop_field in ["state", "merged"] {
        let mut pr = crate::testutil::json("pr-open.json");
        pr["state"] = "closed".into();
        pr.as_object_mut().unwrap().remove(drop_field);
        let gh = FakeGh::default().on("pulls/7", &pr.to_string());
        let p = Progress::intent(HEAD);
        put(&b, &p).await;
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
        assert!(l.is_err(), "{drop_field}: {l:?}");
        assert_eq!(record(&b).await, Some(p), "{drop_field}");
    }
}

/// F8, F9: HTTP 429 is a rate limit; a 503 quoting a 404 is no answer (kept, sent).
#[tokio::test]
async fn f8_429_and_a_5xx_quoting_a_4xx() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let o = opts(Lander::Controller);
    let gh = scripted(
        answer(
            false,
            "",
            "HTTP 429: Too Many Requests (https://api.github.com/x)",
        ),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(matches!(l, Err(Error::RateLimited(_))), "{l:?}");
    let gh = scripted(
        answer(
            false,
            "",
            "HTTP 503: upstream returned HTTP 404 (https://api.github.com/x)",
        ),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(record(&b).await.is_some_and(|p| p.sent), "{l:?}");
}

/// F13: a held pin sync makes no GitHub call, records or none.
#[tokio::test]
async fn f13_a_held_pin_sync_makes_no_call() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let s = settings();
    for dry in [false, true] {
        let gh = pins_current_gh(60, MERGE);
        let out = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), dry).await;
        assert!(
            matches!(&out, Ok(crate::pins::Synced::NotLanded(o)) if o.kind() == G::Hold),
            "{out:?}"
        );
        assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    }
}

/// F8: a success whose body says failed, with no id, is no refusal: kept.
#[tokio::test]
async fn f8_a_success_status_is_not_a_refusal() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(
        answer(
            true,
            r#"{"status":"failed","details":{"message":"cannot merge"}}"#,
            "",
        ),
        None,
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(record(&b).await.is_some(), "{}", l.outcome.line);
}

/// F8: only HTTP 409 adopts a pending request; a rate-limited 403 naming one is not polled.
#[tokio::test]
async fn f8_a_403_does_not_adopt_a_pending_request() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let details = serde_json::json!({"status": "pending", "details": {"uuid": "u-1", "expected_head_sha": HEAD, "merge_method": "merge", "merge_action": "direct_merge"}});
    let gh = scripted(
        answer(
            false,
            &details.to_string(),
            "gh: API rate limit exceeded (HTTP 403)",
        ),
        Some(PENDING),
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(matches!(l, Err(Error::RateLimited(_))), "{l:?}");
    assert!(gh.calls().iter().all(|c| !c.contains("merge-async/u-1")));
}

/// F13: another lander's merged record stops the pin scan with no GitHub call.
#[tokio::test]
async fn f13_the_pin_scan_makes_no_call_for_a_foreign_merge() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    crate::progress::put_for_test(
        &b,
        &s.wrapper,
        60,
        &Progress::recorded(&"d".repeat(40), Some(MERGE)).of(Lander::Coordinator),
    )
    .await
    .unwrap();
    let gh = FakeGh::default().fail("pulls/60", "gh: Bad credentials (HTTP 401)");
    let out = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false).await;
    assert!(
        matches!(&out, Ok(crate::pins::Synced::NotLanded(o)) if o.kind() == G::Blocked),
        "{out:?}"
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
}

/// Controls: a fresh 422 deletes the intent; EOF keeps it sent; the late merge lands once.
#[tokio::test]
async fn controls() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let o = opts(Lander::Controller);
    let gh = scripted(answer(false, "", "gh: Refused (HTTP 422)"), None, &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked);
    assert!(record(&b).await.is_none());
    let gh = scripted(answer(false, "", EOF), None, &open());
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait);
    assert!(record(&b).await.unwrap().sent);
    lands_once(&b, &s, Lander::Controller).await;
}

/// F12: a hold raised during the merge request stops before the poll; nothing written.
#[tokio::test]
async fn f12_a_hold_while_polling() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: scripted(answer(true, PENDING, ""), Some(PENDING), &open()),
        bus: bus(&h).await,
        trigger: "merge-async --input",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    assert!(
        gh.gh.calls().iter().all(|c| !c.contains("merge-async/u-1")),
        "{:?}",
        gh.gh.calls()
    );
    // The fencing design, section 2: hub writes are not held; `sent` and its id record what
    // GitHub answered.
    let rec = record(&b).await.expect("kept");
    assert_eq!((rec.sent, rec.uuid.as_deref()), (true, Some("u-1")));
}

/// F9: GitHub's text in a stop is bounded.
#[tokio::test]
async fn f9_stop_messages_are_bounded() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let text = format!("gh: rate limit {} (HTTP 403)", "x".repeat(5000));
    let gh = scripted(answer(false, "", &text), None, &open());
    let e = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap_err();
    let len = e.to_string().len();
    assert!(len < 500, "printed {len} bytes");
}

/// F12: a hold raised during the gate's compare stops the update-branch write.
#[tokio::test]
async fn f12_a_hold_stops_update_branch() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = entry_reads_gh(1, |g| g);
    {
        let mut rules = gh.rules.lock().unwrap();
        rules.insert(
            0,
            (
                "compare/".into(),
                answer(true, &fixture("compare.json"), ""),
                false,
            ),
        );
        rules.insert(0, ("update-branch".into(), answer(true, "{}", ""), false));
    }
    let gh = HoldAt {
        gh,
        bus: bus(&h).await,
        trigger: "compare/",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(gh.fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(posts(&gh.gh, "update-branch"), 0, "{}", l.outcome.line);
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
}

/// F6: the coordinator does not adopt a merge with no landing of its own.
#[tokio::test]
async fn f6_the_coordinator_does_not_adopt() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let l = land::merge_once(
        &merged_late(),
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &opts(Lander::Coordinator),
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert_eq!(logged(&b).await, 0);
    assert!(landed_notes(&b).await.is_empty());
    assert!(record(&b).await.is_none());
}

/// `gh` that, during the pin sync (after the source lock is released), takes the source
/// lock as a successor and writes its record there; it holds the lock until `release`.
struct SourceRecordDuringPins {
    gh: FakeGh,
    bus: Bus,
    replacement: Progress,
    release: bool,
    next: tokio::sync::Mutex<Option<LandLock>>,
    fired: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for SourceRecordDuringPins {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args
            .join(" ")
            .contains("hgl-compiler/contents/spec/hgl_spec?")
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let lock = LandLock::acquire(&self.bus, "hgl-compiler", "successor", Duration::ZERO)
                .await
                .unwrap();
            crate::progress::put_for_test(&self.bus, "hgl-compiler", 7, &self.replacement)
                .await
                .unwrap();
            if self.release {
                lock.release().await;
            } else {
                *self.next.lock().await = Some(lock);
            }
        }
        self.gh.exec(args, stdin).await
    }
}

/// F3: a record a successor wrote during the pins is never retired by this landing (the
/// fencing design's I3: only a stored record that says it may go is deleted). Whether the
/// successor holds the lock or let go, its record is left and this landing is PARTIAL.
#[tokio::test]
async fn f3_retirement_respects_the_lock_and_the_record() {
    for release in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["hgl-compiler".into()];
        let p = Progress::recorded(HEAD, Some(MERGE));
        crate::progress::put_for_test(&b, "hgl-compiler", 7, &p)
            .await
            .unwrap();
        let next = Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
        let gh = SourceRecordDuringPins {
            gh: pins_current_gh(60, MERGE),
            bus: bus(&h).await,
            replacement: next.clone(),
            release,
            next: Default::default(),
            fired: Default::default(),
        };
        let o = land::LandOpts {
            notify: false,
            comment: false,
            lock_wait: Duration::from_millis(300),
            ..opts(Lander::Controller)
        };
        let l = land::land(&gh, &s, &b, "hgl-compiler", 7, HEAD, &o)
            .await
            .unwrap();
        assert!(gh.fired.load(std::sync::atomic::Ordering::SeqCst));
        let got = crate::progress::read(&b, "hgl-compiler", 7).await.unwrap();
        assert_eq!(got, Some(next), "release={release}: {:?}", l.outcome);
        assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
        if let Some(l) = gh.next.lock().await.take() {
            l.release().await;
        }
    }
}

/// F5: Merged is recorded before the first step: an adoption whose first record write
/// fails does nothing, and the retry finishes every step.
#[tokio::test]
async fn f5_an_adoption_records_merged_before_any_step() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    fault(&b, "merged", true).await;
    let l = land::merge_once(
        &merged_late(),
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert_eq!(logged(&b).await, 0, "no step before the record");
    assert!(record(&b).await.is_none());
    fault(&b, "merged", false).await;
    // A failure after the record: the retry resumes from it.
    fault(&b, "step", true).await;
    let l = land::merge_once(
        &merged_late(),
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert!(record(&b).await.is_some_and(|p| p.merge() == Some(MERGE)));
    fault(&b, "step", false).await;
    lands_once(&b, &s, Lander::Controller).await;
}

/// F11: a record read that fails at entry gives the run what it gives the plan: PARTIAL
/// with the merge GitHub shows.
#[tokio::test]
async fn f11_an_entry_record_error_uses_the_pr_evidence() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    fault(&b, "read", true).await;
    let o = opts(Lander::Controller);
    let dry = land::plan(&merged_late(), &s, Some(&b), "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(dry.outcome.kind(), G::Partial, "{}", dry.outcome.line);
    let live = land::merge_once(&merged_late(), &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(
        matches!(live.as_ref(), Ok(l) if l.outcome.kind() == G::Partial),
        "{live:?}"
    );
}

/// A helper signal during the sent write must leave a recoverable intent,
/// a PARTIAL about the confirmed head and an independent release result.
#[tokio::test]
async fn interrupted_helper_drains_the_lease_and_resumes_without_resubmitting() {
    use crate::gate::{STALL_SENT, interruptible};
    use crate::lock::{LeaseRelease, drain_on_exit};
    use std::sync::Arc;

    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let b = Arc::new(b);
    let gh = entry_reads_gh(1, |g| g);
    let mut o = opts(Lander::Controller);
    o.gate.pinned_main = Some("0a".repeat(20).as_bytes().try_into().unwrap());
    o.gate.merge_until = Some(tokio::time::Instant::now() + crate::merge::POLL_LIMIT);
    let (result, release) = drain_on_exit(b.clone(), Duration::from_secs(30), async {
        let started = Arc::new(tokio::sync::Notify::new());
        let work = STALL_SENT.scope(
            started.clone(),
            Box::pin(land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)),
        );
        interruptible(work, started.notified()).await
    })
    .await;
    let Err(((), Some(merged))) = result else {
        panic!("expected a signal during the sent write");
    };
    let outcome = merged.interrupted("SIGTERM").unwrap();
    assert_eq!(outcome.kind(), G::Partial);
    assert_eq!(outcome.to_json()["head"], HEAD);
    assert!(outcome.approved() && outcome.line.contains("SIGTERM"));
    assert_eq!(release, LeaseRelease::Released);
    assert_eq!(posts(&gh, "merge-async"), 1);
    let intent = record(&b).await.unwrap();
    assert!(!intent.pre_dispatch && !intent.sent);
    lands_once(&b, &s, Lander::Controller).await;
}

/// F11: the sent write failing right after GitHub reported the merge is PARTIAL.
#[tokio::test]
async fn f11_a_failed_sent_write_after_a_reported_merge_is_partial() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    fault(&b, "sent", true).await;
    let gh = entry_reads_gh(1, |g| g);
    let out = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(
        matches!(out.as_ref(), Ok(l) if l.outcome.kind() == G::Partial),
        "{out:?}"
    );
    assert_eq!(posts(&gh, "merge-async"), 1);
}

// r5's second round on #241 (review 6101815580): its 15 reproducing probes, `R1` to `R11`
// by finding.

/// `gh` that, at the first call containing `trigger`: takes `lock`'s landing lock as a
/// second lander (waiting for the first holder's lease to expire), writes `record`, raises
/// the hold; then answers the call with `fail` if given, else as `gh`.
struct Interfere {
    gh: FakeGh,
    bus: Bus,
    trigger: &'static str,
    lock: Option<&'static str>,
    record: Option<(&'static str, u64, Progress)>,
    hold: bool,
    fail: Option<&'static str>,
    held: tokio::sync::Mutex<Option<LandLock>>,
    fired: std::sync::atomic::AtomicBool,
}

impl Interfere {
    fn new(gh: FakeGh, bus: Bus, trigger: &'static str) -> Interfere {
        Interfere {
            gh,
            bus,
            trigger,
            lock: None,
            record: None,
            hold: false,
            fail: None,
            held: Default::default(),
            fired: Default::default(),
        }
    }
    fn fired(&self) -> bool {
        self.fired.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl crate::exec::Gh for Interfere {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args.join(" ").contains(self.trigger)
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            if let Some(repo) = self.lock {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    match LandLock::acquire(&self.bus, repo, "second", Duration::ZERO).await {
                        Ok(l) => {
                            *self.held.lock().await = Some(l);
                            break;
                        }
                        Err(Error::Locked(_)) if Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            }
            if let Some((repo, n, p)) = &self.record {
                crate::progress::put_for_test(&self.bus, repo, *n, p)
                    .await
                    .unwrap();
            }
            if self.hold {
                store::put_latest(&self.bus, state::KEY_HOLD, "2100-01-01T00:00:00Z")
                    .await
                    .unwrap();
            }
            if let Some(stderr) = self.fail {
                return Ok(answer(false, "", stderr));
            }
        }
        self.gh.exec(args, stdin).await
    }
}

/// A hub whose landing leases last one second, with `alpha#7` authored and reviewed.
async fn short_lease_hub() -> Option<(Hub, Bus, crate::Settings)> {
    let h = hub()?;
    let b = Bus::connect_url(&h.url, None).await.unwrap();
    b.provision_with(ProvisionOptions {
        locks_max_age: Duration::from_secs(1),
    })
    .await
    .unwrap();
    authored_and_reviewed(&b).await;
    let mut s = settings();
    s.repos = vec!["alpha".into()];
    s.pins = vec![];
    Some((h, b, s))
}

/// `gh` that runs `merge-if-clean` on the source as a second command at the first pin
/// read, then fails that read (HTTP 503).
struct SecondCommandDuringPins {
    gh: FakeGh,
    bus: Bus,
    s: crate::Settings,
    inner: std::sync::Mutex<Option<String>>,
    fired: std::sync::atomic::AtomicBool,
}

impl crate::exec::Gh for SecondCommandDuringPins {
    crate::exec::fake::scripted_landing!();
    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> crate::Result<Output> {
        if args
            .join(" ")
            .contains("hgl-compiler/contents/spec/hgl_spec?")
            && !self.fired.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            let o = land::LandOpts {
                notify: false,
                comment: false,
                ..opts(Lander::Controller)
            };
            let l = Box::pin(land::merge_once(
                &self.gh,
                &self.s,
                &self.bus,
                "hgl-compiler",
                7,
                HEAD,
                &o,
            ))
            .await;
            *self.inner.lock().unwrap() = Some(format!("{l:?}"));
            return Ok(answer(false, "", "gh: Service Unavailable (HTTP 503)"));
        }
        self.gh.exec(args, stdin).await
    }
}

/// R1: the pins a landing is due are recorded before it lets the source lock go: a
/// second command (`merge-if-clean`) leaves the record, and the retry raises the pins.
#[tokio::test]
async fn r1_a_second_command_does_not_retire_pending_pins() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    crate::progress::put_for_test(
        &b,
        "hgl-compiler",
        7,
        &Progress::recorded(HEAD, Some(MERGE)),
    )
    .await
    .unwrap();
    let o = land::LandOpts {
        notify: false,
        comment: false,
        ..opts(Lander::Controller)
    };
    let gh = SecondCommandDuringPins {
        gh: pins_current_gh(60, MERGE),
        bus: bus(&h).await,
        s: s.clone(),
        inner: Default::default(),
        fired: Default::default(),
    };
    let l = land::land(&gh, &s, &b, "hgl-compiler", 7, HEAD, &o)
        .await
        .unwrap();
    let inner = gh
        .inner
        .lock()
        .unwrap()
        .clone()
        .expect("the second command ran");
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    let rec = crate::progress::read(&b, "hgl-compiler", 7)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("retired by the second command: {inner}"));
    assert!(rec.pins && !rec.has(crate::progress::PINS), "{rec:?}");
    // The retry raises the pins (current here) and only then retires the record.
    let l = land::land(
        &pins_current_gh(60, MERGE),
        &s,
        &b,
        "hgl-compiler",
        7,
        HEAD,
        &o,
    )
    .await
    .unwrap();
    assert_eq!(l.outcome.kind(), G::Resumed, "{}", l.outcome.line);
    assert!(
        l.after.iter().any(|a| a.contains("pins current")),
        "{:?}",
        l.after
    );
    assert!(
        crate::progress::read(&b, "hgl-compiler", 7)
            .await
            .unwrap()
            .is_none()
    );
}

fn assert_polled_once(gh: &FakeGh) {
    let polls = gh
        .calls()
        .into_iter()
        .filter(|c| c.ends_with("/merge-async/u-1"))
        .count();
    assert_eq!(polls, 1, "polls of the accepted request");
}

/// R2: a coordinator request with no answer, then a later request accepted and failed:
/// the record stays, and the late merge lands as the coordinator's.
#[tokio::test]
async fn r2_a_later_failure_keeps_an_earlier_unanswered_request() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let k = opts(Lander::Coordinator);
    let gh = auto_land_fixture(
        scripted(answer(false, "", EOF), None, &open()),
        "hhenson/alpha",
        "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &k)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
    let failed = "{\"status\":\"failed\",\"details\":{\"message\":\"x\"}}";
    let gh = auto_land_fixture(
        scripted(answer(true, PENDING, ""), Some(failed), &open()),
        "hhenson/alpha",
        "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &k)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        G::Blocked,
        "{}; calls: {:?}",
        l.outcome.line,
        gh.calls()
    );
    assert_polled_once(&gh);
    let rec = record(&b).await.expect("kept");
    assert_eq!(
        (rec.sent, rec.uuid.as_deref(), rec.by),
        (true, None, Lander::Coordinator)
    );
    lands_once(&b, &s, Lander::Coordinator).await;
}

/// R2: a retry's HTTP 409 body naming the recorded request as failed is not its result:
/// the request is polled, and the record kept while it is pending.
#[tokio::test]
async fn r2_a_409_body_is_not_a_poll_result() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut rec = Progress::intent(HEAD);
    rec.sent = true;
    rec.uuid = Some("u-1".into());
    put(&b, &rec).await;
    let body = serde_json::json!({"status": "failed", "details": {"uuid": "u-1", "expected_head_sha": HEAD, "merge_method": "merge", "merge_action": "direct_merge"}});
    let gh = scripted(
        answer(
            false,
            &body.to_string(),
            "gh: a merge is already pending (HTTP 409)",
        ),
        Some(PENDING),
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
    assert_polled_once(&gh);
    assert_eq!(record(&b).await, Some(rec));
}

/// R3: a holder whose lease expired during the comparison does not update the branch.
#[tokio::test]
async fn r3_an_expired_holder_does_not_update_the_branch() {
    let Some((h, b, s)) = short_lease_hub().await else {
        return;
    };
    let gh = entry_reads_gh(1, |g| g);
    gh.rules.lock().unwrap().insert(
        0,
        (
            "compare/".into(),
            answer(true, &fixture("compare.json"), ""),
            false,
        ),
    );
    let mut gh = Interfere::new(
        gh,
        Bus::connect_url(&h.url, None).await.unwrap(),
        "compare/",
    );
    gh.lock = Some("alpha");
    gh.record = Some(("alpha", 7, Progress::intent(HEAD).of(Lander::Coordinator)));
    let held = LandLock::acquire_every(
        &b,
        "lock.land.alpha",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let l = land::merge_locked(
        &gh,
        &s,
        &b,
        "alpha",
        7,
        HEAD,
        &opts(Lander::Controller),
        &held,
    )
    .await;
    assert!(gh.fired());
    assert!(matches!(l, Err(Error::LeaseLost(_))), "{l:?}");
    assert_eq!(posts(&gh.gh, "update-branch"), 0);
    held.release().await;
    if let Some(l) = gh.held.lock().await.take() {
        l.release().await;
    }
}

/// R4: a hold raised during the entry read: the closed PR's intent is not deleted.
#[tokio::test]
async fn r4_a_hold_during_the_entry_read_keeps_the_intent() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    put(&b, &Progress::intent(HEAD)).await;
    let gh = FakeGh::default().on("pulls/7", &closed_open_pr());
    let mut gh = Interfere::new(gh, bus(&h).await, "pulls/7");
    gh.hold = true;
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(gh.fired());
    // The read answered before the hold took effect: GitHub shows it closed, and deleting the
    // obsolete intent records that answer (hub writes are not held, the fencing design).
    assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
    assert_eq!(record(&b).await, None);
}

/// R4: a hold raised during the pin plan's first read: no tree, commit, branch or pull
/// request is written.
#[tokio::test]
async fn r4_a_hold_during_the_pin_plan_stops_its_writes() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let sub = |c: char| {
        format!(
            "{{\"type\":\"submodule\",\"sha\":\"{}\"}}",
            c.to_string().repeat(40)
        )
    };
    let gh = pins_current_gh(60, MERGE);
    {
        let mut rules = gh.rules.lock().unwrap();
        rules.insert(
            0,
            (
                "hgl-project/contents/hgl-compiler".into(),
                answer(true, &sub('b'), ""),
                false,
            ),
        );
        rules.insert(
            0,
            ("pulls?state=open".into(), answer(true, "[]", ""), false),
        );
        rules.insert(
            0,
            (
                "git/commits/".into(),
                answer(true, "{\"tree\":{\"sha\":\"t\"}}", ""),
                false,
            ),
        );
        rules.insert(
            0,
            (
                "git/trees".into(),
                answer(true, "{\"sha\":\"t2\"}", ""),
                false,
            ),
        );
    }
    let mut gh = Interfere::new(gh, bus(&h).await, "git/ref/heads/main");
    gh.hold = true;
    let out = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &Default::default(),
        false,
    ))
    .await;
    assert!(gh.fired());
    assert!(
        matches!(&out, Ok(crate::pins::Synced::NotLanded(o)) if o.kind() == G::Hold),
        "{out:?}"
    );
    for w in [
        "git/trees",
        "git/commits --input",
        "git/refs",
        "pulls --input",
    ] {
        assert_eq!(posts(&gh.gh, w), 0, "{w}: {:?}", gh.gh.calls());
    }
}

/// R5: a record replaced during the pins (same owner and merge, no head) is not retired.
#[tokio::test]
async fn r5_retirement_checks_the_revision_and_head() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    crate::progress::put_for_test(
        &b,
        "hgl-compiler",
        7,
        &Progress::recorded(HEAD, Some(MERGE)),
    )
    .await
    .unwrap();
    let replacement = Progress::recorded("", Some(MERGE));
    let gh = SourceRecordDuringPins {
        gh: pins_current_gh(60, MERGE),
        bus: bus(&h).await,
        replacement: replacement.clone(),
        release: true,
        next: Default::default(),
        fired: Default::default(),
    };
    let o = land::LandOpts {
        notify: false,
        comment: false,
        ..opts(Lander::Controller)
    };
    let l = land::land(&gh, &s, &b, "hgl-compiler", 7, HEAD, &o)
        .await
        .unwrap();
    assert!(gh.fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        crate::progress::read(&b, "hgl-compiler", 7).await.unwrap(),
        Some(replacement),
        "the replacement (no head: unreadable, row 17) is left: {:?}",
        l.after
    );
}

/// R6: a pull request read without `base.ref`, or merged without `state`, is no
/// evidence: the intent stays, nothing is logged or sent.
#[tokio::test]
async fn r6_incomplete_reads_change_nothing() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    for (what, drop) in [("base.ref", "base"), ("state", "state")] {
        let mut pr = crate::testutil::json("pr-merged.json");
        if drop == "base" {
            pr["base"].as_object_mut().unwrap().remove("ref");
        } else {
            pr.as_object_mut().unwrap().remove("state");
        }
        let gh = FakeGh::default().on("pulls/7", &pr.to_string()).on(
            "git/ref/heads/main",
            "{\"object\":{\"sha\":\"0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a\"}}",
        );
        // The value written is the one compared: a second `Progress::intent` may carry
        // another `updated_at` (w6's flake on #241).
        let p = Progress::intent(HEAD);
        put(&b, &p).await;
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
        assert!(l.is_err(), "{what}: {l:?}");
        assert_eq!(record(&b).await, Some(p), "{what}");
        assert_eq!(logged(&b).await, 0, "{what}");
        assert!(landed_notes(&b).await.is_empty(), "{what}");
    }
}

/// R7: a takeover (row 12) that cannot be written stops before the controller's gate.
#[tokio::test]
async fn r7_a_failed_takeover_runs_no_gate() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    put(&b, &Progress::intent(HEAD).of(Lander::Coordinator)).await;
    fault(&b, "intent", true).await;
    let gh = entry_reads_gh(1, |g| g);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(l.is_err(), "{l:?}");
    assert_eq!(gh.calls().len(), 1, "the entry read only: {:?}", gh.calls());
    assert_eq!(record(&b).await.map(|p| p.by), Some(Lander::Coordinator));
}

/// R8: the pin scan takes no intent over, and another lander's merged landing of a
/// wrapper pull request that is not a pin one does not stop the sync.
#[tokio::test]
async fn r8_the_pin_scan_changes_and_blocks_only_pin_work() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let pin_intent = {
        let mut p = Progress::intent(&"e".repeat(40)).of(Lander::Coordinator);
        p.branch = Some("codex/pins-compiler-cccccccc".into());
        p
    };
    let open_pin = fixture("pr-open.json")
        .replace("\"number\": 7", "\"number\": 61")
        .replace(HEAD, &"e".repeat(40))
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    crate::progress::put_for_test(&b, &s.wrapper, 61, &pin_intent)
        .await
        .unwrap();
    let other = {
        let mut p = Progress::recorded(&"d".repeat(40), Some(MERGE)).of(Lander::Coordinator);
        p.branch = Some("codex/980-format-patterns".into());
        p
    };
    crate::progress::put_for_test(&b, &s.wrapper, 62, &other)
        .await
        .unwrap();
    let gh = pins_current_gh(60, MERGE).on("hgl-project/pulls/61", &open_pin);
    let out = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false).await;
    assert!(
        matches!(&out, Ok(crate::pins::Synced::Current(_))),
        "{out:?}"
    );
    assert_eq!(
        crate::progress::read(&b, &s.wrapper, 61).await.unwrap(),
        Some(pin_intent),
        "not taken over"
    );
    assert!(gh.calls().iter().all(|c| !c.contains("pulls/62")));
}

/// R9: HTTP 429 on the poll is a rate limit: the caller's, the intent kept with its id.
#[tokio::test]
async fn r9_a_poll_429_is_a_rate_limit() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = scripted(answer(true, PENDING, ""), None, &open());
    gh.rules.lock().unwrap().insert(
        0,
        (
            "merge-async/u-1".into(),
            answer(false, "", "gh: Too Many Requests (HTTP 429)"),
            false,
        ),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(matches!(l, Err(Error::RateLimited(_))), "{l:?}");
    let rec = record(&b).await.expect("kept");
    assert_eq!((rec.sent, rec.uuid.as_deref()), (true, Some("u-1")));
}

/// R10: a comparison with `main` ahead and no file list is no evidence that nothing moved
/// in: with `--no-update`, no merge request.
#[tokio::test]
async fn r10_a_missing_file_list_allows_no_merge() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let gh = entry_reads_gh(1, |g| g);
    gh.rules.lock().unwrap().insert(
        0,
        (
            "compare/".into(),
            answer(true, "{\"ahead_by\":1,\"behind_by\":1}", ""),
            false,
        ),
    );
    let mut o = opts(Lander::Controller);
    o.gate.no_update = true;
    // A failed read (the design's section 5): the error, or no landing; never a merge.
    let r = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o).await;
    assert!(
        r.is_err() || r.as_ref().is_ok_and(|l| !l.outcome.is_landed()),
        "{r:?}"
    );
    assert_eq!(posts(&gh, "merge-async"), 0, "{r:?}");
    // The explicit empty list: the control.
    let gh = entry_reads_gh(1, |g| g);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Merged, "{}", l.outcome.line);
}

/// R11: a PARTIAL right after the gate's merge keeps the gate's approval.
#[tokio::test]
async fn r11_partial_keeps_the_approval() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    fault(&b, "step", true).await;
    let gh = entry_reads_gh(1, |g| g);
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), G::Partial, "{}", l.outcome.line);
    assert!(l.outcome.approved(), "{}", l.outcome.line);
    assert_eq!(l.outcome.to_json()["approved"], true);
}

/// r5's finding 8 on #257 (its probe `failed_success_response_no_poll`, inverted): a
/// request GitHub answered with success and `failed` for an id is accepted as that id, not
/// refused: the fresh intent is kept `sent` with the id, and only that id's poll failing,
/// the pull request read open after it, retires it (row 6). The bot's thread on 7f7a88d
/// had it deleted with no poll.
#[tokio::test]
async fn failed_poll_recovers_the_same_requests_reason_on_restart() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let failed = r#"{"status":"failed","details":{"uuid":"u-1","message":"conflict"}}"#;
    let adopted = serde_json::json!({"details": {"uuid":"u-1", "expected_head_sha":HEAD,
        "merge_method":"merge", "merge_action":"direct_merge"}});
    let bare = r#"{"status":"failed","details":{"uuid":"u-1"}}"#;
    for retry in [
        answer(false, &adopted.to_string(), "gh: merge pending (HTTP 409)"),
        answer(true, PENDING, ""),
        answer(true, bare, ""),
    ] {
        // The poll answer is unreadable and the schedule expires. The intent is kept.
        let gh = scripted(answer(true, failed, ""), Some(""), &open());
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
            .await
            .unwrap();
        assert_eq!(l.outcome.kind(), G::Wait, "{}", l.outcome.line);
        let p = record(&b).await.expect("kept: only a poll retires it");
        assert_eq!((p.sent, p.uuid.as_deref()), (true, Some("u-1")));
        let why = "asynchronous merge failed: conflict";
        assert_eq!(p.last_failure.unwrap().why, why);
        assert!(l.outcome.line.contains(why));
        assert_polled_once(&gh);
        // Restart. Only the matching failed poll retires it, even without a message.
        let gh = scripted(retry, Some(r#"{"status":"failed"}"#), &open());
        let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
            .await
            .unwrap();
        assert_polled_once(&gh);
        assert_eq!(l.outcome.kind(), G::Blocked, "{}", l.outcome.line);
        assert!(l.outcome.line.contains(why));
        assert!(record(&b).await.is_none(), "{}", l.outcome.line);
        let raw = b.state_get("landing.alpha.7").await.unwrap().unwrap().value;
        let retired: Progress = serde_json::from_str(&raw).unwrap();
        assert!(retired.retired);
        assert_eq!(retired.last_failure.unwrap().why, why);
    }
}

#[tokio::test]
async fn failed_poll_dismisses_stale_approval_before_a_diagnostic_write_fault() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let approved = serde_json::json!({"id":9, "user":{"login":"hhenson"}, "commit_id":HEAD,
        "state":"APPROVED", "body":crate::forge::github::APPROVAL_BODY});
    let mut dismissed = approved.clone();
    dismissed["state"] = "DISMISSED".into();
    let mut moved = crate::testutil::json("pr-open.json");
    moved["head"]["sha"] = "b".repeat(40).into();
    let target = "--hostname github.com -- repos/hhenson/alpha/pulls/7";
    let approval = FakeGh::default()
        .on("--include -- repos/hhenson/alpha/pulls/7/reviews", "[]")
        .on(
            "-X POST repos/hhenson/alpha/pulls/7/reviews",
            &approved.to_string(),
        )
        .on("reviews/9/dismissals", &dismissed.to_string())
        .on("reviews/9", &approved.to_string())
        .once(target, &open())
        .once(target, &open())
        .on(target, &moved.to_string());
    let gh = scripted(
        answer(true, PENDING, ""),
        Some(r#"{"status":"failed","details":{"message":"conflict"}}"#),
        &open(),
    );
    gh.rules
        .lock()
        .unwrap()
        .splice(0..0, approval.rules.into_inner().unwrap());
    let inject = bus(&h).await;
    let gh = Before::new(gh, "merge-async/u-1", async move {
        fault(&inject, "sent", true).await
    });
    let result = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller)).await;
    assert!(
        matches!(result, Err(Error::Invalid(ref why)) if why.contains("injected sent failure")),
        "{result:?}"
    );
    assert_eq!(posts(&gh.gh, "pulls/7/reviews --input"), 1);
    assert_eq!(posts(&gh.gh, "reviews/9/dismissals"), 1);
}

/// A failed poll races the PR read-back. Snapshot the accepted intent before
/// injecting the conflicting evidence or hub fault, so even an identical rewrite is visible.
async fn assert_failed_poll_readback(kind: G, write_fault: bool) {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let mut pr = crate::testutil::json("pr-merged.json");
    let after = match kind {
        G::Partial => pr.to_string(),
        G::Wait => {
            pr["merge_commit_sha"] = serde_json::Value::Null;
            pr.to_string()
        }
        G::Blocked => open(),
        _ => unreachable!(),
    };
    let gh = scripted(
        answer(true, PENDING, ""),
        Some(r#"{"status":"failed","details":{"message":"conflict"}}"#),
        &after,
    );
    let inject = bus(&h).await;
    let (snapshot, mut before) = tokio::sync::oneshot::channel();
    let gh = Before::new(gh, "merge-async/u-1", async move {
        snapshot
            .send(inject.state_get("landing.alpha.7").await.unwrap().unwrap())
            .unwrap();
        if write_fault {
            fault(&inject, "sent", true).await;
        }
        if kind == G::Partial {
            fault(&inject, "read", true).await;
        } else if kind == G::Blocked {
            store::put_latest(
                &inject,
                state::KEY_LANDED,
                &format!("20260101T000000Z alpha #7 {MERGE}"),
            )
            .await
            .unwrap();
        }
    });
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_eq!(l.outcome.kind(), kind, "{}", l.outcome.line);
    assert_eq!(l.outcome.head(), HEAD);
    assert_eq!(l.outcome.waiting_after_merge, kind == G::Wait);
    assert_eq!(
        l.outcome.merge_commit(),
        (kind == G::Partial).then_some(MERGE)
    );
    if kind == G::Blocked {
        assert!(
            l.outcome.line.contains("the hub has it merged"),
            "{}",
            l.outcome.line
        );
    }
    assert_eq!(
        b.state_get("landing.alpha.7").await.unwrap().unwrap(),
        before.try_recv().unwrap()
    );
}

#[tokio::test]
async fn failed_poll_readback_partial_keeps_the_merge_commit() {
    for write_fault in [true, false] {
        assert_failed_poll_readback(G::Partial, write_fault).await;
    }
}

#[tokio::test]
async fn failed_poll_readback_wait_keeps_the_merge_evidence_and_intent() {
    for write_fault in [true, false] {
        assert_failed_poll_readback(G::Wait, write_fault).await;
    }
}

#[tokio::test]
async fn failed_poll_readback_blocked_keeps_the_intent_revision() {
    assert_failed_poll_readback(G::Blocked, false).await;
}

#[tokio::test]
async fn failed_poll_diagnostic_write_fault_keeps_the_refusal_for_another_uuid() {
    let Some((_h, b, s)) = setup().await else {
        return;
    };
    let mut earlier = Progress::intent(HEAD);
    earlier.sent = true;
    earlier.uuid = Some("earlier-request".into());
    put(&b, &earlier).await;
    let before = b.state_get("landing.alpha.7").await.unwrap();
    fault(&b, "sent", true).await;

    let gh = scripted(
        answer(true, PENDING, ""),
        Some(r#"{"status":"failed","details":{"message":"conflict"}}"#),
        &open(),
    );
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert_polled_once(&gh);
    assert_eq!(l.outcome.kind(), G::Blocked);
    assert!(
        l.outcome
            .line
            .contains("merge refused (asynchronous merge failed: conflict)")
    );
    assert_eq!(b.state_get("landing.alpha.7").await.unwrap(), before);
}

/// r5 at 7f7a88d, finding 13: a holder whose lease a successor took before the landed
/// comment does not post it (the comment goes through the guard).
#[tokio::test]
async fn r13_an_expired_holder_does_not_post_the_comment() {
    let Some((h, b, s)) = short_lease_hub().await else {
        return;
    };
    put(&b, &Progress::recorded(HEAD, Some(MERGE))).await;
    let mut gh = Interfere::new(
        merged_late().on("issues/7/comments?per_page", "[]"),
        Bus::connect_url(&h.url, None).await.unwrap(),
        "issues/7/comments?per_page",
    );
    gh.lock = Some("alpha");
    let held = LandLock::acquire_every(
        &b,
        "lock.land.alpha",
        "first",
        Duration::ZERO,
        Duration::from_secs(100),
    )
    .await
    .unwrap();
    let o = land::LandOpts {
        notify: false,
        ..opts(Lander::Controller)
    };
    let l = land::merge_locked(&gh, &s, &b, "alpha", 7, HEAD, &o, &held).await;
    assert!(gh.fired());
    assert_eq!(posts(&gh.gh, "issues/7/comments"), 0, "{l:?}");
    assert!(
        matches!(&l, Ok(l) if l.outcome.kind() == G::Partial)
            || matches!(l, Err(Error::LeaseLost(_))),
        "{l:?}"
    );
    assert!(record(&b).await.is_some(), "kept for the successor");
    held.release().await;
    if let Some(l) = gh.held.lock().await.take() {
        l.release().await;
    }
}

// The fencing design (hgl-ai#123 comment 7252648022): sections 2 and 4 on the fence.

/// Section 4: a pin source's record owes the pins. `merge-if-clean` finishes the other
/// steps, keeps the record and says "pins owed", which is no failure. `gh pins sync`, the
/// pins current, marks `PINS` on the evidence (the wrapper's pin at or after the merge)
/// and retires it; without that evidence the record stays owing.
#[tokio::test]
async fn pins_are_owed_until_the_wrapper_shows_them() {
    for evidence in [false, true] {
        let Some(h) = hub() else { return };
        let b = bus(&h).await;
        let mut s = settings();
        s.repos = vec!["hgl-compiler".into()];
        let mut p = Progress::recorded(HEAD, Some(MERGE));
        p.pins = true;
        crate::progress::put_for_test(&b, "hgl-compiler", 7, &p)
            .await
            .unwrap();
        let o = land::LandOpts {
            notify: false,
            comment: false,
            ..opts(Lander::Controller)
        };
        let l = land::merge_once(
            &pins_current_gh(60, MERGE),
            &s,
            &b,
            "hgl-compiler",
            7,
            HEAD,
            &o,
        )
        .await
        .unwrap();
        assert!(l.outcome.is_landed(), "{}", l.outcome.line);
        assert!(
            l.after.iter().any(|a| a.contains("pins owed")),
            "{:?}",
            l.after
        );
        let kept = crate::progress::read(&b, "hgl-compiler", 7)
            .await
            .unwrap()
            .unwrap();
        assert!(
            crate::intent::STEPS.iter().all(|s| kept.has(s)) && !kept.has(crate::progress::PINS)
        );
        let gh = pins_current_gh(60, MERGE);
        if !evidence {
            gh.rules.lock().unwrap().insert(
                0,
                (
                    "hgl-compiler/compare/".into(),
                    answer(true, "{\"status\":\"behind\"}", ""),
                    false,
                ),
            );
        }
        let r = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false).await;
        assert!(matches!(r, Ok(crate::pins::Synced::Current(_))), "{r:?}");
        let left = crate::progress::read(&b, "hgl-compiler", 7).await.unwrap();
        assert_eq!(left.is_none(), evidence, "evidence={evidence}: {left:?}");
    }
}

/// Section 4: retirement is a pure function of the stored record.
#[test]
fn retirement_reads_only_the_record() {
    let mut p = Progress::recorded(HEAD, Some(MERGE));
    assert!(!crate::intent::retirable(&p), "no step done");
    for s in crate::intent::STEPS {
        p.mark(s);
    }
    assert!(crate::intent::retirable(&p));
    p.pins = true;
    assert!(!crate::intent::retirable(&p), "pins owed");
    p.mark(crate::progress::PINS);
    assert!(crate::intent::retirable(&p));
    let mut intent = Progress::intent(HEAD);
    for s in crate::intent::STEPS {
        intent.mark(s);
    }
    assert!(!crate::intent::retirable(&intent), "no merge");
    // A train landing is the coordinator's; retire leaves the lander to discharge (hgl-ai#715).
    let mut train = Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
    for s in crate::intent::STEPS {
        train.mark(s);
    }
    assert!(
        crate::intent::retirable(&train),
        "any lander's finished record"
    );
}

/// Section 2, I4: every GitHub call under the lock, reads included, comes after the lease
/// and hold check. A hold raised during one of the gate's reads stops the next: HOLD, and
/// nothing more is read or written.
#[tokio::test]
async fn a_hold_during_the_gates_reads_stops_the_next_call() {
    let Some((h, b, s)) = setup().await else {
        return;
    };
    let gh = HoldAt {
        gh: entry_reads_gh(1, |g| g),
        bus: bus(&h).await,
        trigger: "check-runs",
        fired: Default::default(),
    };
    let l = land::merge_once(&gh, &s, &b, "alpha", 7, HEAD, &opts(Lander::Controller))
        .await
        .unwrap();
    assert!(gh.fired.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(l.outcome.kind(), G::Hold, "{}", l.outcome.line);
    let calls = gh.gh.calls();
    let at = calls.iter().position(|c| c.contains("check-runs")).unwrap();
    assert_eq!(at + 1, calls.len(), "no call after the hold: {calls:?}");
    assert_eq!(posts(&gh.gh, "merge-async"), 0);
}
