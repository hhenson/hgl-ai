//! A repository that another lander lands (hgl-ai#3111): each merge is recorded
//! once with the mark `followed`, and nothing on the forge moves.
use super::repository::with_text;
use super::*;

const FOLLOW: &str = "doc.lander.follow.demo";
pub(super) const MANIFEST: &str = "name='demo'\nplatforms=['linux-x86_64','linux-arm64']\n";

pub(super) fn settings(fleet: &Fleet, line: &str) -> Result<()> {
    let text = format!("[landing]\noverriders=['operator']\n[github.gate.demo]\n{line}\n");
    Ok(std::fs::write(fleet.dir.path().join("landing.toml"), text)?)
}

/// Another lander's merge commit of this head, which `main` takes.
pub(super) async fn merged(fleet: &Fleet, main: &str, head: &str) -> Result<String> {
    let ws = &fleet.rig.primary;
    let who = CommitIdentity {
        name: "other".into(),
        email: "other@example.invalid".into(),
    };
    let tree = ws.tree_of(head).await?;
    let merge = ws
        .commit_tree(&tree, &[main, head], "merge", &who, Time::UNIX_EPOCH)
        .await?;
    moved(fleet, &merge).await?;
    Ok(merge)
}

pub(super) async fn moved(fleet: &Fleet, main: &str) -> Result<()> {
    let args = ["update-ref", MAIN, main];
    fleet.rig.primary.run_checked(&args, None, None).await?;
    Ok(())
}

/// Forge tells of a merge.
pub(super) async fn told(fleet: &Fleet, id: &str, pr: u64, head: &str, merge: &str) -> Result<()> {
    let body = json!({
        "kind": "pull-request-merged",
        "merge": {"merge_commit": merge, "resulting_main": merge}
    });
    let event = Draft::new("evt.forge.pr", body).id(id).about(About {
        repo: Some("demo".into()),
        pr: Some(pr),
        head: Some(head.into()),
        ..Default::default()
    });
    fleet.hub("forge").publish(event).await?;
    Ok(())
}

/// Of each recorded landing, its pull request.
pub(super) fn recorded(hub: &MemoryHub) -> Vec<u64> {
    let landed = stated(hub, LANDED);
    let pr = |m: &Message| m.env.about.as_ref().unwrap().pr.unwrap();
    landed.iter().map(pr).collect()
}

fn wrote(hub: &MemoryHub, name: &str) -> bool {
    hub.writes().iter().any(|w| w.name == name)
}

/// The place after a merge is saved.
fn placed(hub: &MemoryHub) -> bool {
    let mut writes = hub.writes().into_iter();
    writes.any(|w| w.name == FOLLOW && w.value["mains"][0].is_string())
}

/// No mark, no staged merge and no `main` on either host by this lander.
pub(super) async fn unmoved(fleet: &Fleet, main: &str) -> Result<()> {
    let r = &fleet.rig;
    assert_eq!(fleet.on(MAIN).await?, main);
    assert_eq!(fleet.on(MARK).await?, r.mark);
    assert_eq!(r.remote.ws.remote_ref(&r.remote.mirror, MAIN).await?, None);
    assert!(attempts(&r.primary).is_empty());
    assert!(fleet.gates.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_merge_on_a_followed_repository_is_recorded_once() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true\nverdicts=['linux']")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let mut head = fleet.rig.staged.head.clone();
    for (path, text) in [
        ("units/demo/unit.toml", MANIFEST),
        // It has no manifest, so there is nothing to build.
        ("units/gone/a", "1\n"),
        ("docs/a", "1\n"),
    ] {
        head = with_text(ws, &head, path, text).await?;
    }
    let first = merged(&fleet, &base, &head).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, placed).await;
    let event = stated(&hub, LANDED).remove(0);
    assert_eq!(
        event.body,
        json!({
            "merge": {"merge_commit": first, "resulting_main": first, "previous_main": base},
            // Of its manifest, what the repository's `verdicts` name.
            "units": [{"unit": "demo", "platforms": ["linux-x86_64"]}],
            "mark": "followed"
        })
    );
    let about = event.env.about.as_ref().unwrap();
    assert_eq!((about.pr, about.head.as_deref()), (Some(34), Some(&*head)));
    running.stop().await?;
    drop(lander);

    // Forge tells of it again, and then of a rebase: two commits, and the last
    // one alone does not touch the unit.
    told(&fleet, "pr-34-again", 34, &head, &first).await?;
    let unit = with_text(ws, &first, "units/demo/c", "3\n").await?;
    let second = with_text(ws, &unit, "docs/b", "3\n").await?;
    moved(&fleet, &second).await?;
    told(&fleet, "pr-35", 35, &"e".repeat(40), &second).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
    assert_eq!(recorded(&hub), [34, 35]);
    let body = stated(&hub, LANDED).pop().unwrap().body;
    assert_eq!(body["units"][0]["unit"], "demo");
    // What `main` was before is not known.
    assert!(body["merge"].get("previous_main").is_none());
    unmoved(&fleet, &second).await?;
    running.stop().await?;
    Ok(())
}

