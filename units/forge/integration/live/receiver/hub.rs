//! Order between hub writes and the receiver's last read (criterion 2 of #2962).
use super::*;
use hgl_ai_forge::receiver::hub::Reader;
use std::sync::atomic::{AtomicBool, Ordering};

/// Each change comes after the lander's last read and after the early check.
/// Only the receiver can still see it. None of the documents has an event.
#[tokio::test]
async fn a_hub_change_before_the_receivers_read_refuses_both_refs() {
    let forge = Forge::start().await;
    for (n, (what, why)) in [
        ("freeze", "$KV.doc_rules.rules at"),
        ("replaced", "$KV.doc_builder.build."),
        ("thread", "$KV.doc_owner.thread.> at"),
        ("event", "evt.builder.> at"),
        ("settings", "the landing settings changed"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = Repo::new(&forge, &format!("hub{n}"), false).await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("before", &mut push);
        match what {
            "freeze" => change(&forge.hub, "rules", RULES).await,
            "replaced" => change(&forge.hub, &builder(), BUILD).await,
            "thread" => {
                let h = forge.hub.connect("owner", Arc::new(UtcClock)).await;
                let h = h.unwrap();
                h.doc_create("doc.owner.thread.q9", json!({}))
                    .await
                    .unwrap();
            }
            "event" => event(&forge.hub, &builder(), "evt.builder.built").await,
            _ => write(&forge.path("landing.toml"), "tier = 3\n", 0o600),
        }
        r.open("before", &push);
        let out = r.wait_output("push wait_with_output", push);
        assert!(!out.status.success(), "{what}");
        r.assert_unmoved(what);
        assert!(r.refusals().contains(why), "{what}: {}", r.refusals());
        // Recovery: fence, then read main. It holds no landing.
        let fence = r.mark_after(&r.mark, None);
        r.ok(r.push("lander", "owner", &format!("{fence}:{MARK}")));
        r.mark = fence;
        r.assert_unmoved(what);
        // A new attempt binds what is there now.
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.ok(&mut r.landing(&mark));
        r.assert_landed(&mark);
    }
}

/// Defined behaviour: a write that the hub stores after the receiver's read
/// follows the landing. An attempt that bound the old place is then refused.
#[tokio::test]
async fn a_freeze_after_the_receivers_read_follows_the_landing() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "after", false).await;
    let next = Repo::new(&forge, "next", false).await;
    let mark = r.mark_after(&r.mark, Some(r.land().await));
    let late = next.mark_after(&next.mark, Some(next.land().await));
    r.arm("held");
    let mut push = r.spawn("push", &mut r.landing(&mark));
    r.reached("held", &mut push);
    change(&forge.hub, "rules", RULES).await;
    r.assert_unmoved("stored before the commit");
    r.open("held", &push);
    ok_output(&r, push);
    r.assert_landed(&mark);
    let out = next.output(&mut next.landing(&late));
    assert!(!out.status.success());
    assert!(text(&out).contains("the hub changed"), "{}", text(&out));
    next.assert_unmoved("bound before the freeze");
}

fn ok_output(r: &Repo<'_>, push: Child) {
    let out = r.wait_output("push wait_with_output", push);
    assert!(out.status.success(), "{}", text(&out));
}

