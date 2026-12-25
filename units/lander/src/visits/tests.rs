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
    visits.sure(None).await?;
    assert_eq!(visits.unsure.unwrap().after, 3);
    visits.sure(Some((evt.created, 2))).await?;
    assert_eq!(visits.unsure.unwrap().after, 3);
    visits.sure(Some((evt.created, 3))).await?;
    let mut visits = Visits::load(lander, "demo").await?;
    let place = event(&hub, 14, "pull-request-opened").await?.place.seq;
    visits.note(14, "a", place).await?;
    assert_eq!((visits.began(13), visits.began(14)), (Some(4), Some(0)));
    Ok(())
}

/// hgl-ai#5254: across an EVT remake, pre-existing pull requests (silent, reopened, or
/// scanned) stay unsure while pull requests created above the forge's bound qualify as first.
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
    assert!(visits.needs_bound());
    assert_eq!(visits.unsure.unwrap().after, 5);
    hub.remake_stream("EVT");
    event(&hub, 12, "pull-request-read").await?;
    let now = visits.evt().await?.created;
    // Before the forge bound is recorded, every pull request stays unsure.
    assert!(visits.is_unsure(999));
    visits.bound(50).await?;
    assert!(!visits.needs_bound());
    let bounded = visits.unsure.unwrap();
    assert_eq!(bounded.above, Some(50));
    for whole in [None, Some((now, 1)), Some((bounded.made, 5))] {
        visits.sure(whole).await?;
        assert_eq!(visits.unsure, Some(bounded));
    }
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert_eq!(visits.unsure, Some(bounded));
    assert!(!visits.needs_bound());
    visits.note(12, "a", 1).await?;
    visits.sure(None).await?;
    visits.sure(Some((now, 1))).await?;
    assert_eq!(visits.unsure, Some(bounded));
    // Reopened or scanned pre-remake PR #49 (<= 50) stays unsure even on pull-request-opened.
    event(&hub, 49, "pull-request-opened").await?;
    assert_eq!(visits.note(49, "a", 2).await?, 2);
    assert_eq!(visits.began(49), Some(3));
    // Silent pre-remake PR #50 (<= 50) stays unsure when judged without a new event.
    visits.note(50, "a", 0).await?;
    assert_eq!((visits.began(12), visits.began(50)), (Some(2), Some(3)));
    // Genuinely new PR #51 (> 50) created after the bound qualifies as a first visit.
    event(&hub, 51, "pull-request-opened").await?;
    assert_eq!(visits.note(51, "a", 3).await?, 3);
    assert_eq!(visits.began(51), Some(0));
    // A second visit of PR #51 still counts from its new place.
    event(&hub, 51, "pull-request-synchronized").await?;
    assert_eq!(visits.note(51, "b", 4).await?, 4);
    assert_eq!(visits.began(51), Some(5));
    // A refused genuinely new PR #52 (> 50) stays eligible for first visit once answered.
    event(&hub, 52, "pull-request-opened").await?;
    let evt = visits.evt().await?;
    visits.refuse(52, 5, &evt).await?;
    visits.note(52, "a", 5).await?;
    assert_eq!(visits.began(52), Some(0));
    // A second rebuild resets the bound; PR #52 is now <= the new bound, only #53 is new.
    let doc = lander.doc_get(name).await?.unwrap();
    lander
        .doc_update(name, json!({"seen":1}), doc.revision)
        .await?;
    let mut visits = Visits::load(lander, "demo").await?;
    assert!(visits.needs_bound());
    visits.bound(52).await?;
    visits.note(52, "a", 5).await?;
    assert_eq!(visits.began(52), Some(6));
    event(&hub, 53, "pull-request-opened").await?;
    visits.note(53, "a", 6).await?;
    assert_eq!(visits.began(53), Some(0));
    Ok(())
}

/// hgl-ai#5254: a missing range before `unsure.after` keeps PRs up to the forge bound unsure
/// while genuinely new PRs above it qualify as first visits.
#[tokio::test(start_paused = true)]
async fn lost_visits_stay_unsure_while_a_missing_range_holds_earlier_events() -> Result<()> {
    let name = "doc.lander.visits.demo";
    let (hub, _) = MemoryHub::scripted();
    let lander: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
    let mut history = crate::history::History::open(lander.clone()).await?;
    let mut events = Vec::new();
    for (pr, kind) in [
        (12, "pull-request-opened"),
        (50, "pull-request-opened"),
        (12, "pull-request-edited"),
    ] {
        events.push(event(&hub, pr, kind).await?);
    }
    lander.doc_create(name, json!({"seen":1})).await?;
    let mut visits = Visits::load(lander.clone(), "demo").await?;
    assert_eq!(visits.unsure.unwrap().after, 3);
    visits.bound(50).await?;
    // EVT 2 (PR #50) is missing from history.
    history.take(&events[0], 1 << 20).await?;
    history.take(&events[2], 1 << 20).await?;
    assert_eq!(history.through(), 3);
    visits.note(12, "a", 3).await?;
    assert_eq!(visits.began(12), Some(4));
    visits.sure(history.whole_through()).await?;
    assert!(visits.unsure.is_some());
    // A new pull request above the forge bound qualifies even while EVT 2 is missing.
    let opened_51 = event(&hub, 51, "pull-request-opened").await?;
    history.take(&opened_51, 1 << 20).await?;
    visits.note(51, "a", 4).await?;
    assert_eq!(visits.began(51), Some(0));
    // When PR #50 (<= 50) is judged without its event in history, it is not treated as first.
    visits.note(50, "a", 0).await?;
    assert_eq!(visits.began(50), Some(5));
    // Once the missing place is delivered, sure clears unsure for all later pull requests.
    history.take(&events[1], 1 << 20).await?;
    visits.sure(history.whole_through()).await?;
    assert!(visits.unsure.is_none());
    let place = event(&hub, 52, "pull-request-opened").await?.place.seq;
    visits.note(52, "a", place).await?;
    assert_eq!(visits.began(52), Some(0));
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
    lander
        .doc_create("doc.lander.visits.demo", json!({"seen":1}))
        .await?;
    let mut visits = Visits::load(lander, "demo").await?;
    let evt = visits.evt().await?;
    visits.refuse(12, 1, &evt).await?;
    visits.sure(Some((evt.created, 1))).await?;
    assert!(visits.unsure.is_none());
    visits.note(12, "a", 2).await?;
    assert_eq!(visits.began(12), Some(2));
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
