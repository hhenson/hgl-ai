use super::*;
use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};

const BIG: usize = 1 << 20;

/// An event of `kind` for this pull request, at its place.
async fn event(hub: &MemoryHub, kind: &str, pr: u64) -> Message {
    let from = hub.connect("forge");
    let about = About {
        repo: Some("demo".into()),
        pr: Some(pr),
        issue: Some(pr + 100),
        ..Default::default()
    };
    let draft = Draft::new(kind, json!({"pr":pr})).about(about);
    let place = from.publish(draft).await.unwrap().place;
    from.read_at(&place).await.unwrap().unwrap()
}

async fn load(hub: &MemoryHub) -> History {
    History::open(Arc::new(hub.connect("lander")))
        .await
        .unwrap()
}

fn target(pr: u64) -> Target<'static> {
    Target {
        repo: "demo",
        issue: pr + 100,
        pr,
        head: "",
        main: "",
    }
}

fn seen(h: &History, pr: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
    let v = h.view(target(pr), Issues::new());
    (
        v.events.iter().map(|m| m.place.seq).collect(),
        v.passed.iter().map(|r| (*r.start(), *r.end())).collect(),
    )
}

#[tokio::test]
async fn a_reload_has_each_fact_once_at_its_place_over_several_pages() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for (kind, pr) in [
        ("evt.forge.pr", 1),
        ("evt.forge.comment", 1),
        ("evt.forge.pr", 2),
        ("evt.forge.review", 1),
    ] {
        let m = event(&hub, kind, pr).await;
        // Every fact opens a page of its own.
        assert_eq!(h.take(&m, 1).await.unwrap(), is_fact(&m));
        assert!(!h.take(&m, 1).await.unwrap());
    }
    for h in [&h, &load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (4, &[][..]));
        assert_eq!(seen(h, 1), (vec![1, 2, 4], vec![(3, 3)]));
        assert_eq!(seen(h, 2), (vec![3], vec![(1, 2), (4, 4)]));
        assert_eq!(h.task_of("demo", 2), Some(102));
        assert_eq!(h.task_of("other", 2), None);
    }
    let pages = hub.connect("lander").doc_keys(PAGES).await.unwrap();
    assert_eq!(pages.len(), 4);
}

/// A closing issue names neither the task nor the pull request.
#[tokio::test]
async fn the_events_of_a_named_issue_are_kept_in_view_in_any_repository() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for (repo, number) in [("demo", 41), ("tools", 41), ("demo", 42)] {
        let draft = Draft::new(
            "evt.forge.issue",
            json!({"kind":"issue-closed","number":number}),
        )
        .id(format!("{repo}-{number}"))
        .about(hgl_ai_kit::About {
            repo: Some(repo.into()),
            ..Default::default()
        });
        let place = hub.connect("forge").publish(draft).await.unwrap().place;
        let m = hub
            .connect("lander")
            .read_at(&place)
            .await
            .unwrap()
            .unwrap();
        h.take(&m, BIG).await.unwrap();
    }
    let places = |issues: &[(&str, u64)]| {
        let issues = issues.iter().map(|(r, n)| (r.to_string(), *n)).collect();
        let v = h.view(target(1), issues);
        v.events.iter().map(|m| m.place.seq).collect::<Vec<_>>()
    };
    assert!(places(&[]).is_empty());
    assert_eq!(places(&[("demo", 41)]), [1]);
    assert_eq!(places(&[("tools", 41), ("demo", 42)]), [2, 3]);
}

