//! The gate of the kit and of the contracts (hgl-ai#2695): each target on each
//! platform, from real Git and the owner's rows, against played peers.
use super::follow::{moved, recorded, told};
use super::renew::{ask_35, second_change};
use super::repository::{begin, set_up, with_text};
use super::*;
use std::collections::BTreeSet;

const LINUX: &str = "['linux-x86_64']";
const BOTH: &str = "['linux-x86_64','macos-arm64']";
const ROWS: [(&str, &str); 5] = [
    ("builder", BOTH),
    ("contracts", BOTH),
    ("demo", LINUX),
    ("kit", BOTH),
    ("next", BOTH),
];
/// Of a change of the kit: itself and every unit.
const PROOFS: [(&str, &str); 7] = [
    ("builder", "linux"),
    ("builder", "macos"),
    ("demo", "linux"),
    ("kit", "linux"),
    ("kit", "macos"),
    ("next", "linux"),
    ("next", "macos"),
];

pub(super) fn rows(without: &str) -> String {
    ROWS.iter()
        .filter(|(target, _)| *target != without)
        .map(|(target, on)| format!("[github.gate.demo.units.{target}]\nverdicts={on}\n"))
        .collect()
}

/// The same rows, with this one for Linux alone.
fn short(target: &str) -> String {
    let row = |on: &str| format!("units.{target}]\nverdicts={on}\n");
    rows("").replace(&row(BOTH), &row(LINUX))
}

/// The repository's own platforms, in v2's names.
const DEFAULT: &str = "verdicts=['linux','mac']\n";

/// A main with three units, the kit, the contracts and the plans of both, and a
/// head that writes these files.
pub(super) async fn rig(files: &[&str]) -> Result<Rig> {
    let files: Vec<_> = files.iter().map(|path| (*path, "2\n")).collect();
    rig_with(&[], &files).await
}

/// The same main with these files too, and a head that writes these.
pub(super) async fn rig_with(more: &[(&str, &str)], files: &[(&str, &str)]) -> Result<Rig> {
    let mut r = Rig::new().await?;
    let ws = r.primary.clone();
    let mut base = unit_commit(&ws, &[], "", &[("a", "1\n")]).await?;
    let mut there: Vec<(String, String)> = Vec::new();
    for (unit, on) in [("builder", BOTH), ("demo", LINUX), ("next", BOTH)] {
        let manifest = format!("name='{unit}'\nplatforms={on}\n");
        for (file, text) in [
            ("unit.toml", manifest.as_str()),
            ("recipe.toml", TESTS),
            ("tests.toml", TESTS),
            ("Cargo.lock", "1\n"),
        ] {
            there.push((format!("units/{unit}/{file}"), text.into()));
        }
    }
    for area in ["kit", "contracts"] {
        let plan = format!("units/builder/plans/demo/{area}/tests.toml");
        there.push((plan, TESTS.into()));
    }
    for path in ["kit/Cargo.toml", "kit/Cargo.lock", "contracts/a.json"] {
        there.push((path.into(), "1\n".into()));
    }
    there.extend(
        more.iter()
            .map(|(path, text)| (path.to_string(), text.to_string())),
    );
    for (path, text) in &there {
        base = with_text(&ws, &base, path, text).await?;
    }
    let mut head = base.clone();
    for (path, text) in files {
        head = with_text(&ws, &head, path, text).await?;
    }
    for (name, to) in [(MAIN, &base), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    r.staged = r.remote.stage(34, &base, &head, Time::UNIX_EPOCH).await?;
    Ok(r)
}

/// Install the played `checks` and name it in the host's settings.
pub(super) fn install_checks(fleet: &Fleet) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let program = fleet.dir.path().join("checks");
    std::fs::write(&program, include_str!("checks.sh"))?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
    let host = fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&host)?;
    Ok(std::fs::write(
        &host,
        format!("{text}checks='{}'\n", program.display()),
    )?)
}

pub(super) fn asked(fleet: &Fleet) -> Vec<(String, String)> {
    let gates = fleet.gates.lock().unwrap();
    let text = |m: &Message, key: &str| m.body[key].as_str().unwrap().to_owned();
    let mut asked: Vec<_> = gates
        .iter()
        .map(|m| (text(m, "unit"), text(m, "platform")))
        .collect();
    asked.sort();
    asked
}

fn proofs() -> Vec<(String, String)> {
    PROOFS.map(|(unit, os)| (unit.into(), os.into())).into()
}

/// Whether a status says this on that line.
pub(super) fn says(hub: &MemoryHub, item: usize, what: &str) -> bool {
    stated(hub, STATUS)
        .iter()
        .any(|m| row(m, item).1.contains(what))
}

