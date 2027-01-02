//! hgl-ai#7372: the older build of an author is on another host than its newer one.
use super::{
    absent::{later, look, patience, rescuer},
    away::stop,
    faulty::{Fault, Faulty},
    placement::role_request,
    *,
};

pub(super) const NEW: &str = "20261218-164000-1b0c33";

pub(super) fn of_author(id: &str, head: &str) -> Message {
    let mut ask = role_request(id);
    ask.env.role = Some("implementor".into());
    ask.env.about.as_mut().unwrap().head = Some(head.into());
    ask.body["head"] = head.into();
    ask.body["purpose"] = "iterate".into();
    ask.body["steps"] = json!(["lint"]);
    ask.place = hgl_ai_kit::Place::new("REQ", if id == NEW { 2 } else { 1 });
    ask
}

async fn row(site: &Site, m: &Message) -> Value {
    let (h, id) = (site.h.as_ref(), m.body["id"].as_str().unwrap());
    let asked = json!({"request":m.to_json()});
    let mut r = site.worker.initial(h, id, asked);
    site.worker.stamp(h, &mut r).await.unwrap();
    site.worker.note_order(h, m, &mut r).await.unwrap();
    r
}

#[tokio::test(start_paused = true)]
async fn the_host_of_the_older_build_is_woken_and_stops_it() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let mut old = row(&a, &of_author(FIRST, &"a".repeat(40))).await;
    old["status"] = "running".into();
    a.h.doc_create(&key(FIRST), old).await.unwrap();
    let cancel = Cancel::default();
    let running = (FIRST.to_owned(), cancel.clone());
    a.worker.active.lock().unwrap().extend([running]);

    b.control("draining").await;
    let new = row(&b, &of_author(NEW, &"b".repeat(40))).await;
    b.worker.submit(b.h.clone(), new).await.unwrap();
    // Only its own builder stops a build.
    assert!(!cancel.is_cancelled());
    assert_eq!(
        get(b.h.as_ref(), FIRST).await.unwrap().value["status"],
        "running"
    );
    let wake = a.h.doc_get(&owner::late_doc(LINUX)).await.unwrap();
    assert!(wake.is_some());
    a.worker.stop_superseded(a.h.as_ref()).await.unwrap();
    assert!(cancel.is_cancelled());

    let d = get(a.h.as_ref(), FIRST).await.unwrap();
    a.worker
        .finish(a.h.as_ref(), d, Some("ended"))
        .await
        .unwrap();
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
    a.worker.active.lock().unwrap().clear();
    stop(&b.worker).await;
}

/// A build whose record names its replacement can end while the other builds cannot be read.
#[tokio::test(start_paused = true)]
async fn a_recorded_replacement_is_known_without_the_history() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let mut old = row(&a, &of_author(FIRST, &"a".repeat(40))).await;
    let unread = Faulty::unheld(&a.h, |_, _, _| Fault::No);
    let by = async |r: &Value| a.worker.superseded(unread.as_ref(), r).await;
    assert!(by(&old).await.is_err());
    old["superseded_by"] = NEW.into();
    assert_eq!(by(&old).await.unwrap().as_deref(), Some(NEW));
}

/// Its ask names the host, so no other builder could run it.
#[tokio::test(start_paused = true)]
async fn a_peer_ends_the_older_build_of_an_absent_host_that_it_cannot_run() {
    for (status, newer) in [("queued", true), ("running", true), ("queued", false)] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let mut ask = of_author(FIRST, &"a".repeat(40));
        ask.body["host"] = LINUX.into();
        let mut old = row(&a, &ask).await;
        old["status"] = status.into();
        a.h.doc_create(&key(FIRST), old).await.unwrap();
        if newer {
            let mut new = row(&b, &of_author(NEW, &"b".repeat(40))).await;
            new["status"] = "pass".into();
            new["published"] = true.into();
            b.h.doc_create(&key(NEW), new).await.unwrap();
        }
        let second = chrono::Duration::seconds(1);
        later(&clock, &b, patience() - second).await;
        look(&peer, &b.h).await;
        let saved = get(b.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(saved["status"], status, "it may come back: {saved}");
        later(&clock, &b, second).await;
        look(&peer, &b.h).await;
        let saved = get(b.h.as_ref(), FIRST).await.unwrap().value;
        if newer {
            assert_eq!(saved["status"], "not-run", "{saved}");
            assert_eq!(saved["reason"], superseded::reason(NEW), "{saved}");
            assert_eq!(saved["superseded_by"], NEW, "{saved}");
            assert_eq!(saved["published"], true, "{saved}");
        } else {
            assert_eq!(saved["status"], status, "{saved}");
            assert_eq!(saved["host"], LINUX, "{saved}");
        }
        stop(&peer).await;
    }
}