#[tokio::test]
async fn a_skipped_place_stays_missing_until_it_is_delivered() {
    let (hub, _) = MemoryHub::scripted();
    let mut all = Vec::new();
    for _ in 0..5 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut h = load(&hub).await;
    h.take(&all[0], BIG).await.unwrap();
    h.take(&all[4], BIG).await.unwrap();
    assert_eq!(h.missing(), [(2, 4)]);
    h.take(&all[2], BIG).await.unwrap();
    let mut h = load(&hub).await;
    assert_eq!(h.missing(), [(2, 2), (4, 4)]);
    // In neither list, so the judge finds the history incomplete.
    let v = h.view(target(1), Issues::new());
    assert!(crate::evidence::complete_originals(&v.events, &v.passed).is_err());
    h.take(&all[1], BIG).await.unwrap();
    h.take(&all[3], BIG).await.unwrap();
    assert_eq!((h.through(), h.missing()), (5, &[][..]));
    let v = h.view(target(1), Issues::new());
    assert!(crate::evidence::complete_originals(&v.events, &v.passed).is_ok());
}

#[tokio::test]
async fn a_page_written_without_its_head_is_taken_again() {
    for page_bytes in [1, BIG] {
        let (hub, _) = MemoryHub::scripted();
        let first = event(&hub, "evt.forge.pr", 1).await;
        let second = event(&hub, "evt.forge.pr", 1).await;
        let mut h = load(&hub).await;
        h.take(&first, page_bytes).await.unwrap();
        hub.cut(HEAD, 0);
        h.take(&second, page_bytes).await.unwrap_err();
        let mut h = load(&hub).await;
        assert_eq!(seen(&h, 1), (vec![1], vec![]));
        assert!(h.take(&second, page_bytes).await.unwrap());
        assert_eq!(seen(&load(&hub).await, 1), (vec![1, 2], vec![]));
    }
}

#[tokio::test]
async fn another_writer_is_a_conflict_and_a_reload_sees_its_facts() {
    let (hub, _) = MemoryHub::scripted();
    let first = event(&hub, "evt.forge.pr", 1).await;
    let second = event(&hub, "evt.forge.pr", 1).await;
    let (mut a, mut b) = (load(&hub).await, load(&hub).await);
    a.take(&first, BIG).await.unwrap();
    assert!(b.take(&first, BIG).await.unwrap_err().is::<HubError>());
    let mut b = load(&hub).await;
    assert!(!b.take(&first, BIG).await.unwrap());
    b.take(&second, BIG).await.unwrap();
    assert_eq!(seen(&b, 1), (vec![1, 2], vec![]));
}

#[tokio::test]
async fn an_event_that_names_no_work_concerns_every_change() {
    let (hub, _) = MemoryHub::scripted();
    let mut m = event(&hub, "evt.forge.pr", 1).await;
    assert!(concerns(&m, "demo", 101, 1) && concerns(&m, "demo", 1, 9));
    assert!(!concerns(&m, "demo", 102, 2) && !concerns(&m, "other", 101, 1));
    m.env.about = None;
    m.body = json!({});
    assert!(concerns(&m, "demo", 102, 2) && concerns(&m, "other", 1, 1));
    m.body = json!({"task":{"repo":"demo","issue":7}});
    assert!(concerns(&m, "demo", 7, 2) && !concerns(&m, "demo", 8, 2));
}

#[tokio::test]
async fn two_readers_of_a_full_page_cannot_overwrite_each_other() {
    let (hub, _) = MemoryHub::scripted();
    let mut all = Vec::new();
    for _ in 0..3 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut a = load(&hub).await;
    a.take(&all[0], 1).await.unwrap();
    let mut stale = load(&hub).await;
    a.take(&all[1], 1).await.unwrap();
    let e = stale.take(&all[2], 1).await.unwrap_err();
    assert!(e.is::<HubError>(), "{e}");
    let mut stale = load(&hub).await;
    assert_eq!(seen(&stale, 1), (vec![1, 2], vec![]));
    stale.take(&all[2], 1).await.unwrap();
    assert_eq!(seen(&load(&hub).await, 1), (vec![1, 2, 3], vec![]));
}