/// A child of this commit with these files, whatever their bytes.
async fn with_bytes(ws: &GitWorkspace, parent: &str, files: &[(&[u8], &[u8])]) -> Result<String> {
    let mut rows = Vec::new();
    for (path, text) in files {
        let args = ["hash-object", "-w", "--stdin"];
        let blob = ws.run_checked(&args, None, Some(text)).await?;
        rows.extend_from_slice(format!("100644 {}\t", blob.trim()).as_bytes());
        rows.extend_from_slice(path);
        rows.push(0);
    }
    ws.run_checked(&["read-tree", parent], None, None).await?;
    let args = ["update-index", "-z", "--index-info"];
    ws.run_checked(&args, None, Some(&rows)).await?;
    let tree = ws.run_checked(&["write-tree"], None, None).await?;
    let who = CommitIdentity {
        name: "other".into(),
        email: "other@example.invalid".into(),
    };
    ws.commit_tree(tree.trim(), &[parent], "bytes", &who, Time::UNIX_EPOCH)
        .await
}

/// A rebase of two commits, whose event comes after that of the next merge.
#[tokio::test]
async fn a_merge_told_of_late_names_all_its_units() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
    let first = merged(&fleet, &base, &head).await?;
    let unit = with_text(ws, &first, "units/demo/c", "3\n").await?;
    let rebased = with_text(ws, &unit, "docs/b", "3\n").await?;
    let next = with_text(ws, &rebased, "docs/c", "4\n").await?;
    let last = merged(&fleet, &rebased, &next).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    told(&fleet, "pr-36", 36, &next, &last).await?;
    told(&fleet, "pr-35", 35, &"e".repeat(40), &rebased).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 2).await;
    assert_eq!(recorded(&hub), [34, 36, 35]);
    let landed = stated(&hub, LANDED);
    assert_eq!(landed[1].body["units"], json!([]));
    assert_eq!(landed[2].body["units"][0]["unit"], "demo");
    running.stop().await?;
    Ok(())
}

/// Two merges of one unit, and Forge tells of the later one first. Deploy takes the last
/// landing stated of a unit, and the coordinator the last one for the present `main`.
#[tokio::test]
async fn a_merge_told_of_late_brings_back_no_older_main_or_unit() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
    // This one is in the first merge alone.
    let other = MANIFEST.replace("demo", "other");
    let head = with_text(ws, &head, "units/other/unit.toml", &other).await?;
    let first = merged(&fleet, &base, &head).await?;
    let next = with_text(ws, &first, "units/demo/c", "3\n").await?;
    let second = merged(&fleet, &first, &next).await?;
    told(&fleet, "pr-35", 35, &next, &second).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
    assert_eq!(recorded(&hub), [35, 34]);
    let landed = stated(&hub, LANDED);
    for (event, (merge, unit)) in landed.iter().zip([(&second, "demo"), (&first, "other")]) {
        assert_eq!(event.body["merge"]["merge_commit"], *merge);
        assert_eq!(event.body["merge"]["resulting_main"], second);
        let units = event.body["units"].as_array().unwrap();
        assert_eq!(units.len(), 1, "{units:?}");
        assert_eq!(units[0]["unit"], unit);
    }
    running.stop().await?;
    Ok(())
}

/// hgl-ai#4683: a fast-forward of two commits changes the unit of the merge before it and
/// puts it back. `main` is there already when the first one is recorded.
#[tokio::test]
async fn a_unit_that_a_later_fast_forward_put_back_is_named_once() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
    let head = with_text(ws, &head, "units/demo/c", "1\n").await?;
    let first = merged(&fleet, &base, &head).await?;
    let changed = with_text(ws, &first, "units/demo/c", "2\n").await?;
    let back: [(&[u8], &[u8]); 2] = [(b"units/demo/c", b"1\n"), (b"docs/b", b"3\n")];
    let last = with_bytes(ws, &changed, &back).await?;
    moved(&fleet, &last).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    told(&fleet, "pr-35", 35, &last, &last).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
    assert_eq!(recorded(&hub), [34, 35]);
    let landed = stated(&hub, LANDED);
    for event in &landed {
        assert_eq!(event.body["merge"]["resulting_main"], last);
    }
    // The builder's version of the unit is the last commit, which the second one brought.
    assert_eq!(landed[0].body["units"], json!([]));
    let units = landed[1].body["units"].as_array().unwrap();
    assert_eq!(units.len(), 1, "{units:?}");
    assert_eq!(units[0]["unit"], "demo");
    running.stop().await?;
    Ok(())
}