/// A landing of `demo` for Linux at the place `seq`, and the ID of its build.
fn landing_at(seq: u64) -> (Message, String) {
    let mut event = landed(&seq.to_string().repeat(40));
    event.env.id = format!("landing-{seq}");
    event.place.seq = seq;
    event.body["units"][0]["platforms"] = json!(["linux-x86_64"]);
    let id = next_id(&event, "demo-linux-x86_64");
    (event, id)
}

/// The record of a packaging build that the landing at `seq` asked for.
fn packaging(id: &str, unit: &str, status: &str, seq: u64) -> Value {
    let mut r = record(id, status);
    r["purpose"] = "artifact".into();
    r["unit"] = unit.into();
    r["landing"] = 12.into();
    r["landing_seq"] = seq.into();
    r["fingerprint"] = Value::Null;
    r
}

/// hgl-ai#8362. The host is drained, so neither build can have a place.
#[tokio::test(start_paused = true)]
async fn a_newer_landing_ends_the_older_queued_build_before_it_has_a_place() {
    for newer_first in [false, true] {
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        site.control("draining").await;
        let h = site.h.as_ref();
        let ((first, old), (second, new)) = (landing_at(1), landing_at(2));
        assert_ne!(old, new);
        let mut events = [first, second];
        if newer_first {
            events.reverse();
        }
        site.worker
            .handle(site.h.clone(), &events[0])
            .await
            .unwrap();
        // It stands in the line.
        let waits = if newer_first { &new } else { &old };
        let mut updates = h.doc_watch(&key(waits)).await.unwrap();
        while updates.next().await.unwrap().unwrap().value["queue_position"].is_null() {}
        site.worker
            .handle(site.h.clone(), &events[1])
            .await
            .unwrap();
        let mut updates = h.doc_watch(&key(&old)).await.unwrap();
        let row = loop {
            let row = updates.next().await.unwrap().unwrap().value;
            if row["published"] == true {
                break row;
            }
        };
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], landing::replaced_reason(&new), "{row}");
        assert_eq!(row["superseded_by"], new, "{row}");
        assert!(row["taking_tree"].is_null(), "{row}");
        let row = get(h, &new).await.unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        stop(&site.worker).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_newer_landing_stops_a_running_build_that_nothing_else_waits_for() {
    type Set = fn(&mut Value, &mut Vec<Value>);
    let cases: [(&str, bool, Set); 6] = [
        ("only the landing", true, |_, _| {}),
        ("a retry", false, |old, _| old["retry_of"] = SECOND.into()),
        ("a build for the same work", false, |old, others| {
            old["fingerprint"] = "same".into();
            let mut follower = record(SECOND, "running");
            follower["fingerprint"] = "same".into();
            others.push(follower);
        }),
        ("a release", false, |_, others| {
            others.push(packaging(SECOND, "release", "queued", 1));
        }),
        ("a release with its packages", true, |_, others| {
            let mut release = packaging(SECOND, "release", "running", 1);
            release["packed"] = json!([]);
            others.push(release);
        }),
        ("a release that is replaced too", true, |_, others| {
            others.push(packaging(SECOND, "release", "queued", 1));
            others.push(packaging(THIRD, "release", "pass", 2));
        }),
    ];
    for (what, stops, set) in cases {
        let (memory, _) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let h = a.h.as_ref();
        let mut old = packaging(FIRST, "demo", "running", 1);
        let mut others = vec![packaging(NEW, "demo", "queued", 2)];
        set(&mut old, &mut others);
        h.doc_create(&key(FIRST), old).await.unwrap();
        let new = others[0].clone();
        for row in others {
            let name = key(row["id"].as_str().unwrap());
            h.doc_create(&name, row).await.unwrap();
        }
        let cancel = Cancel::default();
        let running = (FIRST.to_owned(), cancel.clone());
        a.worker.active.lock().unwrap().extend([running]);

        // Another builder took the landing. It wakes this one and stops nothing itself.
        b.worker.end_older(b.h.as_ref(), &new).await;
        assert!(!cancel.is_cancelled(), "{what}");
        let wake = h.doc_get(&owner::late_doc(LINUX)).await.unwrap();
        assert_eq!(wake.is_some(), stops, "{what}");
        a.worker.stop_superseded(h).await.unwrap();
        assert_eq!(cancel.is_cancelled(), stops, "{what}");

        let d = get(h, FIRST).await.unwrap();
        a.worker.finish(h, d, Some("ended")).await.unwrap();
        let row = get(h, FIRST).await.unwrap().value;
        assert_eq!(row["status"], "not-run", "{what}: {row}");
        assert_eq!(row["superseded_by"] == NEW, stops, "{what}: {row}");
        // The reason goes with the entry of the job, so no later job of the build has it.
        a.worker.active.lock().unwrap().clear();
        let old = packaging(FIRST, "demo", "running", 1);
        assert_eq!(a.worker.stopped_for(h, &old).await.unwrap(), None, "{what}");
    }
}