#[tokio::test]
async fn a_change_of_the_kit_lands_on_every_proof_and_rolls_nothing() -> Result<()> {
    for files in [
        &["kit/src/lib.rs"][..],
        // Its dependencies, with the locks of the units that have them.
        &["kit/Cargo.toml", "kit/Cargo.lock", "units/next/Cargo.lock"],
    ] {
        let (fleet, hub) = set_up(rig(files).await?, &rows(""), Work::Pass).await?;
        install_checks(&fleet)?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert!(stated(&hub, REFUSED).is_empty(), "{files:?}");
        let event = &stated(&hub, LANDED)[0];
        assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
        assert_eq!(event.body["units"], json!([]));
        assert_eq!(asked(&fleet), proofs());
        for gate in fleet.gates.lock().unwrap().iter() {
            assert_eq!(gate.body["full"], true);
            assert_eq!(gate.body["base"], json!(fleet.rig.staged.main));
        }
        // The status names what is to be proved, the record what proved it.
        let ready = stated(&hub, STATUS).pop().unwrap();
        let named = ready.body["units"].as_array().unwrap().iter();
        let named: Vec<_> = named.map(|u| u["unit"].as_str().unwrap()).collect();
        assert_eq!(named, ["kit", "builder", "demo", "next"]);
        let saved = fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(saved["attempt"]["unit"]["unit"], "kit");
        let kept = saved["attempt"]["proofs"].as_array().unwrap();
        assert_eq!(kept.len(), PROOFS.len());
        let builds: BTreeSet<_> = kept.iter().map(|p| p["build"].as_u64()).collect();
        assert_eq!(builds.len(), PROOFS.len());
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_spare_row_requests_the_same_kit_proofs() -> Result<()> {
    let spare = rows("") + "[github.gate.demo.units.future]\nverdicts=['linux-x86_64']\n";
    for units in [rows(""), spare] {
        let rig = rig(&["kit/src/lib.rs"]).await?;
        let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
        install_checks(&fleet)?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert!(landed(&hub) && !ended(&hub));
        assert_eq!(asked(&fleet), proofs());
        running.stop().await?;
    }
    Ok(())
}

/// One Mac result is withheld. Then `main` moves, which leaves none.
#[tokio::test]
async fn one_missing_proof_of_the_kit_holds_main() -> Result<()> {
    let rig = rig(&["kit/src/lib.rs"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Without("next", "macos")).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || says(hub, 5, "1 of 7 proofs missing: next macos-arm64")
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub));
    assert_eq!(asked(&fleet), proofs());
    let main = &fleet.rig.staged.main;
    assert_eq!(fleet.on(MAIN).await?, *main);
    let ws = &fleet.rig.primary;
    let moved = with_text(ws, main, "docs/a", "1\n").await?;
    ws.run_checked(&["update-ref", MAIN, &moved], None, None)
        .await?;
    // The loops start again, as after a restart.
    // No proof of the earlier main counts on this one.
    let none_left = |hub: &MemoryHub| {
        stated(hub, STATUS).iter().any(|m| {
            m.body["main"] == json!(moved) && row(m, 5).1.contains("7 of 7 proofs missing")
        })
    };
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || none_left(hub)
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub));
    assert_eq!(fleet.on(MAIN).await?, moved);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_pass_of_another_test_recipe_proves_no_target_of_the_kit() -> Result<()> {
    let rig = rig(&["kit/src/lib.rs"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Swapped("demo")).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || says(hub, 5, "1 of 7 proofs missing: demo")
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub));
    assert!(says(&hub, 5, "does not prove this gate"));
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// A failed proof of any target ends the ask.
#[tokio::test]
async fn a_failed_target_of_the_kit_ends_the_ask() -> Result<()> {
    let rig = rig(&["kit/src/lib.rs"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::TestsFail).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    let refused = stated(&hub, REFUSED);
    assert_eq!(refused[0].body["failure"], "build_failed");
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// Each holds the ask, without a gate, until the host or the owner puts it right.
#[tokio::test]
async fn an_unproved_inventory_asks_for_no_gate() -> Result<()> {
    let other = Some("{\"areas\":[\"contracts\"],\"findings\":[]}");
    for (units, installed, answer, said) in [
        (rows("next"), true, None, "no row for next"),
        (short("kit"), true, None, "row kit lacks macos-arm64"),
        (
            DEFAULT.to_owned() + &short("next"),
            true,
            None,
            "row next lacks macos-arm64",
        ),
        (rows(""), false, None, "needs the installed checks"),
        (rows(""), true, other, "see a change of contracts"),
        (rows(""), true, Some("no JSON"), "could not judge"),
    ] {
        let rig = rig(&["kit/src/lib.rs"]).await?;
        let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
        if installed {
            install_checks(&fleet)?;
        }
        let answered = fleet.dir.path().join("checks-answer");
        if let Some(answer) = answer {
            std::fs::write(&answered, answer)?;
        }
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
        let status = stated(&hub, STATUS).pop().unwrap();
        let (state, why) = row(&status, 1);
        assert!(state != "holds" && why.contains(said), "{state}: {why}");
        assert!(stated(&hub, REFUSED).is_empty() && asked(&fleet).is_empty());
        Fleet::rows(fleet.dir.path(), &rows(""))?;
        if !installed {
            install_checks(&fleet)?;
        }
        if answer.is_some() {
            std::fs::remove_file(&answered)?;
        }
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert_eq!(stated(&hub, LANDED)[0].body["units"], json!([]));
        running.stop().await?;
    }
    Ok(())
}

const LIST: &str = "units/release/release.toml";
const NO_ROWS: &str = "[[release]]\nrepo='demo'\n";
const PACKS: &str = "[[release]]\nrepo='demo'\n[[release.platform]]\n\
    name='linux-x86_64'\ntarget='x86_64-unknown-linux-musl'\nunits=['next']\n";

/// The release unit on main, with this release list.
fn release(list: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
    let manifest = "name='release'\nplatforms=['linux-x86_64']\n";
    let mut files = vec![
        ("units/release/unit.toml", manifest),
        ("units/release/recipe.toml", TESTS),
        ("units/release/tests.toml", TESTS),
    ];
    files.extend(list.map(|text| (LIST, text)));
    files
}

fn rows_with_release() -> String {
    rows("") + "[github.gate.demo.units.release]\nverdicts=['linux-x86_64']\n"
}

/// The list of the staged merge decides, not the one on main.
#[tokio::test]
async fn the_release_unit_lands_while_its_list_packs_no_unit() -> Result<()> {
    let code = ("units/release/src/a", "2\n");
    for (main, files) in [
        (NO_ROWS, vec![code]),
        // The change takes the last row away.
        (PACKS, vec![(LIST, NO_ROWS)]),
    ] {
        let rig = rig_with(&release(Some(main)), &files).await?;
        let (fleet, hub) = set_up(rig, &rows_with_release(), Work::Pass).await?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert!(stated(&hub, REFUSED).is_empty(), "{files:?}");
        let units = json!([{"unit":"release","platforms":["linux-x86_64"]}]);
        assert_eq!(stated(&hub, LANDED)[0].body["units"], units);
        assert_eq!(asked(&fleet), [("release".to_owned(), "linux".to_owned())]);
        running.stop().await?;
    }
    let packed = "no packed inputs for the release unit";
    let large = "#".repeat((1 << 20) + 1);
    for (main, files, why) in [
        (Some(PACKS), vec![code], packed),
        (Some(NO_ROWS), vec![(LIST, PACKS)], packed),
        (
            Some(NO_ROWS),
            vec![(LIST, "release=")],
            "release.toml is not a readable release list",
        ),
        (None, vec![code], "release.toml is missing"),
        // Neither is read.
        (
            Some(NO_ROWS),
            vec![(LIST, large.as_str())],
            "release.toml has 1048577 bytes, and the lander reads 1048576 at most",
        ),
        (
            Some(NO_ROWS),
            vec![("units/release/tests.toml", large.as_str())],
            "tests.toml has 1048577 bytes, and the lander reads 1048576 at most",
        ),
    ] {
        let rig = rig_with(&release(main), &files).await?;
        let (fleet, hub) = set_up(rig, &rows_with_release(), Work::Pass).await?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || says(hub, 1, why)
        })
        .await;
        assert!(!landed(&hub) && !ended(&hub), "{why}");
        assert!(asked(&fleet).is_empty(), "{why}");
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn the_kit_has_a_gate_with_a_release_unit_that_packs_nothing() -> Result<()> {
    for (list, lands) in [(NO_ROWS, true), (PACKS, false)] {
        let rig = rig_with(&release(Some(list)), &[("kit/src/lib.rs", "2\n")]).await?;
        let (fleet, hub) = set_up(rig, &rows_with_release(), Work::Pass).await?;
        install_checks(&fleet)?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || says(hub, 1, "no packed inputs for the release unit")
        })
        .await;
        assert!(!ended(&hub));
        assert_eq!(landed(&hub), lands);
        let mut all = proofs();
        all.push(("release".into(), "linux".into()));
        assert_eq!(asked(&fleet), if lands { all } else { Vec::new() });
        running.stop().await?;
    }
    Ok(())
}

