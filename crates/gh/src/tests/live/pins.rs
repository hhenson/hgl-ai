use super::*;

/// hgl-ai#715: a train landing records `by: coordinator`. Once the wrapper's pins are
/// current the sync discharges it like the controller's own record, so the train's front
/// handoff advances the car instead of reporting `PARTIAL` forever.
#[tokio::test]
async fn a_train_landed_record_owing_pins_is_discharged_and_the_front_moves_on() {
    use crate::intent::Lander;

    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    s.gates.entry("hgl-compiler".into()).or_default().train = true;
    // The train landed hgl-compiler#7: every step done but the pins, the coordinator's.
    let mut p = crate::progress::Progress::recorded(HEAD, Some(MERGE)).of(Lander::Coordinator);
    p.pins = true;
    for step in crate::intent::STEPS {
        p.mark(step);
    }
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &p)
        .await
        .unwrap();
    // Its front car, as the train left it when the landing went for the pins.
    let lock = LandLock::acquire(&b, "hgl-compiler", "setup", Duration::ZERO)
        .await
        .unwrap();
    let mut snap = crate::train::read(&b, "hgl-compiler").await.unwrap();
    snap.train.cars.push(crate::train::Car {
        pr: 7,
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
    crate::train::write(&b, "hgl-compiler", &lock, &mut snap)
        .await
        .unwrap();
    lock.release().await;
    let revision = snap.revision();
    let front: crate::train::Front = serde_json::from_value(serde_json::json!({
        "repo": "hgl-compiler",
        "pr": 7,
        "head": HEAD,
        "main": "0a".repeat(20),
        "revision": revision,
    }))
    .unwrap();
    let kind = crate::train::land_front(
        &pins_current_gh(60, MERGE),
        &s,
        &b,
        &front,
        controller_builds().into(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        kind,
        crate::gate::Kind::Resumed,
        "the retry finishes the landing"
    );
    assert!(
        crate::progress::read(&b, "hgl-compiler", 7)
            .await
            .unwrap()
            .is_none(),
        "the train-landed record is retired once the pins are current"
    );
    assert!(
        crate::train::read(&b, "hgl-compiler")
            .await
            .unwrap()
            .train
            .cars
            .is_empty(),
        "the train moves on"
    );
}

#[tokio::test]
async fn wrapper_main_must_still_match_after_the_locked_pin_scan() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.pins.truncate(1);
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let pin = "c".repeat(40);
    let git_ref = |sha: &str| serde_json::json!({"object": {"sha": sha}}).to_string();
    let sub = serde_json::json!({"type": "submodule", "sha": pin}).to_string();
    let main = "hgl-project/git/ref/heads/main";
    let gh = FakeGh::default()
        .on("hgl-compiler/git/ref/heads/main", &git_ref(&pin))
        .once(main, &git_ref(&old))
        .on(main, &git_ref(&new))
        .on(
            &format!("hgl-project/contents/hgl-compiler?ref={old}"),
            &sub,
        )
        .on("hgl-project/contents/hgl-compiler?ref=main", &sub);
    let r = crate::pins::sync(&gh, &s, Some(&b), &Default::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::NotLanded(o) if o.kind() == crate::gate::Kind::Wait
            && o.line.contains(&old) && o.line.contains(&new)),
        "{r:?}"
    );
}

