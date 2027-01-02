//! The designer's read of a change that touches the owner's `read_paths`
//! (hgl-ai#5145), in a repository whose only row is `repository`.
use super::matrix::{about, ask_read, asked, binds_the_read, designers, read, review_again, says};
use super::repository::{begin, change, set_up};
use super::*;

const ONLY: &str = "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n";
const NO_REQUEST: &str = "the coordinator's request for the designer's read of the change";

fn over(hub: &MemoryHub) -> bool {
    landed(hub) || ended(hub)
}

/// The lander holds this change for the read, and has asked for no gate.
async fn held(rig: Rig, settings: &str) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    let units = format!("{settings}{ONLY}");
    let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
    designers(&fleet, &["designer"]).await?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| over(hub) || says(hub, 1, NO_REQUEST)).await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    Ok((fleet, hub, lander, running))
}

/// The coordinator asks for the read, and the designer passes the change.
async fn pass(fleet: &Fleet) -> Result<()> {
    ask_read(fleet, fleet.hub("lander").events_tail().await?.seq).await?;
    read(fleet).await
}

#[tokio::test]
async fn a_change_of_a_read_path_lands_only_after_the_read_and_a_later_review() -> Result<()> {
    let rig = change("", None, &["context/core.md", "src/b"]).await?;
    let (fleet, hub, lander, running) = held(rig, "read_paths=['context/']\n").await?;
    let facts = fleet.facts().await?;
    pass(&fleet).await?;
    // The review that was there was asked for before the read.
    until(&lander, &hub, |hub| {
        over(hub) || says(hub, 2, "not asked for after the designer's read")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    review_again(&fleet, &facts).await?;
    until(&lander, &hub, over).await;
    assert!(stated(&hub, REFUSED).is_empty());
    let event = &stated(&hub, LANDED)[0];
    assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
    assert_eq!(
        asked(&fleet),
        [("repository".to_owned(), "linux".to_owned())]
    );
    binds_the_read(&fleet).await?;
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_waived_review_waives_no_read_of_a_read_path() -> Result<()> {
    let rig = change("", None, &["context/core.md"]).await?;
    let settings = "read_paths=['context/']\ntiers.2.review_receipt=false\n";
    let (fleet, hub, lander, running) = held(rig, settings).await?;
    pass(&fleet).await?;
    until(&lander, &hub, over).await;
    assert!(stated(&hub, REFUSED).is_empty());
    binds_the_read(&fleet).await?;
    running.stop().await?;
    Ok(())
}

/// Without the setting, with an empty list and with other paths.
#[tokio::test]
async fn a_change_of_no_read_path_needs_no_read() -> Result<()> {
    for settings in ["", "read_paths=[]\n", "read_paths=['context/roles/']\n"] {
        let rig = change("", None, &["context/core.md"]).await?;
        let units = format!("{settings}{ONLY}");
        let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, over).await;
        assert!(stated(&hub, REFUSED).is_empty(), "{settings}");
        assert!(!says(&hub, 1, "designer"), "{settings}");
        let attempt = attempts(&fleet.rig.primary)[0].to_string();
        assert!(!attempt.contains("evt.roles.done"), "{attempt}");
        running.stop().await?;
    }
    Ok(())
}

/// Both names of a rename count.
#[tokio::test]
async fn a_rename_away_from_a_read_path_or_to_one_needs_the_read() -> Result<()> {
    for listed in ["core.md", "moved.md"] {
        let mut rig = Rig::new().await?;
        let ws = rig.primary.clone();
        let files = |name| [("a", "1\n"), (name, "the core\n"), ("tests.toml", TESTS)];
        let main = unit_commit(&ws, &[], "", &files("core.md")).await?;
        let head = unit_commit(&ws, &[&main], "", &files("moved.md")).await?;
        for (name, to) in [(MAIN, &main), (SOURCE, &head), ("refs/pull/34/head", &head)] {
            ws.run_checked(&["update-ref", name, to], None, None)
                .await?;
        }
        rig.staged = rig.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        let settings = format!("read_paths=['{listed}']\n");
        let (_fleet, _hub, _lander, running) = held(rig, &settings).await?;
        running.stop().await?;
    }
    Ok(())
}

/// The read, the later review and the architect's sign-off are each needed.
#[tokio::test]
async fn a_read_path_under_the_architects_bar_needs_both() -> Result<()> {
    let rig = change("", None, &["context/core.md"]).await?;
    let settings = "read_paths=['context/']\nowner_bar=true\nsignoff_paths=['context/']\n";
    let (fleet, hub, lander, running) = held(rig, settings).await?;
    let facts = fleet.facts().await?;
    pass(&fleet).await?;
    review_again(&fleet, &facts).await?;
    until(&lander, &hub, |hub| {
        let last = stated(hub, STATUS).pop();
        over(hub) || last.is_some_and(|m| row(&m, 1).0 == "holds" && row(&m, 2).0 == "holds")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 3), ("missing", "missing architect signoff"));

    let mut signoff: Value = serde_json::from_str(include_str!(
        "../../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
    ))?;
    let body = &mut signoff["body"];
    body["pr"] = json!(34);
    body["head"] = json!(fleet.rig.staged.head);
    body["main"] = json!(fleet.rig.staged.main);
    let signoff = Draft::new("evt.roles.signoff", body.take())
        .v(2)
        .id("architect-signoff")
        .about(about(&fleet))
        .from_seat("architect", "architect");
    fleet.hub("bridge.host-a").publish(signoff).await?;
    until(&lander, &hub, over).await;
    assert!(stated(&hub, REFUSED).is_empty());
    binds_the_read(&fleet).await?;
    running.stop().await?;
    Ok(())
}

/// The gate has passed. The owner adds the line before the attempt, or while its
/// checks run: `at` counts the reads of the EVT tail.
#[tokio::test]
async fn a_line_added_after_the_gate_holds_for_that_landing_too() -> Result<()> {
    let changed = "landing settings changed";
    for (at, why) in [(0, NO_REQUEST), (1, changed), (2, changed), (3, changed)] {
        let (hub, _) = MemoryHub::scripted();
        let h = Arc::new(hub.connect("lander"));
        let r = Rig::new().await?;
        let (msg, _, peers) = dispatch_inputs(&r, &hub).await?;
        let rules = hub.connect("rules");
        rules
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        let file = peers.settings.path();
        let add = || -> Result<()> {
            let text = std::fs::read_to_string(file)?;
            let line = "[github.gate.demo]\n";
            let with = text.replace(line, &format!("{line}read_paths=['units/demo/change']\n"));
            assert_ne!(with, text);
            Ok(std::fs::write(file, with)?)
        };
        if at == 0 {
            add()?;
        }
        let looks = std::cell::Cell::new(0);
        let tail = async || {
            looks.set(looks.get() + 1);
            if looks.get() == at {
                add()?;
            }
            Ok(9)
        };
        let (staged, mark) = (r.staged.clone(), r.mark.clone());
        let sent = journal
            .attempt(&r.remote, staged, mark, &peers.gate(), tail)
            .await;
        let e = sent.unwrap_err().to_string();
        assert!(e.contains(why), "{at}: {e}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(journal.record().is_some(), at > 1, "{at}");
        if at == 1 {
            // The next look goes by the new line.
            let (staged, mark) = (r.staged.clone(), r.mark.clone());
            let sent = journal
                .attempt(&r.remote, staged, mark, &peers.gate(), async || Ok(9))
                .await;
            let e = sent.unwrap_err().to_string();
            assert!(e.contains(NO_REQUEST), "{e}");
        }
    }
    Ok(())
}