/// The change's own manifest drops the platform that the row lacks. The one on
/// main still shows it.
#[tokio::test]
async fn a_unit_cannot_land_on_fewer_platforms_than_main_names() -> Result<()> {
    let mut rig = rig(&["units/next/src/a"]).await?;
    let ws = rig.primary.clone();
    let less = format!("name='next'\nplatforms={LINUX}\n");
    let head = with_text(&ws, &rig.staged.head, "units/next/unit.toml", &less).await?;
    for name in [SOURCE, "refs/pull/34/head"] {
        ws.run_checked(&["update-ref", name, &head], None, None)
            .await?;
    }
    let main = rig.staged.main.clone();
    rig.staged = rig.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    let units = DEFAULT.to_owned() + &short("next");
    let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || says(hub, 1, "row next lacks macos-arm64")
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub) && asked(&fleet).is_empty());
    Fleet::rows(fleet.dir.path(), &(DEFAULT.to_owned() + &rows("")))?;
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    let units = json!([{"unit":"next","platforms":["linux-x86_64","macos-arm64"]}]);
    assert_eq!(stated(&hub, LANDED)[0].body["units"], units);
    running.stop().await?;
    Ok(())
}

/// The change adds the Mac to a unit that main has on Linux alone. Landed by the
/// row for Linux, it would hold the next gate of the kit.
#[tokio::test]
async fn a_unit_cannot_land_without_the_platform_that_it_adds() -> Result<()> {
    let mut rig = rig(&["units/demo/src/a"]).await?;
    let ws = rig.primary.clone();
    let more = format!("name='demo'\nplatforms={BOTH}\n");
    let head = with_text(&ws, &rig.staged.head, "units/demo/unit.toml", &more).await?;
    for name in [SOURCE, "refs/pull/34/head"] {
        ws.run_checked(&["update-ref", name, &head], None, None)
            .await?;
    }
    let main = rig.staged.main.clone();
    rig.staged = rig.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    let (fleet, hub) = set_up(rig, &(DEFAULT.to_owned() + &rows("")), Work::Pass).await?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || says(hub, 1, "row demo lacks macos-arm64")
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub) && asked(&fleet).is_empty());
    let row = |on: &str| format!("units.demo]\nverdicts={on}\n");
    let units = rows("").replace(&row(LINUX), &row(BOTH));
    Fleet::rows(fleet.dir.path(), &(DEFAULT.to_owned() + &units))?;
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    let units = json!([{"unit":"demo","platforms":["linux-x86_64","macos-arm64"]}]);
    assert_eq!(stated(&hub, LANDED)[0].body["units"], units);
    running.stop().await?;
    Ok(())
}