/// hgl-ai#4683: Forge tells of the fast-forward that put the unit back only after the next
/// one, whose units are all since the first merge. `main` has moved on by then. The place
/// after the next one is saved, or it is lost and the event is out.
#[tokio::test]
async fn a_version_that_a_later_merge_named_is_not_named_again() -> Result<()> {
    for lost in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        settings(&fleet, "followed=true")?;
        let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
        let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
        let head = with_text(ws, &head, "units/demo/c", "1\n").await?;
        let first = merged(&fleet, &base, &head).await?;
        let changed = with_text(ws, &first, "units/demo/c", "2\n").await?;
        let back = with_text(ws, &changed, "units/demo/c", "1\n").await?;
        let next = with_text(ws, &back, "docs/c", "3\n").await?;
        moved(&fleet, &next).await?;
        told(&fleet, "pr-34", 34, &head, &first).await?;
        told(&fleet, "pr-36", 36, &next, &next).await?;
        if lost {
            // The two before it are the new document and the place after 34.
            hub.cut(FOLLOW, 2);
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        let saved = |hub: &MemoryHub| {
            let mut writes = hub.writes().into_iter();
            writes.any(|w| w.name == FOLLOW && w.value["mains"][1] == next)
        };
        retried(&fleet, &lander, &hub, &idle, saved).await;
        running.stop().await?;
        drop(lander);

        let last = with_text(ws, &next, "docs/d", "4\n").await?;
        moved(&fleet, &last).await?;
        told(&fleet, "pr-35", 35, &back, &back).await?;
        told(&fleet, "pr-37", 37, &last, &last).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| recorded(hub).len() > 3).await;
        assert_eq!(recorded(&hub), [34, 36, 35, 37]);
        let landed = stated(&hub, LANDED);
        for (event, named) in landed.iter().zip([0, 1, 0, 0]) {
            let units = event.body["units"].as_array().unwrap();
            assert_eq!(units.len(), named, "{lost} {:?}", event.env.about);
        }
        assert_eq!(landed[1].body["units"][0]["unit"], "demo");
        running.stop().await?;
    }
    Ok(())
}

/// The builder makes no version of a unit of a lock that changed with the kit, whatever
/// else is in the commit, so no landing names the unit for it.
#[tokio::test]
async fn a_lock_that_changed_with_the_kit_in_a_fast_forward_names_no_unit() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let old: [(&[u8], &[u8]); 3] = [
        (b"units/demo/unit.toml", MANIFEST.as_bytes()),
        (b"units/demo/Cargo.lock", b"1\n"),
        (b"kit/Cargo.lock", b"1\n"),
    ];
    let head = with_bytes(ws, &base, &old).await?;
    let first = merged(&fleet, &base, &head).await?;
    let mixed: [(&[u8], &[u8]); 3] = [
        (b"units/demo/Cargo.lock", b"2\n"),
        (b"kit/Cargo.lock", b"2\n"),
        (b"docs/b", b"2\n"),
    ];
    let mixed = with_bytes(ws, &first, &mixed).await?;
    let last = with_bytes(ws, &mixed, &old[1..]).await?;
    moved(&fleet, &last).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    told(&fleet, "pr-35", 35, &last, &last).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
    let landed = stated(&hub, LANDED);
    // Neither commit of the second one is a later version.
    assert_eq!(landed[0].body["units"][0]["unit"], "demo");
    assert_eq!(landed[1].body["units"], json!([]));
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn what_cannot_be_read_in_a_merge_holds_up_no_other() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(&fleet, "followed=true")?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let files: [(&[u8], &[u8]); 5] = [
        (b"units/demo/unit.toml", MANIFEST.as_bytes()),
        (b"units/demo/\xff", b"1\n"),
        (b"docs/\xff", b"1\n"),
        (b"units/bytes/unit.toml", b"name='\xff'\n"),
        (b"units/tree/unit.toml/a", b"1\n"),
    ];
    let head = with_bytes(ws, &base, &files).await?;
    let first = merged(&fleet, &base, &head).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    // Recorded after the next merge, it would leave the unit to that one.
    until(&lander, &hub, |hub| !recorded(hub).is_empty()).await;
    // Here the name that is not UTF-8 alone shows the unit.
    let head = with_bytes(ws, &first, &[(b"units/demo/\xfe", b"2\n")]).await?;
    let second = merged(&fleet, &first, &head).await?;
    told(&fleet, "pr-35", 35, &head, &second).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
    for event in stated(&hub, LANDED) {
        let units = event.body["units"].as_array().unwrap();
        assert_eq!(units.len(), 1, "{units:?}");
        assert_eq!(units[0]["unit"], "demo");
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_and_an_override_for_a_followed_repository_move_nothing() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    settings(
        &fleet,
        "followed=true\ntier3_paths=[]\n[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']",
    )?;
    // All that a landing needs is there.
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    for who in ["coordinator", "owner", "operator"] {
        let ask = fleet.landing().id(format!("land-{who}"));
        let reply = fleet.ask(who, ask).await?;
        assert_eq!(reply.state, Said::Refused);
        assert!(reply.reason.unwrap().contains("another lander"));
        // It is no fault of the lander, so nobody is to ask again.
        assert_eq!(reply.value, None);
    }
    let head = &fleet.rig.staged.head;
    let item = json!({"repo":"demo","pr":34,"head":head});
    let mut drop = item.clone();
    (drop["at"], drop["id"]) = (json!(1), json!("land-owner"));
    let mut aside = drop.clone();
    for name in ["attempt", "was", "receiver"] {
        aside[name] = json!("n-1");
    }
    let renewal = json!({"repo":"demo","at":1,"receiver":"n-1"});
    for (way, item, v) in [
        ("merge", item, 1),
        ("drop", drop, 1),
        ("set-aside", aside, 2),
        ("queue-renew", renewal, 3),
    ] {
        let body = json!({"way":way,"item":item,"reason":"stuck"});
        let request = Draft::new("req.lander.override", body);
        let request = request.id(format!("{way}-1")).v(v);
        let reply = fleet.ask("operator", request).await?;
        assert_eq!(reply.state, Said::Refused, "{way}");
    }
    until(&lander, &hub, |hub| wrote(hub, FOLLOW)).await;
    assert!(!wrote(&hub, KEY) && !wrote(&hub, QUEUE));
    for kind in [STATUS, REFUSED, LANDED] {
        assert!(stated(&hub, kind).is_empty(), "{kind}");
    }
    unmoved(&fleet, &fleet.rig.staged.main).await?;
    running.stop().await?;
    Ok(())
}

