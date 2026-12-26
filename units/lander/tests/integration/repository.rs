//! The gate by the owner's rows: a repository without `units/`, the paths
//! outside them, and settings that do not fit the repository (hgl-ai#3543).
use super::*;
use hgl_ai_lander::builds::Change;

const ONLY: &str = "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n";
const DEMO: &str = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";

/// A child of this commit with one more file.
async fn with_file(ws: &GitWorkspace, parent: &str, path: &str) -> Result<String> {
    with_text(ws, parent, path, "new\n").await
}

/// A child of this commit with this text at this path.
pub(super) async fn with_text(
    ws: &GitWorkspace,
    parent: &str,
    path: &str,
    text: &str,
) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(text.as_bytes()),
        )
        .await?;
    let entry = format!("100644,{},{path}", blob.trim());
    ws.run_checked(&["read-tree", parent], None, None).await?;
    ws.run_checked(
        &["update-index", "--add", "--cacheinfo", &entry],
        None,
        None,
    )
    .await?;
    let tree = ws.run_checked(&["write-tree"], None, None).await?;
    let who = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    ws.commit_tree(tree.trim(), &[parent], path, &who, Time::UNIX_EPOCH)
        .await
}

/// `main` with one more file if named, and a head that adds these.
pub(super) async fn change(dir: &str, main: Option<&str>, files: &[&str]) -> Result<Rig> {
    change_with(TESTS, dir, main, files).await
}

async fn change_with(tests: &str, dir: &str, main: Option<&str>, files: &[&str]) -> Result<Rig> {
    let mut r = Rig::new().await?;
    let ws = r.primary.clone();
    let base = [("a", "1\n"), ("tests.toml", tests)];
    let mut base = unit_commit(&ws, &[], dir, &base).await?;
    if let Some(path) = main {
        base = with_file(&ws, &base, path).await?;
    }
    let mut head = base.clone();
    for path in files {
        head = with_file(&ws, &head, path).await?;
    }
    for (name, to) in [(MAIN, &base), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    r.staged = r.remote.stage(34, &base, &head, Time::UNIX_EPOCH).await?;
    Ok(r)
}

async fn asked(rig: Rig, units: &str) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    played(rig, units, Work::Pass).await
}

async fn played(
    rig: Rig,
    units: &str,
    work: Work,
) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    let (fleet, hub) = set_up(rig, units, work).await?;
    let (lander, running) = begin(&fleet).await?;
    Ok((fleet, hub, lander, running))
}

pub(super) async fn set_up(rig: Rig, units: &str, work: Work) -> Result<(Fleet, MemoryHub)> {
    let clock = ScriptedClock::at_epoch();
    let hub = memory(clock.clone());
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    Ok((Fleet::of(connect, clock, work, rig, units).await?, hub))
}

/// The change is ready to land, and its landing is asked for.
pub(super) async fn begin(fleet: &Fleet) -> Result<(Arc<Lander>, Running)> {
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    Ok((lander, running))
}

#[tokio::test]
async fn a_repository_without_units_lands_through_the_gate_of_its_root() -> Result<()> {
    let rig = change("", None, &["src/b", "kit/c"]).await?;
    let (fleet, hub, lander, running) = asked(rig, ONLY).await?;
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    assert!(stated(&hub, REFUSED).is_empty());
    let event = &stated(&hub, LANDED)[0];
    assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
    assert_eq!(event.body["units"], json!([]));
    let gates = fleet.gates.lock().unwrap().clone();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].body["unit"], "repository");
    assert_eq!(gates[0].body["full"], false);
    let ready = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(ready.body["outcome"], "ready");
    assert_eq!(ready.body["units"][0]["unit"], "repository");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn batch_zero_holds_a_repository_gate_until_reenabled() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
    fleet.figures("batch=0")?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || !stated(hub, STATUS).is_empty()
    })
    .await;
    let status = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(
        row(&status, 5),
        (
            "missing",
            "no build yet: new repository gates are held (figures.batch is 0)"
        )
    );
    assert!(stated(&hub, GATE).is_empty());
    assert!(stated(&hub, REFUSED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);

    fleet.figures("batch=1")?;
    // Joining the same ask wakes the lander. The original ask keeps its place.
    let reply = fleet
        .ask("coordinator", fleet.landing().id("join-34"))
        .await?;
    assert_eq!(reply.state, Said::Accepted);
    assert_eq!(
        reply.value,
        Some(json!({"request":"land-34","place":1,"of":1}))
    );
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    assert!(landed(&hub));
    let ready = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(ready.body["outcome"], "ready");
    assert_eq!(ready.body["request"], "land-34");
    assert_eq!(stated(&hub, GATE).len(), 1);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn batch_zero_allows_gates_in_a_repository_with_named_units() -> Result<()> {
    let rig = change("", Some("units/demo/unit.toml"), &["docs/a"]).await?;
    let units = format!("{DEMO}{ONLY}paths=['docs/']\n");
    let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
    fleet.figures("batch=0")?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub)
            || ended(hub)
            || stated(hub, STATUS)
                .iter()
                .any(|m| row(m, 5).1.contains("figures.batch"))
    })
    .await;
    assert!(landed(&hub));
    assert_eq!(fleet.gates.lock().unwrap()[0].body["unit"], "repository");
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_path_that_no_row_covers_ends_the_ask_without_a_gate() -> Result<()> {
    let some = format!("{DEMO}{ONLY}paths=['docs/']\n");
    for (files, said) in [
        (&["crates/gh/a"][..], "no gate covers crates/gh/a"),
        (&["docs/a", "units/demo/b"], "the change crosses units"),
    ] {
        let rig = change("demo", None, files).await?;
        let (fleet, hub, lander, running) = asked(rig, &some).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        let refused = stated(&hub, REFUSED);
        let line = refused[0].body["line"].as_str().unwrap();
        assert!(line.contains(said), "{line}");
        assert!(fleet.gates.lock().unwrap().is_empty());
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        running.stop().await?;
    }
    Ok(())
}