/// hgl-ai#133: a compiler landing raised the pins, and the pin pull request's landing
/// stopped after its merge (its record holds the merge, nothing done); the compiler's
/// landing is `PARTIAL`. Its retry finds the pins current, and finishes the pin pull
/// request's landing (`landed.log`, `main`, the record) before its own, rather than delete
/// its own record and leave the pin landing's behind.
#[tokio::test]
async fn a_pin_landing_cut_off_after_its_merge_is_finished_by_the_retry() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin_head = "d".repeat(40);
    // The compiler's landing: every step under the lock done, the pins left.
    let mut src = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    for step in [
        crate::progress::LANDED_LOG,
        crate::progress::MAIN,
        crate::progress::NOTES,
        crate::progress::COMMENT,
    ] {
        src.mark(step);
    }
    crate::progress::put_for_test(&b, "hgl-compiler", 7, &src)
        .await
        .unwrap();
    // The pin pull request's: merged, its `landed.log` write failed.
    let pin = crate::progress::Progress::recorded(&pin_head, Some(pin_merge));
    crate::progress::put_for_test(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();

    let gh = pins_current_gh(50, pin_merge);
    let o = land::LandOpts::default();
    let l = land::land(&gh, &s, &b, "hgl-compiler", 7, HEAD, &o)
        .await
        .unwrap();
    assert_eq!(
        l.outcome.kind(),
        crate::gate::Kind::Resumed,
        "{}",
        l.outcome.line
    );
    assert!(l.outcome.satisfied(), "exit 0");
    assert!(
        l.after
            .iter()
            .any(|a| a.starts_with("hgl-project #50 was merged at 02e99ea5")),
        "{:?}",
        l.after
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(
        log.split_once('\t')
            .unwrap()
            .0
            .ends_with(&format!("hgl-project #50 {pin_merge}")),
        "{log}"
    );
    let main = b.state_get(state::KEY_MAIN).await.unwrap().unwrap().value;
    assert!(
        main.contains(&format!("hgl-project pins hgl-compiler {}", "c".repeat(40))),
        "{main}"
    );
    for (repo, n) in [("hgl-compiler", 7), ("hgl-project", 50)] {
        assert!(
            crate::progress::read(&b, repo, n).await.unwrap().is_none(),
            "{repo} #{n} finished"
        );
    }
    assert_eq!(posts(&gh, "merge-async"), 0, "nothing merged");

    // Only the intent was recorded (the merge commit's write failed), and GitHub shows it
    // merged: `gh pins sync` finishes it too.
    let pin = crate::progress::Progress::intent(&pin_head);
    crate::progress::put_for_test(&b, "hgl-project", 51, &pin)
        .await
        .unwrap();
    // An intent whose pull request is open at its head is the gate's, not resumed here.
    crate::progress::put_for_test(&b, "hgl-project", 52, &pin)
        .await
        .unwrap();
    let open = fixture("pr-open.json")
        .replace("\"number\": 7", "\"number\": 52")
        .replace(HEAD, &pin_head)
        .replace("codex/980-format-patterns", "codex/pins-compiler-cccccccc");
    // A wrapper pull request that is not a pin one, merged, its notes and comment left:
    // its own command finishes it, with them; the sync does not.
    let mut other = crate::progress::Progress::recorded(HEAD, Some(MERGE));
    other.mark(crate::progress::LANDED_LOG);
    other.mark(crate::progress::MAIN);
    crate::progress::put_for_test(&b, "hgl-project", 53, &other)
        .await
        .unwrap();
    let merged = fixture("pr-merged.json").replace("\"number\": 7", "\"number\": 53");
    let gh = FakeGh::default()
        .on("hgl-project/pulls/52", &open)
        .on("hgl-project/pulls/53", &merged)
        .on("auth status", "");
    let gh = {
        let more = pins_current_gh(51, pin_merge);
        let r = std::mem::take(&mut *more.rules.lock().unwrap());
        gh.rules.lock().unwrap().extend(r);
        gh
    };
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Landed(o) if o.outcome().line.starts_with("hgl-project #51 is merged at 02e99ea5")),
        "{r:?}"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert!(
        log.lines()
            .last()
            .unwrap()
            .split_once('\t')
            .unwrap()
            .0
            .ends_with(&format!("hgl-project #51 {pin_merge}")),
        "{log}"
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 51)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 52)
            .await
            .unwrap()
            .is_some(),
        "not merged: left"
    );
    assert_eq!(
        crate::progress::read(&b, "hgl-project", 53)
            .await
            .unwrap()
            .map(|p| p.done),
        Some(vec![
            crate::progress::LANDED_LOG.to_string(),
            crate::progress::MAIN.to_string()
        ]),
        "not a pin pull request: left"
    );
    assert!(!log.contains("hgl-project #53"), "{log}");
    assert_eq!(posts(&gh, "merge-async"), 0);
    // Current, with nothing left to finish.
    for n in [52, 53] {
        crate::progress::delete_for_test(&b, "hgl-project", n)
            .await
            .unwrap();
    }
    let r = crate::pins::sync(&gh, &s, Some(&b), &crate::pins::PinOpts::default(), false)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Current(l) if l == "pins current at cccccccc"),
        "{r:?}"
    );
}