#[tokio::test]
async fn a_lost_page_or_fact_is_an_error_and_never_a_passed_place() {
    for gone in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        for _ in 0..2 {
            let m = event(&hub, "evt.forge.review", 1).await;
            h.take(&m, 1).await.unwrap();
        }
        let own = hub.connect("lander");
        let last = format!("{PAGES}{}", h.head.pages.last().unwrap());
        let revision = own.doc_get(&last).await.unwrap().unwrap().revision;
        if gone {
            own.doc_delete(&last, revision).await.unwrap();
        } else {
            let empty = json!({"facts":[]});
            own.doc_update(&last, empty, revision).await.unwrap();
        }
        let e = History::load(Arc::new(own)).await.err().unwrap();
        assert!(e.to_string().starts_with("lost evidence"), "{e}");
    }
}

#[tokio::test]
async fn the_time_evt_was_made_is_saved_before_the_first_event_and_kept() {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let made = own.stream_state("evt.>").await.unwrap().created;
    assert_eq!(load(&hub).await.made(), made);
    let saved = own.doc_get(HEAD).await.unwrap().unwrap();
    assert_eq!(saved.value["through"], 0);
    same_evt(&own, made).await.unwrap();

    hub.remake_stream("EVT");
    // Only a start goes over to the new one.
    let h = History::load(Arc::new(hub.connect("lander")))
        .await
        .unwrap();
    assert_eq!(h.made(), made);
    let e = same_evt(&own, h.made()).await.unwrap_err();
    assert!(e.is::<Remade>(), "{e}");

    let doc = own.doc_get(HEAD).await.unwrap().unwrap();
    let mut value = doc.value;
    value.as_object_mut().unwrap().remove("made");
    own.doc_update(HEAD, value, doc.revision).await.unwrap();
    assert!(History::load(Arc::new(own)).await.is_err());
}

#[tokio::test]
async fn two_first_starts_agree_on_one_time() {
    let (hub, _) = MemoryHub::scripted();
    let (first, second) = tokio::join!(load(&hub), load(&hub));
    assert_eq!(first.head, second.head);
    // An unread time is an error, and nothing is saved without it.
    let (hub, _) = MemoryHub::scripted();
    hub.cut("stream:EVT", 0);
    let own = hub.connect("lander");
    assert!(History::open(Arc::new(own)).await.is_err());
    assert!(hub.writes().is_empty());
}

#[tokio::test]
async fn an_evt_made_again_begins_a_new_copy_beside_the_old_one() {
    for stopped in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let own = hub.connect("lander");
        let mut h = load(&hub).await;
        for _ in 0..2 {
            let m = event(&hub, "evt.forge.pr", 1).await;
            h.take(&m, 1).await.unwrap();
        }
        let old = own.doc_get(HEAD).await.unwrap().unwrap().value;
        let pages = own.doc_keys(PAGES).await.unwrap();
        hub.remake_stream("EVT");
        let first = event(&hub, "evt.forge.review", 2).await;
        if stopped {
            // The old head is kept, and still the one in force.
            hub.cut(HEAD, 0);
            let start = History::open(Arc::new(hub.connect("lander"))).await;
            assert!(start.is_err());
            assert_eq!(own.doc_get(HEAD).await.unwrap().unwrap().value, old);
            assert_eq!(own.doc_keys(KEPT).await.unwrap().len(), 1);
        }
        let mut new = load(&hub).await;
        assert_eq!((new.through(), new.missing()), (0, &[][..]));
        assert_eq!(new.facts().count(), 0);
        let before = Before {
            made: h.made(),
            through: 2,
        };
        assert_eq!(new.head.before, Some(before));
        let kept = own.doc_keys(KEPT).await.unwrap();
        assert_eq!(kept.len(), 1);
        let kept = own.doc_get(&kept[0]).await.unwrap().unwrap();
        assert_eq!(kept.value, old);
        assert!(new.take(&first, 1).await.unwrap());
        for h in [&new, &load(&hub).await] {
            assert_eq!(seen(h, 1), (vec![], vec![(1, 1)]));
            assert_eq!(seen(h, 2), (vec![1], vec![]));
            let lost = h.lost().unwrap();
            assert!(lost.ranges.is_empty() && lost.seats.is_some());
            assert_eq!(lost.remade, Some(h.made()));
        }
        for page in pages {
            assert!(own.doc_get(&page).await.unwrap().is_some());
        }
    }
}