/// The hub goes away, or a wait runs out, only after the early check passed.
#[tokio::test]
async fn an_absent_hub_or_a_late_check_refuses_both_refs() {
    let forge = Forge::start().await;
    // Bound to the end of the test, so that nobody else gets the port, and not listening.
    let away = tokio::net::TcpSocket::new_v4().unwrap();
    away.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    // It takes connections and never says a word.
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    for (n, (what, why)) in [
        ("away", "the hub cannot be reached"),
        ("silent", "the hub did not answer in time"),
        ("late", "the check took too long"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = Repo::new(&forge, &format!("away{n}"), false).await;
        let mark = r.mark_after(&r.mark, Some(r.land().await));
        r.arm("before");
        let mut push = r.spawn("push", &mut r.landing(&mark));
        r.reached("before", &mut push);
        let mut other = None;
        let file = r.state().join("receiver.toml");
        let settings = std::fs::read_to_string(&file).unwrap();
        let hub = |port| settings.replace(forge.hub.url(), &format!("nats://127.0.0.1:{port}"));
        match what {
            "away" => write(&file, &hub(away.local_addr().unwrap().port()), 0o600),
            "silent" => {
                write(&file, &hub(silent.local_addr().unwrap().port()), 0o600);
                r.set("hub_wait = \"1s\"");
            }
            _ => {
                // Another writer has the forge's database, longer than the check may take.
                let db = holds_database(&forge);
                r.set("check_limit = \"1s\"\ndatabase_wait = \"60s\"");
                other = Some(db);
            }
        }
        r.open("before", &push);
        let done = r.wait_output("push wait_with_output", push);
        if let Some(db) = other {
            assert!(r.wait_output("holds_database wait", db).status.success());
        }
        assert!(!done.status.success(), "{what}");
        r.assert_unmoved(what);
        assert!(r.refusals().contains(why), "{what}: {}", r.refusals());
    }
}

/// While others write as fast as they can, a write that the hub acknowledged
/// before the read is seen by it, every time.
#[tokio::test]
async fn an_acknowledged_write_is_always_seen_under_load() {
    let hub = start_hub().await;
    let stop = Arc::new(AtomicBool::new(false));
    let mut load = Vec::new();
    for n in 0..4 {
        let h = hub.connect(&builder(), Arc::new(UtcClock)).await.unwrap();
        let stop = stop.clone();
        load.push(tokio::spawn(async move {
            let doc = format!("doc.builder.build.20261222-130000-ab000{n}");
            let mut revision = h.doc_create(&doc, json!({"n": 0})).await.unwrap();
            let mut count = 0u64;
            while !stop.load(Ordering::Relaxed) {
                revision = h
                    .doc_update(&doc, json!({"n": count}), revision)
                    .await
                    .unwrap();
                h.publish(Draft::new("evt.builder.started", json!({})))
                    .await
                    .unwrap();
                count += 2;
            }
            count
        }));
    }
    let reader = Reader::connect(hub.url(), hub.credential("receiver"))
        .await
        .unwrap();
    let rules = hub.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let bridge = hub
        .connect("bridge.host-a", Arc::new(UtcClock))
        .await
        .unwrap();
    let mut revision = rules.doc_get(RULES).await.unwrap().unwrap().revision;
    let documents = now(&hub, "KV_doc_rules", "$KV.doc_rules.rules").await;
    let events = now(&hub, "EVT", "evt.bridge.turn").await;
    let at = |bound: &Bound, after| Bound {
        after,
        ..bound.clone()
    };
    for n in 0..200 {
        let old = revision;
        revision = rules.doc_update(RULES, json!({"n": n}), old).await.unwrap();
        let sent = bridge
            .publish(Draft::new("evt.bridge.turn", json!({})))
            .await
            .unwrap();
        for (bound, seq) in [(&documents, revision.0), (&events, sent.place.seq)] {
            let missed = reader.unchanged(&[at(bound, seq - 1)]).await;
            let err = missed.expect_err("an acknowledged write was not seen");
            assert!(err.to_string().contains("the hub changed"), "{err}");
            reader.unchanged(&[at(bound, seq)]).await.unwrap();
        }
    }
    // A stream that is behind what the attempt read is another one.
    let err = reader.unchanged(&[at(&events, u64::MAX / 2)]).await;
    assert!(err.unwrap_err().to_string().contains("is not the one"));
    stop.store(true, Ordering::Relaxed);
    for task in load {
        assert!(task.await.unwrap() > 0);
    }
}

/// An event that was stored and has aged out leaves no trace but the stream's
/// first sequence. A purge up to a sequence leaves the stream as age does.
#[tokio::test]
async fn a_place_that_retention_has_passed_is_refused() {
    let hub = start_hub().await;
    let reader = Reader::connect(hub.url(), hub.credential("receiver"))
        .await
        .unwrap();
    event(&hub, "bridge.host-a", "evt.bridge.turn").await;
    let bound = now(&hub, "EVT", "evt.builder.>").await;
    let events = hub.admin().get_stream("EVT").await.unwrap();
    // All that was read has aged out, and nothing after it: still whole.
    let next = bound.after + 1;
    events.purge().sequence(next).await.unwrap();
    reader
        .unchanged(std::slice::from_ref(&bound))
        .await
        .unwrap();
    // The event that would refuse the attempt has aged out too.
    event(&hub, &builder(), "evt.builder.built").await;
    event(&hub, "bridge.host-a", "evt.bridge.turn").await;
    events.purge().sequence(next + 1).await.unwrap();
    let err = reader.unchanged(&[bound]).await.unwrap_err().to_string();
    assert!(err.contains("no longer holds"), "{err}");
    // A new attempt binds what is there now.
    let bound = now(&hub, "EVT", "evt.builder.>").await;
    reader.unchanged(&[bound]).await.unwrap();
}

/// A stream deleted and made again, then written past the bound sequence.
#[tokio::test]
async fn a_stream_made_again_is_refused_at_any_sequence() {
    let hub = start_hub().await;
    let reader = Reader::connect(hub.url(), hub.credential("receiver"))
        .await
        .unwrap();
    event(&hub, &builder(), "evt.builder.built").await;
    let bound = now(&hub, "EVT", "evt.builder.>").await;
    let old = hub.admin().get_stream("EVT").await.unwrap();
    let config = old.cached_info().config.clone();
    hub.admin().delete_stream("EVT").await.unwrap();
    hub.admin().create_stream(config).await.unwrap();
    for _ in 0..=bound.after {
        event(&hub, "bridge.host-a", "evt.bridge.turn").await;
    }
    let again = now(&hub, "EVT", "evt.builder.>").await;
    assert!(again.after > bound.after);
    let err = reader.unchanged(&[bound]).await.unwrap_err().to_string();
    assert!(err.contains("is not the one"), "{err}");
    reader.unchanged(&[again]).await.unwrap();
}

/// Every refusal in the output of a push, or in what the hooks wrote.
fn stated(text: &str) -> Vec<Refusal> {
    text.lines()
        .filter_map(|l| l.split_once("hgl-refused "))
        .map(|(_, line)| serde_json::from_str(line.trim()).unwrap())
        .collect()
}

/// The early check tells the lander. The check under Git's locks tells the
/// forge's log the same.
#[tokio::test]
async fn a_refusal_states_the_attempt_and_the_place_that_the_hub_passed() {
    let forge = Forge::start().await;
    let r = Repo::new(&forge, "stated", false).await;
    let attempt = |land: Option<Land>| Attempt {
        v: 1,
        receiver: r.receiver.clone(),
        nonce: hgl_ai_kit::hub::new_id(),
        land,
    };
    let refused = |mut push: Command| {
        let out = r.output(&mut push);
        assert!(!out.status.success());
        r.assert_unmoved("refused");
        let [said] = <[Refusal; 1]>::try_from(stated(&text(&out))).unwrap();
        said
    };
    let want = |bound: &Bound, found: u64| Passed {
        stream: bound.stream.clone(),
        subject: bound.subject.clone(),
        after: bound.after,
        found,
    };

    // Stored after the lander's read, before the push.
    let old = attempt(Some(r.land().await));
    let events = |a: &Attempt| {
        let hub = &a.land.as_ref().unwrap().evidence.as_ref().unwrap().hub;
        let find = |b: &&Bound| b.subject == "evt.builder.>";
        hub.iter().find(find).unwrap().clone()
    };
    event(&forge.hub, "bridge.host-a", "evt.bridge.seat").await;
    event(&forge.hub, &builder(), "evt.builder.built").await;
    event(&forge.hub, &builder(), "evt.builder.built").await;
    let said = refused(r.landing(&r.mark_with(&r.mark, &old)));
    assert_eq!(said.nonce.as_ref(), Some(&old.nonce));
    let at = events(&old);
    // The first one after the place, and not an event of another subject.
    assert_eq!(said.hub, Some(want(&at, at.after + 2)));

    // Stored after the early check: only the forge's log has it.
    let late = attempt(Some(r.land().await));
    r.arm("before");
    let mut push = r.spawn("push", &mut r.landing(&r.mark_with(&r.mark, &late)));
    r.reached("before", &mut push);
    event(&forge.hub, &builder(), "evt.builder.built").await;
    r.open("before", &push);
    let out = r.wait_output("push wait_with_output", push);
    assert!(!out.status.success());
    r.assert_unmoved("late");
    let [said] = <[Refusal; 1]>::try_from(stated(&r.refusals())).unwrap();
    let at = events(&late);
    assert_eq!(said.nonce.as_ref(), Some(&late.nonce));
    assert_eq!(said.hub, Some(want(&at, at.after + 1)));

    // Every other reason, with the nonce wherever it can be read.
    let good = r.land().await;
    let mut visit = attempt(Some(good.clone()));
    visit.land.as_mut().unwrap().visit = "0".repeat(64);
    let mut version = attempt(Some(good.clone()));
    version.v = 3;
    let mut bare = attempt(Some(good));
    bare.land.as_mut().unwrap().evidence = None;
    for (stated, why) in [
        (visit, "since the attempt's visit"),
        (version, "does not know the version"),
        (bare, "no valid attempt"),
    ] {
        let said = refused(r.landing(&r.mark_with(&r.mark, &stated)));
        assert_eq!((said.nonce, said.hub), (Some(stated.nonce), None), "{why}");
        assert!(said.reason.contains(why), "{}", said.reason);
    }
    let mut fence = attempt(None);
    fence.receiver = "0".repeat(32);
    let said = refused(r.fence(&r.mark_with(&r.mark, &fence)));
    assert_eq!(said.nonce, Some(fence.nonce));
    let said = refused(r.landing(&r.commit("lander", &[&r.mark])));
    assert_eq!((said.nonce, said.hub), (None, None));
}

#[tokio::test]
async fn a_matching_key_in_a_recreated_bucket_has_no_reportable_place() {
    let hub = start_hub().await;
    let reader = Reader::connect(hub.url(), hub.credential("receiver"))
        .await
        .unwrap();
    let stream = "KV_doc_rules";
    let bound = now(&hub, stream, "$KV.doc_rules.rules").await;
    let old = hub.admin().get_stream(stream).await.unwrap();
    let config = old.cached_info().config.clone();
    hub.admin().delete_stream(stream).await.unwrap();
    hub.admin().create_stream(config).await.unwrap();
    let rules = hub.connect("rules", Arc::new(UtcClock)).await.unwrap();
    let mut revision = rules.doc_create(RULES, json!({"n":0})).await.unwrap();
    for n in 1..=bound.after {
        revision = rules
            .doc_update(RULES, json!({"n":n}), revision)
            .await
            .unwrap();
    }
    assert!(revision.0 > bound.after);
    let error = reader.unchanged(&[bound]).await.unwrap_err();
    assert!(error.downcast_ref::<Passed>().is_none());
    assert!(error.to_string().contains("is not the one"), "{error}");
}
