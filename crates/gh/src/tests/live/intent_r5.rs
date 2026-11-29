//! r5's 27 probes on hgl-ai#241 (review 6101701880), one or more per finding (`F1` to
//! `F13`), against a live hub with GitHub scripted. Hub failures are injected with
//! `test.fault.<what>` ([`crate::progress::fault`]).

use super::*;
use crate::lock::LandLock;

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
    let rec = record(&b).await.expect("kept");
    assert!(rec.merge().is_some() && !rec.has(crate::progress::MAIN));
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
    let details = serde_json::json!({"status": "pending", "details": {"uuid": "u-1", "expected_head_sha": HEAD, "merge_method": "merge"}});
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

/// F12: a hold raised during the merge request stops before the poll; the intent sent.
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

/// F3: the record is retired after the pins only under the source lock taken again, and
/// only while it is still this landing's: a successor holding the lock leaves it (PARTIAL);
/// one that wrote its own record and let go has it left (landed).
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
        let want = if release { G::Resumed } else { G::Partial };
        assert_eq!(l.outcome.kind(), want, "{}", l.outcome.line);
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