/// The bridge's stream can have been another one when those events came.
#[tokio::test]
async fn the_time_of_the_seat_documents_speaks_only_for_a_later_loss() {
    for early in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let mut all = Vec::new();
        let mut h = None;
        if early {
            h = Some(load(&hub).await);
        }
        for _ in 0..5 {
            all.push(event(&hub, "evt.forge.pr", 1).await);
        }
        let mut h = match h {
            Some(h) => h,
            None => load(&hub).await,
        };
        assert!(h.lost().is_none());
        h.take(&all[0], BIG).await.unwrap();
        h.take(&all[4], BIG).await.unwrap();
        let lost = h.lost().unwrap();
        assert_eq!(lost.ranges, Vec::from_iter([(2, 4)].map(|(a, b)| a..=b)));
        assert_eq!(lost.seats.is_some(), early);
        // Neither a restart nor another EVT makes up for it.
        assert_eq!(load(&hub).await.lost(), Some(lost));
        hub.remake_stream("EVT");
        for _ in 0..2 {
            let lost = load(&hub).await.lost().unwrap();
            assert_eq!(lost.seats.is_some(), early);
        }
    }
}

#[tokio::test]
async fn a_head_from_before_the_seat_time_gets_it_at_the_next_start() {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let first = event(&hub, "evt.forge.pr", 1).await;
    let mut h = load(&hub).await;
    h.take(&first, BIG).await.unwrap();
    let doc = own.doc_get(HEAD).await.unwrap().unwrap();
    let mut value = doc.value;
    value.as_object_mut().unwrap().remove("seats").unwrap();
    own.doc_update(HEAD, value, doc.revision).await.unwrap();
    let h = load(&hub).await;
    assert_eq!(h.head.seats.unwrap().after, 1);
    assert_eq!(seen(&h, 1), (vec![1], vec![]));
    // It is saved once: a stream made again since is another one.
    hub.remake_stream("KV_doc_bridge");
    assert_eq!(load(&hub).await.head.seats, h.head.seats);
}

/// The kit gives a message set aside again at the place it had (`unskip`).
#[tokio::test]
async fn a_message_of_an_evt_that_is_gone_is_not_taken() {
    let (hub, _) = MemoryHub::scripted();
    let mut old = Vec::new();
    for _ in 0..3 {
        old.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut h = load(&hub).await;
    h.take(&old[0], BIG).await.unwrap();
    let bare = |m: &Message| Message {
        place: Place::new(hub::EVENTS, m.place.seq),
        ..m.clone()
    };
    // Of this EVT it counts at its place, also where no time was kept.
    assert!(h.take(&bare(&old[1]), BIG).await.unwrap());

    hub.remake_stream("EVT");
    let mut h = load(&hub).await;
    let refused = async |h: &mut History, m: &Message| {
        let e = h.take(m, BIG).await.unwrap_err().to_string();
        assert!(e.contains("not shown to be of the EVT"), "{e}");
    };
    // Its place is empty yet, and then another event's.
    let mut new = Vec::new();
    for _ in 0..4 {
        for m in [&old[2], &bare(&old[2])] {
            refused(&mut h, m).await;
        }
        new.push(event(&hub, "evt.forge.pr", 2).await);
    }
    assert_eq!((h.through(), h.missing()), (0, &[][..]));
    for m in &new {
        assert!(h.take(m, BIG).await.unwrap());
        refused(&mut h, &old[2]).await;
    }
    for h in [&h, &load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (4, &[][..]));
        assert_eq!(seen(h, 1).0, Vec::<u64>::new());
        assert_eq!(seen(h, 2).0, vec![1, 2, 3, 4]);
    }
}