/// The owner's row opens an area. Without it the ask ends, as before.
#[tokio::test]
async fn an_area_without_a_row_has_no_gate() -> Result<()> {
    for (area, file) in [("kit", "kit/src/lib.rs"), ("contracts", "contracts/b.json")] {
        let (fleet, hub) = set_up(rig(&[file]).await?, &rows(area), Work::Pass).await?;
        install_checks(&fleet)?;
        let (lander, running) = begin(&fleet).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        let refused = stated(&hub, REFUSED);
        let line = refused[0].body["line"].as_str().unwrap();
        assert!(line.contains(&format!("no gate yet for {area}/")), "{line}");
        assert!(asked(&fleet).is_empty());
        running.stop().await?;
    }
    Ok(())
}

const STEP: &str = "read-3-7-demo-12";
const STARTED: &str =
    include_str!("../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/started.json");
const ENDED: &str =
    include_str!("../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json");

/// The rules, with these control seats as designers.
pub(super) async fn designers(fleet: &Fleet, names: &[&str]) -> Result<()> {
    let hub = fleet.hub("rules");
    let old = hub.doc_get("doc.rules.rules").await?.unwrap();
    let seat = |name: &&str| {
        json!({"name":name,"role":"designer","account":"codex-b",
            "model":"gpt-6.2-sol"})
    };
    let mut rules = old.value;
    rules["seat"] = names.iter().map(seat).collect();
    hub.doc_update("doc.rules.rules", rules, old.revision)
        .await?;
    Ok(())
}

/// A turn of a seat that writes nothing, with the note that it took in.
fn turn(example: &str, seat: Value, role: &str, note: Value) -> Draft {
    let mut event: Value = serde_json::from_str(example).unwrap();
    let body = &mut event["body"];
    body["id"] = json!(format!("20261219T083000Z-host-a-{role}-demo-12-1-1"));
    body["seat"] = seat;
    body["role"] = json!(role);
    body["can_write"] = json!(false);
    body["notes"] = json!([note]);
    let phase = body["phase"].as_str().unwrap().to_owned();
    Draft::new("evt.bridge.turn", body.take())
        .v(2)
        .id(format!("{role}-{phase}"))
        .about(About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        })
}

pub(super) fn about(fleet: &Fleet) -> About {
    About {
        repo: Some("demo".into()),
        issue: Some(12),
        pr: Some(34),
        head: Some(fleet.rig.staged.head.clone()),
        ..Default::default()
    }
}

/// The coordinator's request for the designer's read, which answers this EVT place.
pub(super) async fn ask_read(fleet: &Fleet, trigger: u64) -> Result<()> {
    let note = json!({"stream":"NOTE","seq":19,"id":format!("note-{STEP}"),
        "time":"20261219T145900Z"});
    let request = json!({"trigger":trigger,"rule":"contract-read","action":"forward","to":"designer",
        "reason":"a contract change","candidates":[],"state":"applied","note":note});
    let request = Draft::new("evt.coordinator.decision", request);
    let request = request.v(2).id(STEP).about(about(fleet));
    fleet.hub("coordinator").publish(request).await?;
    Ok(())
}

/// The designer's turn that takes the request in and passes the change.
pub(super) async fn read(fleet: &Fleet) -> Result<()> {
    let bridge = fleet.hub("bridge.host-a");
    let designer = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    let seat = serde_json::from_value(designer.clone())?;
    let note = json!({"id":format!("note-{STEP}"),"seq":19,"kind":"assign","from":"coordinator"});
    let turn_of_designer = |phase| turn(phase, designer.clone(), "designer", note.clone());
    bridge.publish(turn_of_designer(STARTED)).await?;
    let done = Draft::new("evt.roles.done", json!({"text":"The change is right."}))
        .v(2)
        .id("designer-done")
        .about(About {
            step: Some(STEP.into()),
            ask: Some(format!("note-{STEP}")),
            ..about(fleet)
        })
        .from_parts(seat, "designer");
    bridge.publish(done).await?;
    bridge.publish(turn_of_designer(ENDED)).await?;
    Ok(())
}

