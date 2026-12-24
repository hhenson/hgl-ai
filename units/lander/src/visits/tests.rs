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

/// A new head is no return, however late it is seen.
#[test]
fn a_return_is_the_newest_push_back_to_a_head_that_was_left() {
    let head = "a".repeat(40);
    let mut unnamed = told(4, "b", Some(2));
    unnamed.env.about.as_mut().unwrap().head = None;
    for (facts, want) in [
        (vec![], 0),
        (vec![told(2, "a", Some(1)), told(3, "a", None)], 0),
        (vec![told(2, "b", Some(1)), told(3, "a", Some(2))], 0),
        // It is away, or only a read or an old push names it again.
        (vec![told(2, "a", Some(1)), told(3, "b", Some(2))], 0),
        (
            vec![
                told(2, "a", Some(1)),
                told(3, "b", Some(2)),
                told(4, "a", None),
                told(5, "a", Some(1)),
            ],
            0,
        ),
        (
            vec![
                told(2, "a", Some(1)),
                told(3, "b", Some(2)),
                told(4, "a", None),
                told(5, "a", Some(3)),
                told(6, "a", Some(3)),
            ],
            5,
        ),
        (
            vec![
                told(2, "a", Some(1)),
                told(3, "b", Some(2)),
                told(4, "a", Some(3)),
                told(5, "b", Some(4)),
                told(6, "a", Some(5)),
            ],
            6,
        ),
        (
            vec![told(2, "a", Some(1)), unnamed, told(5, "a", Some(3))],
            5,
        ),
    ] {
        assert_eq!(
            returned(facts.iter(), ("demo", 34, &head)),
            want,
            "{facts:?}"
        );
        assert_eq!(returned(facts.iter(), ("demo", 35, &head)), 0);
        assert_eq!(returned(facts.iter(), ("other", 34, &head)), 0);
    }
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