/// hgl-ai#133: two syncs pick the same unfinished pin landing, and the other finishes it
/// first. This one finds it landed: done, not `NotLanded`, and the plan is still read. It
/// finds that before the gate, whose table reports a bot limit for the pull request (r6).
/// A dry run reads the hub too: it names an unfinished pin landing, rather than say the
/// pins are current.
#[tokio::test]
async fn a_pin_landing_finished_by_another_sync_is_done() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let pin = crate::progress::Progress::recorded(&"d".repeat(40), Some(pin_merge));
    crate::progress::put_for_test(&b, "hgl-project", 50, &pin)
        .await
        .unwrap();

    let dry = crate::exec::ReadOnly(pins_current_gh(50, pin_merge));
    let r = crate::pins::sync(&dry, &s, Some(&b), &crate::pins::PinOpts::default(), true)
        .await
        .unwrap();
    assert!(
        matches!(&r, crate::pins::Synced::Would(l) if l == "would finish the landing of the pin pull request hgl-project#50"),
        "{r:?}"
    );
    assert!(
        crate::progress::read(&b, "hgl-project", 50)
            .await
            .unwrap()
            .is_some()
    );

    bot_limit_row(&b, 50).await;
    let gh = Racing::new(
        pins_current_gh(50, pin_merge),
        bus(&h).await,
        pin_merge,
        "hgl-project/pulls/50",
        50,
    );
    let r = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &crate::pins::PinOpts::default(),
        false,
    ))
    .await
    .unwrap();
    assert!(r.ok(), "{r:?}");
    assert!(
        matches!(&r, crate::pins::Synced::Current(l) if l == "pins current at cccccccc"),
        "{r:?}"
    );
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "landed once: {log}");
    assert!(
        b.state_get(state::KEY_MAIN).await.unwrap().is_none(),
        "not finished again"
    );
}

/// r6 on #133: a sync finds an open pin pull request, and another sync lands it while this
/// one waits for the lock. This one finds it landed in `landed.log` before the gate (whose
/// table reports a bot limit): done, not `NotLanded` with "already MERGED".
#[tokio::test]
async fn an_open_pin_pull_request_landed_by_another_sync_is_done() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let mut s = settings();
    s.repos = vec!["hgl-compiler".into()];
    let pin_merge = "02e99ea5e46457bac035ca8a2699b6b6575b32ed";
    let head = "d".repeat(40);
    bot_limit_row(&b, 60).await;
    let stale = format!("{{\"type\":\"submodule\",\"sha\":\"{}\"}}", "b".repeat(40));
    let open = serde_json::json!([{"number": 60, "base": {"ref": "main"}, "head": {
        "ref": "codex/pins-compiler-cccccccc", "sha": head,
        "repo": {"full_name": s.full("hgl-project")}}}])
    .to_string();
    // First match wins: the wrapper's main holds an old compiler pin; the open pull
    // request's head holds the wanted ones.
    let gh = FakeGh::default().on("hgl-project/pulls?head=", &open).on(
        &format!("hgl-project/contents/hgl-compiler?ref={}", "c".repeat(40)),
        &stale,
    );
    let more = pins_current_gh(60, pin_merge);
    let r = std::mem::take(&mut *more.rules.lock().unwrap());
    gh.rules.lock().unwrap().extend(r);
    let gh = Racing::new(gh, bus(&h).await, pin_merge, "hgl-project/pulls?head=", 60);
    let r = Box::pin(crate::pins::sync(
        &gh,
        &s,
        Some(&b),
        &crate::pins::PinOpts::default(),
        false,
    ))
    .await
    .unwrap();
    assert!(r.ok(), "{r:?}");
    assert!(
        matches!(&r, crate::pins::Synced::Landed(o) if o.outcome().kind() == crate::gate::Kind::AlreadyMerged),
        "{r:?}"
    );
    assert_eq!(posts(&gh.gh, "merge-async"), 0, "not merged again");
    let log = b.state_get(state::KEY_LANDED).await.unwrap().unwrap().value;
    assert_eq!(log.lines().count(), 1, "landed once: {log}");
}