/// The coordinator's request and designer's passing read for `(pr, issue, head)`.
pub(super) async fn contract_read_for(
    fleet: &Fleet,
    trigger: u64,
    pr: u64,
    issue: u64,
    head: &str,
) -> Result<()> {
    let step = format!("read-{pr}-7-demo-{issue}");
    let note_id = format!("note-{step}");
    let about = About {
        repo: Some("demo".into()),
        issue: Some(issue),
        pr: Some(pr),
        head: Some(head.into()),
        ..Default::default()
    };
    let note = json!({"stream":"NOTE","seq":19,"id":note_id,"time":"20261219T145900Z"});
    let request = json!({
        "trigger":trigger,
        "rule":"contract-read",
        "action":"forward",
        "to":"designer",
        "reason":"a contract change",
        "candidates":[],
        "state":"applied",
        "note":note
    });
    let request = Draft::new("evt.coordinator.decision", request)
        .v(2)
        .id(step.clone())
        .about(about.clone());
    fleet.hub("coordinator").publish(request).await?;
    let bridge = fleet.hub("bridge.host-a");
    let designer = json!({"kind":"topic","name":"designer","repo":"demo","issue":issue});
    let seat = serde_json::from_value(designer.clone())?;
    let note = json!({"id":note_id,"seq":19,"kind":"assign","from":"coordinator"});
    let turn_of = |example: &str| {
        let mut event: Value = serde_json::from_str(example).unwrap();
        let body = &mut event["body"];
        body["id"] = json!(format!(
            "20261219T083000Z-host-a-designer-demo-{issue}-{pr}-1"
        ));
        body["seat"] = designer.clone();
        body["role"] = json!("designer");
        body["can_write"] = json!(false);
        body["notes"] = json!([note.clone()]);
        let phase = body["phase"].as_str().unwrap().to_owned();
        Draft::new("evt.bridge.turn", body.take())
            .v(2)
            .id(format!("designer-{issue}-{phase}"))
            .about(About {
                repo: Some("demo".into()),
                issue: Some(issue),
                ..Default::default()
            })
    };
    bridge.publish(turn_of(STARTED)).await?;
    let done = Draft::new("evt.roles.done", json!({"text":"The change is right."}))
        .v(2)
        .id(format!("designer-done-{issue}"))
        .about(About {
            step: Some(step),
            ask: Some(note_id),
            ..about
        })
        .from_parts(seat, "designer");
    bridge.publish(done).await?;
    bridge.publish(turn_of(ENDED)).await?;
    Ok(())
}

/// The review of `facts` again, asked for only now.
pub(super) async fn review_again(fleet: &Fleet, facts: &[Message]) -> Result<()> {
    let review = facts.iter().find(|m| m.env.kind == "evt.roles.receipt");
    let mut review = review.unwrap().clone();
    let bridge = fleet.hub("bridge.host-a");
    let reviewer = review.body["reviewer"].clone();
    let trigger = fleet.hub("lander").events_tail().await?.seq;
    let request = json!({"trigger":trigger,"rule":"ready-review","action":"review","to":null,
        "reason":"the last stage","candidates":[],"state":"applied","binding":{
        "worker":reviewer,"number":1,"host":"host-a","account":"review-a","model":"gemini-4-neon"}});
    let request = Draft::new("evt.coordinator.decision", request);
    let request = request.v(2).id("review-2").about(about(fleet));
    fleet.hub("coordinator").publish(request).await?;
    let note = json!({"id":"note-review-2","seq":21,"kind":"review","from":"coordinator"});
    bridge
        .publish(turn(STARTED, reviewer, "reviewer", note))
        .await?;
    review.body["receipt_checkout"]["request"] = json!(21);
    bridge
        .publish(jetstream::draft(&review).id("later-review"))
        .await?;
    Ok(())
}

/// The receiver compares the places of the read too, and the record names it.
pub(super) async fn binds_the_read(fleet: &Fleet) -> Result<()> {
    let attempt = attempts(&fleet.rig.primary)[0].to_string();
    for kind in [
        "evt.coordinator.decision",
        "evt.roles.blocked",
        "evt.roles.done",
    ] {
        assert!(attempt.contains(kind), "{attempt}");
    }
    let saved = fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert_eq!(saved["attempt"]["read"]["step"], STEP);
    Ok(())
}

