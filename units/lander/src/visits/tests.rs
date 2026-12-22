use super::*;
use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};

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
    let of = |repo| pulls(facts.iter(), repo);
    assert_eq!(
        of("demo"),
        [(12, Some(4)), (13, Some(3)), (14, None)].into()
    );
    assert!(of("other").is_empty());
    Ok(())
}