/// The event is out and its place is not saved, or the event itself fails.
#[tokio::test]
async fn a_write_that_fails_records_the_merge_once() -> Result<()> {
    for (point, after) in [(FOLLOW, 0), (FOLLOW, 1), (LANDED, 0)] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        settings(&fleet, "followed=true")?;
        let s = fleet.rig.staged.clone();
        let merge = merged(&fleet, &s.main, &s.head).await?;
        told(&fleet, "pr-34", 34, &s.head, &merge).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        hub.cut(point, after);
        retried(&fleet, &lander, &hub, &idle, placed).await;
        assert_eq!(recorded(&hub), [34], "{point} {after}");
        running.stop().await?;
    }
    Ok(())
}

/// The owner sets the line while an ask is open, and takes it out again.
#[tokio::test]
async fn a_repository_that_was_served_is_followed_from_then_on() -> Result<()> {
    const ROWS: &str = "tier3_paths=[]\n[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']";
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| !stated(hub, GATE).is_empty()).await;
    let mark = fleet.on(MARK).await?;

    // This one came while the repository was served.
    let s = fleet.rig.staged.clone();
    told(&fleet, "pr-36", 36, &"e".repeat(40), &"d".repeat(40)).await?;
    settings(&fleet, &format!("followed=true\n{ROWS}"))?;
    until(&lander, &hub, |hub| wrote(hub, FOLLOW)).await;
    let merge = merged(&fleet, &s.main, &s.head).await?;
    told(&fleet, "pr-34", 34, &s.head, &merge).await?;
    until(&lander, &hub, placed).await;
    assert_eq!(recorded(&hub), [34]);
    assert_eq!(fleet.on(MARK).await?, mark);
    assert_eq!(fleet.on(MAIN).await?, merge);
    // The ask is neither judged nor lost.
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    assert!(stated(&hub, REFUSED).is_empty());

    settings(&fleet, ROWS)?;
    until(&lander, &hub, ended).await;
    assert!(fleet.hub("lander").doc_get(FOLLOW).await?.is_none());
    assert_eq!(recorded(&hub), [34]);
    running.stop().await?;
    Ok(())
}

/// The line is set after the round began: each check of an attempt reads it.
#[tokio::test]
async fn a_line_that_is_set_during_an_attempt_stops_the_push() -> Result<()> {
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
    let text = std::fs::read_to_string(file)?;
    let line = "[github.gate.demo]\n";
    std::fs::write(file, text.replace(line, &format!("{line}followed=true\n")))?;
    let (staged, mark) = (r.staged.clone(), r.mark.clone());
    let sent = journal
        .attempt(&r.remote, staged, mark, &peers.gate(), async || Ok(9))
        .await;
    let e = sent.unwrap_err().to_string();
    assert!(e.contains("another lander"), "{e}");
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    Ok(())
}
