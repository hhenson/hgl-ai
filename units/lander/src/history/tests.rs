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
    History::load(Arc::new(hub.connect("lander")))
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

async fn seen(h: &mut History, pr: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
    let v = h.view(target(pr), Issues::new()).await.unwrap();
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
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (4, &[][..]));
        assert_eq!(seen(h, 1).await, (vec![1, 2, 4], vec![(3, 3)]));
        assert_eq!(seen(h, 2).await, (vec![3], vec![(1, 2), (4, 4)]));
        assert_eq!(h.pulls().task_of("demo", 2), Some(102));
        assert_eq!(h.pulls().task_of("other", 2), None);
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
    let cases: [(&[(&str, u64)], &[u64]); 3] = [
        (&[], &[]),
        (&[("demo", 41)], &[1]),
        (&[("tools", 41), ("demo", 42)], &[2, 3]),
    ];
    for (issues, want) in cases {
        let issues = issues.iter().map(|(r, n)| (r.to_string(), *n)).collect();
        let v = h.view(target(1), issues).await.unwrap();
        let places: Vec<_> = v.events.iter().map(|m| m.place.seq).collect();
        assert_eq!(places, want);
    }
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
    let v = h.view(target(1), Issues::new()).await.unwrap();
    assert!(crate::evidence::complete_originals(&v.events, &v.passed).is_err());
    h.take(&all[1], BIG).await.unwrap();
    h.take(&all[3], BIG).await.unwrap();
    assert_eq!((h.through(), h.missing()), (5, &[][..]));
    let v = h.view(target(1), Issues::new()).await.unwrap();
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
        assert_eq!(seen(&mut h, 1).await, (vec![1], vec![]));
        assert!(h.take(&second, page_bytes).await.unwrap());
        let mut h = load(&hub).await;
        assert_eq!(seen(&mut h, 1).await, (vec![1, 2], vec![]));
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
    assert_eq!(seen(&mut b, 1).await, (vec![1, 2], vec![]));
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
    assert_eq!(seen(&mut stale, 1).await, (vec![1, 2], vec![]));
    stale.take(&all[2], 1).await.unwrap();
    let mut h = load(&hub).await;
    assert_eq!(seen(&mut h, 1).await, (vec![1, 2, 3], vec![]));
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
    let mut h = load(&hub).await;
    let m = event(&hub, "evt.forge.pr", 1).await;
    h.take(&m, BIG).await.unwrap();
    for h in [&h, &load(&hub).await] {
        assert_eq!(h.made(), made);
        let e = same_evt(&own, h.made()).await.unwrap_err();
        assert!(e.is::<Remade>(), "{e}");
    }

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
    assert!(History::load(Arc::new(own)).await.is_err());
    assert!(hub.writes().is_empty());
}

/// hgl-ai#3776. Each fact has a page of its own here.
#[tokio::test]
async fn full_pages_are_put_away_and_every_fact_stays_at_its_place() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let count = 3 * LISTED as u64;
    let mut late = None;
    for seq in 1..=count {
        // Pull request 1 has the first place and the last, 2 all others.
        let pr = if seq == 1 || seq == count { 1 } else { 2 };
        let m = event(&hub, "evt.forge.pr", pr).await;
        // One place comes only after its neighbours were put away.
        match seq {
            2 => late = Some(m),
            _ => assert!(h.take(&m, 1).await.unwrap()),
        }
    }
    assert_eq!(h.missing(), [(2, 2)]);
    h.take(&late.unwrap(), 1).await.unwrap();
    assert!(h.head.pages.len() <= LISTED && !h.head.index.is_empty());
    assert!(h.read.is_empty());
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (count, &[][..]));
        let want = (vec![1, count], vec![(2, count - 1)]);
        assert_eq!(seen(h, 1).await, want);
        // Only the page of the first was read again, or the last one too.
        assert!((1..=2).contains(&h.read.len()), "{}", h.read.len());
        let of_2 = h.of_pull("demo", 2).await.unwrap();
        let places: Vec<_> = of_2.iter().map(|m| m.place.seq).collect();
        assert_eq!(places, (2..count).collect::<Vec<_>>());
        assert_eq!(h.read.len(), KEPT);
        assert_eq!(h.pulls().task_of("demo", 1), Some(101));
        for seq in [1, 2, count] {
            let place = Place::new(hub::EVENTS, seq);
            let own = hub.connect("lander");
            let m = own.read_at(&place).await.unwrap().unwrap();
            assert!(!h.take(&m, 1).await.unwrap());
        }
    }
}

/// The head of a copy made before there was an index names all its pages.
#[tokio::test]
async fn a_long_list_of_pages_is_put_away_in_documents_of_the_page_size() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for _ in 0..LISTED {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, 1).await.unwrap();
    }
    assert!(h.head.index.is_empty());
    // Two pages fit in one index document.
    let page = serde_json::to_vec(&h.pages[LISTED - 1]).unwrap().len();
    let ids = h.put_away(2 * (page + 1) + FRAME).await.unwrap();
    assert_eq!(ids.len(), LISTED / 2);
    let own = hub.connect("lander");
    for id in ids {
        let doc = own.doc_get(&format!("{INDEX}{id}")).await.unwrap().unwrap();
        assert_eq!(doc.value["pages"].as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn a_page_that_was_put_away_and_is_lost_or_cut_is_an_error() {
    for gone in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        for _ in 0..=LISTED {
            let m = event(&hub, "evt.forge.review", 1).await;
            h.take(&m, 1).await.unwrap();
        }
        let own = hub.connect("lander");
        let first = format!("{PAGES}{}", h.pages[0].id);
        let revision = own.doc_get(&first).await.unwrap().unwrap().revision;
        let e = if gone {
            own.doc_delete(&first, revision).await.unwrap();
            History::load(Arc::new(own)).await.err().unwrap()
        } else {
            let empty = json!({"facts":[]});
            own.doc_update(&first, empty, revision).await.unwrap();
            // Seen once it is read, and never as a passed place.
            let mut h = load(&hub).await;
            h.view(target(1), Issues::new()).await.err().unwrap()
        };
        assert!(e.to_string().starts_with("lost evidence"), "{e}");
    }
}

/// A fact can only be judged if the index leads to it.
#[tokio::test]
async fn the_index_finds_each_fact_that_concerns_a_change() {
    let (hub, _) = MemoryHub::scripted();
    let mut m = event(&hub, "evt.forge.pr", 1).await;
    let about = m.env.about.clone();
    for (repo, body) in [
        (Some("demo"), json!({"pr":1})),
        (Some("demo"), json!({"number":101})),
        (Some("Demo"), json!({"number":1})),
        (Some("other"), json!({"seat":{"repo":"demo","issue":101}})),
        (None, json!({"task":{"issue":101}})),
        (None, json!({"repo":"demo"})),
        (None, json!({"repo":"demo","number":1})),
        (None, json!({})),
    ] {
        m.env.about = about.clone().filter(|_| repo.is_some()).map(|mut a| {
            (a.repo, a.pr, a.issue) = (repo.map(str::to_owned), None, None);
            a
        });
        m.body = body;
        let wanted: Vec<_> = [Some("demo"), None]
            .into_iter()
            .flat_map(|r| [Some(101), Some(1), None].map(|n| subject(r, n)))
            .collect();
        let found = subjects(&m).iter().any(|s| wanted.contains(s));
        assert!(found, "{:?}", m.body);
        assert_eq!(concerns(&m, "demo", 101, 1), repo != Some("Demo"));
    }
}