#[tokio::test]
async fn a_contract_lands_only_after_the_designers_read_and_a_later_review() -> Result<()> {
    let rig = rig(&["contracts/b.json"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
    install_checks(&fleet)?;
    designers(&fleet, &["designer"]).await?;
    let facts = fleet.facts().await?;
    let (lander, running) = begin(&fleet).await?;
    let over = |hub: &MemoryHub| landed(hub) || ended(hub);
    until(&lander, &hub, |hub| {
        over(hub) || says(hub, 1, "the coordinator's request for the designer's read")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());

    // It answers the newest event of this visit.
    ask_read(&fleet, fleet.hub("lander").events_tail().await?.seq).await?;
    until(&lander, &hub, |hub| {
        over(hub) || says(hub, 1, "missing: the designer's read of the contract")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    read(&fleet).await?;
    // The review that was there was asked for before the read.
    until(&lander, &hub, |hub| {
        over(hub) || says(hub, 2, "not asked for after the designer's read")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);

    // Another designer by the rules has not read it.
    designers(&fleet, &["drafts"]).await?;
    until(&lander, &hub, |hub| {
        over(hub) || says(hub, 1, "a read by drafts")
    })
    .await;
    assert!(!over(&hub) && asked(&fleet).is_empty());
    designers(&fleet, &["designer"]).await?;

    review_again(&fleet, &facts).await?;
    until(&lander, &hub, over).await;
    assert!(stated(&hub, REFUSED).is_empty());
    let event = &stated(&hub, LANDED)[0];
    assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
    assert_eq!(event.body["units"], json!([]));
    let gates = ["linux", "macos"].map(|os| ("contracts".to_owned(), os.to_owned()));
    assert_eq!(asked(&fleet), gates);
    binds_the_read(&fleet).await?;
    running.stop().await?;
    Ok(())
}

/// The settings can waive the review of a contract, and not the designer's read.
#[tokio::test]
async fn a_waived_review_waives_no_designers_read() -> Result<()> {
    let rig = rig(&["contracts/b.json"]).await?;
    let units = "tiers.2.review_receipt=false\n".to_owned() + &rows("");
    let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub)
            || ended(hub)
            || says(hub, 1, "the coordinator's request for the designer's read")
    })
    .await;
    assert!(!landed(&hub) && !ended(&hub) && asked(&fleet).is_empty());
    assert!(says(
        &hub,
        2,
        "waived: the landing settings ask for no review"
    ));
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// Where the lander saw the branch at another visit before, a request that answers an
/// event from before it saw this one is not proved to be of it.
#[tokio::test]
async fn a_read_asked_for_before_this_visit_was_seen_does_not_count() -> Result<()> {
    for first in [true, false] {
        let rig = rig(&["contracts/b.json"]).await?;
        let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
        install_checks(&fleet)?;
        designers(&fleet, &["designer"]).await?;
        let (lander, running) = begin(&fleet).await?;
        // No loop has read the visits yet.
        let own = fleet.hub("lander");
        let trigger = own.events_tail().await?.seq;
        let mut doc = own.doc_get(VISITS).await?.unwrap();
        doc.value["seen"]["34"]["after"] = json!(trigger);
        doc.value["seen"]["34"]["first"] = json!(first);
        own.doc_update(VISITS, doc.value, doc.revision).await?;
        ask_read(&fleet, trigger).await?;
        let taken = "missing: the designer's read of the contract";
        let old = format!(
            "answers EVT {trigger}, and this visit is proved only from EVT {}",
            trigger + 1
        );
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || says(hub, 1, taken) || says(hub, 1, &old)
        })
        .await;
        assert!(!landed(&hub) && !ended(&hub));
        assert_eq!((says(&hub, 1, taken), says(&hub, 1, &old)), (first, !first));
        running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5682: the coordinator asks for the read on a new PR before the lander
/// notes its visit. On a first visit that request and read count; on a later
/// visit they do not.
#[tokio::test]
async fn a_first_visit_counts_a_read_from_before_the_lander_noted_the_visit() -> Result<()> {
    for first in [true, false] {
        let rig = rig(&["contracts/b.json"]).await?;
        let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
        install_checks(&fleet)?;
        designers(&fleet, &["designer"]).await?;
        let facts = fleet.facts().await?;
        fleet.publish(&facts).await?;
        let own = fleet.hub("lander");
        let trigger = own.events_tail().await?.seq;
        ask_read(&fleet, trigger).await?;
        let asked_at = own.events_tail().await?.seq;
        read(&fleet).await?;
        let after = own.events_tail().await?.seq;
        let mut doc = own.doc_get(VISITS).await?.unwrap();
        doc.value["seen"]["34"]["after"] = json!(after);
        doc.value["seen"]["34"]["first"] = json!(first);
        own.doc_update(VISITS, doc.value, doc.revision).await?;
        review_again(&fleet, &facts).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        let old = format!(
            "the one at EVT {asked_at} is from before the branch's present visit, \
             which counts after EVT {after}"
        );
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || says(hub, 1, &old)
        })
        .await;
        assert!(stated(&hub, REFUSED).is_empty());
        assert_eq!((landed(&hub), says(&hub, 1, &old)), (first, !first));
        if first {
            binds_the_read(&fleet).await?;
        } else {
            assert!(asked(&fleet).is_empty());
        }
        running.stop().await?;
    }
    Ok(())
}

fn who(name: &str, email: &str) -> CommitIdentity {
    CommitIdentity {
        name: name.into(),
        email: email.into(),
    }
}

/// The head of pull request 34 is this one, with its evidence, on this `main`.
async fn on_main(rig: &mut Rig, main: &str, head: &str) -> Result<()> {
    for (name, to) in [(MAIN, main), (SOURCE, head), ("refs/pull/34/head", head)] {
        let args = ["update-ref", name, to];
        rig.primary.run_checked(&args, None, None).await?;
    }
    let staged = rig.remote.stage(34, main, head, Time::UNIX_EPOCH).await?;
    rig.staged = staged;
    Ok(())
}

/// A change of `demo` whose head merged a newer `main`, on which `unit` landed by `by`.
struct Newer {
    rig: Rig,
    old: String,
    next: String,
    main: String,
}

async fn newer(by: CommitIdentity, squashed: bool, unit: &str) -> Result<Newer> {
    let mut rig = rig(&["units/demo/src/a"]).await?;
    let ws = rig.primary.clone();
    let (old, own) = (rig.staged.main.clone(), rig.staged.head.clone());
    let next = with_text(&ws, &old, &format!("units/{unit}/src/c"), "3\n").await?;
    let tree = ws.tree_of(&next).await?;
    let parents = [old.as_str(), &next];
    let parents = &parents[..if squashed { 1 } else { 2 }];
    let main = ws.commit_tree(&tree, parents, "landing", &by, Time::UNIX_EPOCH);
    let main = main.await?;
    let tree = ws.merge_tree(&own, &main).await?.unwrap();
    let writer = who("test", "test@example.invalid");
    let parents = [own.as_str(), &main];
    let head = ws.commit_tree(&tree, &parents, "merge main", &writer, Time::UNIX_EPOCH);
    let head = head.await?;
    // Its evidence is of the newer main.
    on_main(&mut rig, &main, &head).await?;
    Ok(Newer {
        rig,
        old,
        next,
        main,
    })
}

/// hgl-ai#4815: against the older `main`, the landing of `next` counts as the change's.
#[tokio::test]
async fn a_head_with_a_newer_main_than_the_one_read_waits_for_that_main() -> Result<()> {
    let lander = || who("hgl-ai lander", "lander@hgl-ai.invalid");
    let person = || who("owner", "owner@example.invalid");
    for (by, squashed) in [(lander(), false), (person(), false), (person(), true)] {
        let Newer {
            rig,
            old,
            next,
            main,
        } = newer(by, squashed, "next").await?;
        // The forge does not show it at first.
        let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
        moved(&fleet, &old).await?;
        install_checks(&fleet)?;
        told(&fleet, "pr-35", 35, &next, &main).await?;

        let (lander, running) = begin(&fleet).await?;
        let why = format!("holds {main}, which a merge left as main, and main was read at {old}");
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || says(hub, 1, &why)
        })
        .await;
        assert!(!landed(&hub) && !ended(&hub));
        let status = stated(&hub, STATUS).pop().unwrap();
        assert_eq!(row(&status, 1).0, "missing");
        assert!(asked(&fleet).is_empty());
        // Nothing was merged with the older one.
        let r = &fleet.rig;
        let there = r.remote.ws.remote_ref(&r.remote.mirror, "refs/landing/34");
        assert_eq!(there.await?.as_ref(), Some(&r.staged.merge));

        moved(&fleet, &main).await?;
        // The loops start again, and each begins with a look. The merge of 35 is recorded too.
        let done = |hub: &MemoryHub| recorded(hub).contains(&34);
        until(&lander, &hub, |hub| done(hub) || ended(hub)).await;
        assert!(stated(&hub, REFUSED).is_empty());
        let landings = stated(&hub, LANDED);
        let of_34 = |m: &&Message| m.env.about.as_ref().unwrap().pr == Some(34);
        let event = landings.iter().find(of_34).unwrap();
        assert_eq!(event.body["units"][0]["unit"], "demo");
        assert_eq!(event.body["merge"]["previous_main"], json!(main));
        assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
        for gate in fleet.gates.lock().unwrap().iter() {
            assert_eq!(gate.body["base"], json!(main));
        }
        running.stop().await?;
    }
    Ok(())
}