/// The ask waits, and lands once the owner has set the row.
#[tokio::test]
async fn settings_that_do_not_fit_the_repository_hold_the_ask_until_they_do() -> Result<()> {
    let unit = "units/demo/unit.toml";
    let old = "github.gate.demo.units has only the row repository, and units/demo/unit.toml exists";
    for (main, files, units, said) in [
        (Some(unit), &["units/demo/b"][..], ONLY, old),
        // The change brings the first unit.
        (None, &[unit], ONLY, old),
        (
            Some(unit),
            &["units/demo/b"],
            "",
            "set github.gate.demo.units.",
        ),
    ] {
        let rig = change("demo", main, files).await?;
        let (fleet, hub, lander, running) = asked(rig, units).await?;
        until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
        let status = stated(&hub, STATUS).pop().unwrap();
        let (state, why) = row(&status, 1);
        assert!(state == "fails" && why.contains(said), "{state}: {why}");
        assert!(stated(&hub, REFUSED).is_empty() && fleet.gates.lock().unwrap().is_empty());
        Fleet::rows(fleet.dir.path(), DEMO)?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert_eq!(stated(&hub, LANDED)[0].body["units"][0]["unit"], "demo");
        running.stop().await?;
    }
    Ok(())
}

/// Each check of an attempt reads the settings again. Under other rows the
/// same paths can need another gate.
#[tokio::test]
async fn rows_that_changed_since_the_gate_was_chosen_stop_the_push() -> Result<()> {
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
    let row = json!({"verdicts":["linux-x86_64"]});
    for (rows, lands) in [
        (json!({"demo":row,"repository":row}), false),
        (json!({"demo":row}), true),
    ] {
        let mut gate = peers.gate();
        gate.rows = Some(&rows);
        let (staged, mark) = (r.staged.clone(), r.mark.clone());
        let sent = journal
            .attempt(&r.remote, staged, mark, &gate, async || Ok(9))
            .await;
        let main = r.primary.resolve_commit(MAIN).await?;
        if lands {
            sent?;
            assert_eq!(main, r.staged.merge);
        } else {
            let e = sent.unwrap_err().to_string();
            assert!(e.contains("landing settings changed"), "{e}");
            assert_eq!(main, r.staged.main);
        }
    }
    Ok(())
}

const RELEASE: &str = "repo = \"demo\"\n[release]\npaths=['docs/releases']\nsteps=['full']\n\
                       [[step]]\nname='unit'\n[[step]]\nname='full'\n";

/// The lander compares the merge itself (hgl-ai#3594): the gate of a release
/// cut that left out a release step moves nothing.
#[tokio::test]
async fn a_release_cut_lands_only_with_its_release_steps() -> Result<()> {
    let (cut, other) = ("docs/releases/1.md", "docs/a.md");
    let left_out = Work::Planned(RELEASE, &[("unit", false), ("full", true)]);
    let whole = Work::Planned(RELEASE, &[("unit", false), ("full", false)]);
    for (path, work, lands) in [
        (cut, left_out, false),
        (cut, whole, true),
        (other, left_out, true),
    ] {
        let rig = change_with(RELEASE, "", None, &[path]).await?;
        let (fleet, hub, lander, running) = played(rig, ONLY, work).await?;
        let unproved = |hub: &MemoryHub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| row(&m, 5).1.contains("does not prove this gate"))
        };
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || unproved(hub)
        })
        .await;
        let main = fleet.on(MAIN).await?;
        assert_eq!(landed(&hub), lands, "{path}");
        if !lands {
            // The owner is told which rule refused the pass (#3551).
            let last = stated(&hub, STATUS).pop().unwrap();
            let (_, why) = row(&last, 5);
            assert!(why.contains("[release] steps did not pass"), "{why}");
        }
        assert_eq!(main != fleet.rig.staged.main, lands, "{path}");
        assert_eq!(fleet.gates.lock().unwrap().len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// Without its own comparison the lander counts no pass, so it asks for none.
#[tokio::test]
async fn a_change_that_cannot_be_compared_gets_no_gate() -> Result<()> {
    let bad = "repo = \"demo\"\n[release]\npaths=['docs/**']\nsteps=['full']\n";
    let rig = change_with(bad, "", None, &["src/b"]).await?;
    let mut staged = rig.staged.clone();
    let e = Change::read(&rig.remote.ws, &staged).await.unwrap_err();
    assert!(e.to_string().contains("[release]"), "{e}");
    let (fleet, hub, lander, running) = asked(rig, ONLY).await?;
    until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
    let status = stated(&hub, STATUS).pop().unwrap();
    let (_, why) = row(&status, 5);
    assert!(why.contains("[release] of tests.toml"), "{why}");
    assert!(fleet.gates.lock().unwrap().is_empty());
    assert_eq!(fleet.on(MAIN).await?, staged.main);
    running.stop().await?;

    let rig = change_with(RELEASE, "", None, &["src/b"]).await?;
    staged = rig.staged.clone();
    Change::read(&rig.remote.ws, &staged).await?;
    staged.main = "e".repeat(40);
    let e = Change::read(&rig.remote.ws, &staged).await.unwrap_err();
    assert!(e.to_string().contains("cannot be compared"), "{e}");
    Ok(())
}
