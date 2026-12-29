use super::*;
use hgl_ai_kit::{About, Draft, Place, hub::memory::MemoryHub};

async fn event(hub: &MemoryHub, pr: u64, kind: &str) -> Result<Message> {
    let forge = hub.connect("forge");
    let about = About {
        repo: Some("demo".into()),
        pr: Some(pr),
        ..Default::default()
    };
    let draft = Draft::new("evt.forge.pr", json!({"kind":kind})).about(about);
    let sent = forge.publish(draft).await?;
    Ok(forge.read_at(&sent.place).await?.unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_later_visit_keeps_the_saved_move_and_legacy_floor() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    let moved = Time::from_timestamp(10, 0).unwrap();
    let earlier = Time::from_timestamp(9, 0).unwrap();
    event(&hub, 12, "pull-request-opened").await?;
    visits.note_head(12, "legacy", 0, "a", None).await?;
    let made = visits.evt().await?.created;
    assert_eq!(visits.move_bound(12, made), None);

    visits.note_head(12, "timed", 0, "b", Some(moved)).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    visits
        .note_head(12, "return", 0, "a", Some(earlier))
        .await?;
    assert_eq!(visits.move_bound(12, made), Some((moved, 1)));
    visits.note_head(12, "return", 0, "a", None).await?;
    assert_eq!(visits.move_bound(12, made), None);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_visit_keeps_its_first_place_and_a_return_gets_a_new_one() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    event(&hub, 12, "pull-request-opened").await?;
    let evt = visits.evt().await?;
    assert!(!visits.knows(12, 1, &evt));
    assert_eq!(visits.note(12, "a", 1).await?, 1);
    event(&hub, 12, "pull-request-edited").await?;
    // The same visit, told of again and after a restart.
    assert_eq!(visits.note(12, "a", 2).await?, 1);
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert!(visits.knows(12, 2, &evt) && !visits.knows(12, 3, &evt));
    assert_eq!(visits.note(12, "a", 0).await?, 1);
    // Another visit counts from where EVT is now.
    assert_eq!(visits.note(12, "b", 2).await?, 2);
    visits.forget(|pr| pr == 12).await?;
    assert!(!Visits::load(lander, "demo").await?.knows(12, 0, &evt));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_the_first_visit_seen_can_have_begun_before_it_was_seen() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert_eq!(visits.began(12), None);
    event(&hub, 12, "pull-request-opened").await?;
    visits.note(12, "a", 1).await?;
    assert_eq!(visits.began(12), Some(0));
    // A push told of since does not say which visit it began.
    event(&hub, 12, "pull-request-synchronized").await?;
    visits.note(12, "a", 2).await?;
    assert_eq!(visits.began(12), Some(0));
    event(&hub, 12, "pull-request-synchronized").await?;
    assert_eq!(visits.note(12, "b", 3).await?, 3);
    assert_eq!(visits.began(12), Some(4));
    event(&hub, 12, "pull-request-edited").await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert_eq!(visits.note(12, "b", 4).await?, 3);
    assert_eq!(visits.began(12), Some(4));
    // A record of an earlier version does not say that it was the first.
    let name = "doc.lander.visits.demo";
    let mut doc = lander.doc_get(name).await?.unwrap();
    let old = doc.value["seen"]["12"].as_object_mut().unwrap();
    old.remove("first").unwrap();
    lander.doc_update(name, doc.value, doc.revision).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    assert_eq!(visits.note(12, "b", 5).await?, 3);
    assert_eq!(visits.began(12), Some(4));
    // Nor do the places of an EVT that was made again.
    hub.remake_stream("EVT");
    event(&hub, 12, "pull-request-read").await?;
    assert_eq!(visits.note(12, "b", 1).await?, 1);
    assert_eq!(visits.began(12), Some(2));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_place_means_nothing_once_evt_was_made_again() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut visits = Visits::load(Arc::new(hub.connect("lander")), "demo").await?;
    for _ in 0..3 {
        event(&hub, 12, "pull-request-edited").await?;
    }
    assert_eq!(visits.note(12, "a", 3).await?, 3);
    hub.remake_stream("EVT");
    event(&hub, 12, "pull-request-read").await?;
    assert!(!visits.knows(12, 1, &visits.evt().await?));
    assert_eq!(visits.note(12, "a", 1).await?, 1);
    assert!(visits.knows(12, 1, &visits.evt().await?));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn of_two_landers_the_one_that_wrote_second_learns_the_first_place() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut a = Visits::load(lander.clone(), "demo").await?;
    let mut b = Visits::load(lander.clone(), "demo").await?;
    a.note(12, "a", 0).await?;
    event(&hub, 12, "pull-request-edited").await?;
    assert!(b.note(12, "a", 0).await.is_err());
    let mut b = Visits::load(lander, "demo").await?;
    assert_eq!(b.note(12, "a", 0).await?, 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn an_open_pull_request_is_known_by_the_last_event_of_its_head() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut facts = Vec::new();
    for (pr, kind) in [
        (12, "pull-request-opened"),
        (12, "pull-request-labelled"),
        (13, "pull-request-read"),
        (12, "pull-request-synchronized"),
        (12, "pull-request-read"),
        (14, "pull-request-opened"),
        (14, "pull-request-closed"),
        (14, "pull-request-read"),
    ] {
        facts.push(event(&hub, pr, kind).await?);
    }
    for _ in 0..2 {
        let mut pulls = BTreeMap::<Name, Pull>::new();
        for (name, pull) in facts.iter().filter_map(Pull::of) {
            pulls.entry(name).or_default().add(&pull);
        }
        let told: Vec<_> = pulls.iter().map(|(n, p)| (n.1, p.told())).collect();
        let want = [(12, Some(Some(4))), (13, Some(Some(3))), (14, Some(None))];
        assert_eq!(told, want);
        // The same from the last to the first.
        facts.reverse();
    }
    Ok(())
}

fn told(seq: u64, head: &str, push: Option<u64>) -> Message {
    let kind = push.map_or("pull-request-read", |_| "pull-request-synchronized");
    let mut body = json!({"kind":kind});
    if let Some(n) = push {
        body["push"] = json!(n);
    }
    let v = json!({"env":{"id":format!("e-{seq}"),"kind":PULLS,"v":1,
        "time":"20261222T090000Z","sender":"forge",
        "about":{"repo":"demo","pr":34,"head":head.repeat(40)}},"body":body});
    Message::decode(v.to_string().as_bytes(), Place::new("EVT", seq)).unwrap()
}

#[test]
fn a_head_came_back_only_by_a_newer_push_after_it_was_left() {
    let head = "a".repeat(40);
    for (facts, want) in [
        (vec![], false),
        // Its first push is told only after the drop.
        (vec![told(6, "a", Some(1))], false),
        (vec![told(6, "b", Some(2))], false),
        (vec![told(6, "b", Some(2)), told(7, "a", Some(3))], true),
        // It was left before the drop, which is of the later visit.
        (vec![told(4, "b", Some(2)), told(5, "a", Some(3))], false),
        (vec![told(4, "b", Some(2)), told(6, "a", Some(3))], false),
        // A read shows no push, and a copy of an old one is no return.
        (vec![told(6, "b", Some(2)), told(7, "a", None)], false),
        (vec![told(6, "b", Some(2)), told(7, "a", Some(1))], false),
        (vec![told(6, "b", None), told(7, "a", Some(2))], true),
    ] {
        let mut all = vec![told(2, "a", Some(1))];
        all.extend(facts);
        let change = ("demo", 34, &*head);
        assert_eq!(came_back(all.iter(), change, 5), want, "{all:?}");
        assert!(!came_back(all.iter(), ("demo", 35, &head), 5));
        assert!(!came_back(all.iter(), ("other", 34, &head), 5));
    }
}

/// hgl-ai#4478.
#[tokio::test(start_paused = true)]
async fn of_unreadable_visits_the_rows_that_read_stay_and_the_others_are_noted_anew() -> Result<()>
{
    let name = "doc.lander.visits.demo";
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    for pr in [12, 13] {
        let place = event(&hub, pr, "pull-request-opened").await?.place.seq;
        visits.note(pr, "a", place).await?;
    }
    event(&hub, 13, "pull-request-edited").await?;
    let mut doc = lander.doc_get(name).await?.unwrap();
    doc.value["seen"]["13"]["after"] = json!("two");
    let raw = doc.value.clone();
    lander.doc_update(name, doc.value, doc.revision).await?;

    let visits = Visits::load(lander.clone(), "demo").await?;
    assert!(visits.mended().unwrap().1.contains("1 rows stay"));
    let kept = lander.doc_keys("doc.lander.unread.visits.demo.").await?;
    assert_eq!(kept.len(), 1);
    assert_eq!(lander.doc_get(&kept[0]).await?.unwrap().value, raw);
    let evt = visits.evt().await?;
    assert!(visits.knows(12, 1, &evt) && !visits.knows(13, 0, &evt));
    assert_eq!(visits.began(12), Some(0));
    // It can have had an earlier visit, also where the lander starts again.
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert!(visits.mended().is_none());
    assert_eq!(visits.note(13, "a", 2).await?, 3);
    assert_eq!(visits.began(13), Some(4));
    // One from after all those were looked at is new.
    visits.sure(Some((evt.created, 2))).await?;
    assert_eq!(visits.unsure.unwrap().after, 3);
    visits.sure(Some((evt.created, 3))).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    let place = event(&hub, 14, "pull-request-opened").await?.place.seq;
    visits.note(14, "a", place).await?;
    assert_eq!((visits.began(13), visits.began(14)), (Some(4), Some(0)));
    Ok(())
}

/// hgl-ai#5390: without a complete history up to the rebuild, a pre-existing
/// pull request can still be silent after an EVT remake, so `unsure` stays set.
#[tokio::test(start_paused = true)]
async fn lost_visits_stay_unsure_across_an_evt_remake() -> Result<()> {
    let name = "doc.lander.visits.demo";
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    for _ in 0..5 {
        event(&hub, 12, "pull-request-edited").await?;
    }
    lander.doc_create(name, json!({"seen":1})).await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    let old = visits.unsure.unwrap();
    assert_eq!(old.after, 5);
    hub.remake_stream("EVT");
    let new_evt = visits.evt().await?;
    event(&hub, 12, "pull-request-read").await?;
    // Neither an incomplete history, a new EVT's `made`, nor a stale `old.made`
    // snapshot clears or resets `unsure`.
    visits.sure(None).await?;
    visits.sure(Some((new_evt.created, 1))).await?;
    visits.sure(Some((old.made, 5))).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    assert_eq!(visits.unsure, Some(old));
    visits.note(12, "a", 1).await?;
    visits.sure(None).await?;
    assert_eq!(visits.unsure, Some(old));
    event(&hub, 13, "pull-request-opened").await?;
    visits.note(13, "a", 2).await?;
    assert_eq!((visits.began(12), visits.began(13)), (Some(2), Some(3)));
    Ok(())
}

/// hgl-ai#5390: a missing range before the rebuild or an earlier lost EVT keeps
/// `unsure` set; once the gap is filled with no lost EVT, `sure` clears it.
#[tokio::test(start_paused = true)]
async fn lost_visits_stay_unsure_until_every_place_up_to_the_rebuild_is_whole() -> Result<()> {
    let name = "doc.lander.visits.demo";
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    for _ in 0..3 {
        event(&hub, 12, "pull-request-edited").await?;
    }
    lander.doc_create(name, json!({"seen":1})).await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    let at = visits.unsure.unwrap();
    assert_eq!(at.after, 3);
    // An earlier EVT lost (`None`) or a gap at place 3 (`through = 2`) keeps `unsure`.
    visits.sure(None).await?;
    visits.sure(Some((at.made, 2))).await?;
    assert_eq!(visits.unsure, Some(at));
    visits.note(12, "a", 3).await?;
    assert_eq!(visits.began(12), Some(4));
    // Once every place up to `at.after` is whole on the same EVT, `unsure` clears.
    visits.sure(Some((at.made, 3))).await?;
    assert!(visits.unsure.is_none());
    let mut visits = Visits::load(lander, "demo").await?;
    assert!(visits.unsure.is_none());
    event(&hub, 14, "pull-request-opened").await?;
    visits.note(14, "a", 4).await?;
    assert_eq!(visits.began(14), Some(0));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_refused_question_is_kept_until_forge_tells_of_the_head_again() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    event(&hub, 12, "pull-request-opened").await?;
    let evt = visits.evt().await?;
    assert!(!visits.refused(12, 1, &evt));
    visits.refuse(12, 1, &evt).await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert!(visits.refused(12, 1, &evt) && !visits.refused(12, 2, &evt));
    assert!(!visits.knows(12, 1, &evt));
    assert_eq!((visits.pulls(), visits.began(12)), (vec![12], None));
    // An ask got an answer. No other visit was known before.
    visits.note(12, "a", 0).await?;
    assert!(!visits.refused(12, 1, &evt));
    assert_eq!(visits.began(12), Some(0));
    visits.refuse(13, 1, &evt).await?;
    visits.forget(|pr| pr == 13).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    assert_eq!(visits.pulls(), [12]);
    // In an EVT made again the place is another.
    visits.refuse(12, 1, &evt).await?;
    hub.remake_stream("EVT");
    assert!(!visits.refused(12, 1, &visits.evt().await?));
    Ok(())
}

/// Its row can have been one of those that were lost.
#[tokio::test(start_paused = true)]
async fn a_refusal_does_not_hide_that_visits_were_lost() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    event(&hub, 12, "pull-request-opened").await?;
    event(&hub, 13, "pull-request-opened").await?;
    lander
        .doc_create("doc.lander.visits.demo", json!({"seen":1}))
        .await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    let evt = visits.evt().await?;
    visits.refuse(12, 1, &evt).await?;
    visits.missing_fork(13, 2, &evt);
    visits.sure(Some((evt.created, evt.last))).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    assert!(visits.unsure.is_none());
    assert!(visits.refused(12, 1, &evt));
    assert!(!visits.refused(13, 2, &evt));
    assert!(!visits.knows(13, 2, &evt));
    // Another miss after the rebuild must not erase the lost visit.
    visits.missing_fork(13, 2, &evt);
    visits.note(12, "a", 2).await?;
    assert_eq!(visits.began(12), Some(evt.last + 1));
    let later = event(&hub, 12, "pull-request-edited").await?;
    let after = visits.note(13, "returned", 2).await?;
    assert_eq!(after, later.place.seq);
    assert_eq!(visits.began(13), Some(after + 1));
    Ok(())
}

/// The receiver answers only about a pull request onto `main`.
#[test]
fn an_edit_that_can_have_moved_the_base_tells_of_it_anew() {
    let event = |seq: u64, body: Value| {
        let v = json!({"env":{"id":format!("e-{seq}"),"kind":PULLS,"v":1,
            "time":"20261222T090000Z","sender":"forge",
            "about":{"repo":"demo","pr":34}},"body":body});
        let m = Message::decode(v.to_string().as_bytes(), Place::new("EVT", seq)).unwrap();
        Pull::of(&m).unwrap().1
    };
    let told = |first: &str, edit: Value| {
        let mut pull = event(1, json!({"kind":first}));
        pull.add(&event(2, edit));
        pull.told()
    };
    let edit = |moved: Value| json!({"kind":"pull-request-edited","base_changed":moved});
    let unsaid = json!({"kind":"pull-request-edited"});
    for first in ["pull-request-opened", "pull-request-read"] {
        assert_eq!(told(first, edit(json!(true))), Some(Some(2)));
        assert_eq!(told(first, unsaid.clone()), Some(Some(2)));
        assert_eq!(told(first, edit(json!(false))), Some(Some(1)));
    }
    assert_eq!(told("pull-request-closed", unsaid.clone()), Some(None));
    assert_eq!(told("pull-request-labelled", unsaid), None);
}

#[tokio::test(start_paused = true)]
async fn receiver_only_returns_cut_the_review_history_across_restart() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    visits.note_head(12, "first", 0, "a", None).await?;
    event(&hub, 12, "pull-request-labelled").await?;
    visits.note_head(12, "elsewhere", 0, "x", None).await?;
    visits.note_head(12, "back", 0, "a", None).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    visits.note_head(12, "follow", 1, "b", None).await?;
    assert_eq!(
        visits.trail(12),
        &[("a".to_owned(), 1), ("b".to_owned(), 1)]
    );
    visits.note_head(12, "returned", 1, "b", None).await?;
    assert_eq!(visits.trail(12), &[("b".to_owned(), 1)]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn saved_visits_keep_only_the_suffix_that_fits() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    for i in 0..=MAX_TRAIL {
        event(&hub, 12, "pull-request-synchronized").await?;
        visits
            .note_head(12, &i.to_string(), 0, &format!("{i:040x}"), None)
            .await?;
    }
    let visits = Visits::load(lander, "demo").await?;
    let trail = visits.trail(12);
    assert_eq!(trail.len(), MAX_TRAIL);
    assert_eq!(trail[0].1, 2);
    assert_eq!(trail.last().unwrap().1, MAX_TRAIL as u64 + 1);

    let mut seen = visits.seen.clone();
    seen.insert(13, seen[&12].clone());
    let mut required = seen.clone();
    for row in required.values_mut() {
        row.trail.clear();
    }
    let minimum = json!({"seen": required});
    let limit = minimum.to_string().len();
    assert_eq!(visits.document(&mut seen, limit), minimum);
    assert_eq!(seen, required);
    Ok(())
}