/// The newer build ends between the stop of the older one and its end.
#[tokio::test(start_paused = true)]
async fn a_replaced_build_names_the_newer_one_also_where_that_did_not_run() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.control("draining").await;
    let h = site.h.as_ref();
    let ((first, old), (second, new)) = (landing_at(1), landing_at(2));
    site.worker.handle(site.h.clone(), &first).await.unwrap();
    let mut updates = h.doc_watch(&key(&old)).await.unwrap();
    while updates.next().await.unwrap().unwrap().value["queue_position"].is_null() {}
    let settles = memory.gate(&format!("get:{}", key(&old)));
    site.worker.handle(site.h.clone(), &second).await.unwrap();
    settles.reached().await;
    let ended = site.worker.end(h, &new, None).await.unwrap().value;
    assert_eq!(ended["status"], "not-run", "{ended}");
    settles.open();
    let row = loop {
        let row = updates.next().await.unwrap().unwrap().value;
        if row["published"] == true {
            break row;
        }
    };
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], landing::replaced_reason(&new), "{row}");
    assert_eq!(row["superseded_by"], new, "{row}");
    stop(&site.worker).await;
}

/// Another process of the host runs the older build, and only it writes the end.
#[tokio::test(start_paused = true)]
async fn the_wish_of_the_next_builder_names_the_newer_build() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let row = packaging(FIRST, "demo", "running", 1);
    h.doc_create(&key(FIRST), row).await.unwrap();
    site.worker.ask_end(h, FIRST, Some(NEW)).await.unwrap();
    // An explicit end leaves the reason.
    site.worker.ask_end(h, FIRST, None).await.unwrap();
    let d = get(h, FIRST).await.unwrap();
    site.worker.finish(h, d, Some("ended")).await.unwrap();
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(row["reason"], landing::replaced_reason(NEW), "{row}");
    assert_eq!(row["superseded_by"], NEW, "{row}");
}

/// The peer has none of the packages, so it could not run the release.
#[tokio::test(start_paused = true)]
async fn a_peer_ends_the_replaced_release_of_an_absent_host() {
    for (status, newer) in [("queued", true), ("running", true), ("queued", false)] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let h = b.h.as_ref();
        let mut old = packaging(FIRST, "release", status, 1);
        old["asked"] = json!({"event":{"kind":"evt.lander.landed","id":"landing-1","body":{
            "id":FIRST,"repo":"demo","unit":"release","head":"a".repeat(40),
            "purpose":"artifact","platform":"linux","arch":"x86_64"}}});
        if status == "running" {
            old["packed"] = json!([]);
        }
        a.h.doc_create(&key(FIRST), old).await.unwrap();
        if newer {
            let mut new = packaging(NEW, "release", "queued", 2);
            new["host"] = MAC.into();
            h.doc_create(&key(NEW), new).await.unwrap();
        }
        let second = chrono::Duration::seconds(1);
        later(&clock, &b, patience() - second).await;
        look(&peer, &b.h).await;
        assert_eq!(get(h, FIRST).await.unwrap().value["status"], status);
        later(&clock, &b, second).await;
        look(&peer, &b.h).await;
        let row = get(h, FIRST).await.unwrap().value;
        if newer {
            assert_eq!(row["status"], "not-run", "{row}");
            assert_eq!(row["reason"], landing::replaced_reason(NEW), "{row}");
            assert_eq!(row["superseded_by"], NEW, "{row}");
            assert_eq!(row["published"], true, "{row}");
        } else {
            assert_eq!(row["status"], status, "{row}");
            assert_eq!(row["host"], LINUX, "{row}");
        }
        stop(&peer).await;
    }
}