/// Forge tells of that merge only once the lander has judged the change: at each of the two
/// reads before the status is told, and of the two right before the refusal.
#[tokio::test]
async fn a_merge_told_of_while_the_change_is_judged_stops_the_refusal() -> Result<()> {
    for reads in [3, 4, 5, 6] {
        let by = who("owner", "owner@example.invalid");
        let Newer {
            rig,
            old,
            next,
            main,
        } = newer(by, false, "next").await?;
        let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
        moved(&fleet, &old).await?;
        install_checks(&fleet)?;
        let (lander, running) = begin(&fleet).await?;
        // Each read has this once. The first two are for the record and the judgement.
        let point = "get:doc.lander.skipped.demo";
        let mut read = hub.gate(point);
        let act = async {
            for _ in 1..reads {
                read.reached().await;
                let next = hub.gate(point);
                read.open();
                read = next;
            }
            read.reached().await;
            told(&fleet, "pr-35", 35, &next, &main).await?;
            read.open();
            let why = format!("holds {main}, which a merge left as main");
            let done = |hub: &MemoryHub| ended(hub) || says(hub, 1, &why);
            hub.until(done).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        assert!(stated(&hub, REFUSED).is_empty(), "{reads}");
        assert!(asked(&fleet).is_empty(), "{reads}");
        running.stop().await?;
    }
    Ok(())
}

/// Another event at each read stops no refusal: only another merge does.
#[tokio::test]
async fn a_busy_hub_holds_up_no_refusal() -> Result<()> {
    let rig = rig(&["units/demo/src/a", "units/next/src/a"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    let coordinator = fleet.hub("coordinator");
    let busy = async {
        let point = "get:doc.lander.skipped.demo";
        let mut read = hub.gate(point);
        for _ in 0..50 {
            read.reached().await;
            let other = Draft::new("evt.coordinator.decision", json!({})).v(2);
            coordinator.publish(other).await?;
            let next = hub.gate(point);
            read.open();
            read = next;
        }
        Err::<(), _>(anyhow::anyhow!("no refusal after 50 reads"))
    };
    tokio::select! {
        biased;
        () = hub.until(ended) => {}
        done = busy => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let refused = stated(&hub, REFUSED);
    let why = refused[0].body.to_string();
    assert!(why.contains("the change crosses units"), "{why}");
    running.stop().await?;
    Ok(())
}

/// Another merge comes at each read right before the first refusal. The ask waits, and the
/// one behind it is judged before that refusal is made.
#[tokio::test]
async fn merges_that_hold_up_a_refusal_hold_up_no_other_ask() -> Result<()> {
    let rig = rig(&["units/demo/src/a", "units/next/src/a"]).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    let (second, _) = second_change(&fleet).await?;
    ask_35(&fleet, &second).await?;
    // None of them is in a head that is asked for.
    let (ws, main) = (&fleet.rig.primary, &fleet.rig.staged.main);
    let mut merges = Vec::new();
    for pr in [36, 37, 38] {
        let file = format!("units/builder/src/{pr}");
        merges.push((pr, with_text(ws, main, &file, "3\n").await?));
    }
    let point = "get:doc.lander.skipped.demo";
    let mut read = hub.gate(point);
    let of = |m: &Message, pr: u64| m.env.about.as_ref().and_then(|a| a.pr) == Some(pr);
    let act = async {
        // The record, the judgement and the two before the status.
        for _ in 0..4 {
            read.reached().await;
            let next = hub.gate(point);
            read.open();
            read = next;
        }
        for (pr, merge) in &merges {
            read.reached().await;
            assert!(stated(&hub, STATUS).iter().all(|m| m.body["pr"] != 35));
            told(&fleet, &format!("pr-{pr}"), *pr, merge, merge).await?;
            if *pr == 38 {
                break;
            }
            let next = hub.gate(point);
            read.open();
            read = next;
        }
        read.open();
        hub.until(|hub| stated(hub, REFUSED).iter().any(|m| of(m, 34)))
            .await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let all: Vec<_> = hub
        .stored()
        .iter()
        .filter_map(|s| s.decode().ok())
        .collect();
    let judged = all
        .iter()
        .position(|m| m.env.kind == STATUS && m.body["pr"] == 35);
    let refused = all.iter().position(|m| m.env.kind == REFUSED && of(m, 34));
    assert!(judged.unwrap() < refused.unwrap());
    running.stop().await?;
    Ok(())
}

/// The record waits at a merge that is not on `main`, and more events than one look reads
/// are before the merge that the head holds. Both changes are of one unit, so nothing but
/// that merge shows that `main` is older.
#[tokio::test]
async fn nothing_is_asked_for_on_a_main_while_merges_are_unread() -> Result<()> {
    let by = who("owner", "owner@example.invalid");
    let Newer {
        rig,
        old,
        next,
        main,
    } = newer(by, false, "demo").await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
    moved(&fleet, &old).await?;
    install_checks(&fleet)?;
    told(&fleet, "pr-36", 36, &"e".repeat(40), &"d".repeat(40)).await?;
    let coordinator = fleet.hub("coordinator");
    for _ in 0..1000 {
        let other = Draft::new("evt.coordinator.decision", json!({})).v(2);
        coordinator.publish(other).await?;
    }
    told(&fleet, "pr-35", 35, &next, &main).await?;
    let (lander, running) = begin(&fleet).await?;
    // The clock stands still, so the next round comes by itself.
    let why = format!("holds {main}, which a merge left as main");
    // Only what the lander states is decoded, as this is asked at each of many events.
    let done = |hub: &MemoryHub| {
        let all = hub.stored();
        let mut of = all
            .iter()
            .filter(|m| [STATUS, LANDED, REFUSED].contains(&&*m.subject));
        of.any(|m| m.subject != STATUS || row(&m.decode().unwrap(), 1).1.contains(&why))
            || !fleet.gates.lock().unwrap().is_empty()
    };
    until(&lander, &hub, done).await;
    assert!(says(&hub, 1, &why));
    assert!(says(&hub, 1, "are still read"));
    assert!(!landed(&hub) && stated(&hub, REFUSED).is_empty());
    assert!(asked(&fleet).is_empty());
    let r = &fleet.rig;
    let there = r.remote.ws.remote_ref(&r.remote.mirror, "refs/landing/34");
    assert_eq!(there.await?.as_ref(), Some(&r.staged.merge));
    running.stop().await?;
    Ok(())
}

/// A merge by the lander's address that never was on `main`, as a staged one, is the
/// change's own.
#[tokio::test]
async fn a_head_with_a_staged_merge_that_did_not_land_waits_for_no_main() -> Result<()> {
    let mut rig = rig(&["units/demo/src/a"]).await?;
    let ws = rig.primary.clone();
    let staged = rig.staged.clone();
    let lander = who("hgl-ai lander", "lander@hgl-ai.invalid");
    let parents = [staged.main.as_str(), &staged.head];
    let merge = ws.commit_tree(&staged.tree, &parents, "staged", &lander, Time::UNIX_EPOCH);
    let head = with_text(&ws, &merge.await?, "units/demo/src/b", "3\n").await?;
    on_main(&mut rig, &staged.main, &head).await?;
    let (fleet, hub) = set_up(rig, &rows(""), Work::Pass).await?;
    install_checks(&fleet)?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || says(hub, 1, "which a merge left as main")
    })
    .await;
    assert!(landed(&hub));
    running.stop().await?;
    Ok(())
}
