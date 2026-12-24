//! `evt.release.stopped` on the kit's hub in memory (hgl-ai#4564): one alert for each stop of a
//! run and of a sync, whatever is looked at again, and wherever the unit is cut off. Time is
//! the scripted clock's. What a run waits for at its proofs is in `prove.rs`.
use chrono::Duration;
use hgl_ai_kit::{Hub, clock::utc_stamp, hub::new_id};
use hgl_ai_release::{
    prepare::{Act, Asked, Started},
    sync::Syncer,
};
use serde_json::json;

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::Bench;

const OWN: &str = "0123456789abcdef0123456789abcdef01234567";
const PIN: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// hgraph with one release out and a landing since, whose run cannot read the forge.
async fn stopped() -> Bench {
    let bench = Bench::new();
    bench.settings("retry_for = \"1m\"\nretry_every = \"1m\"");
    let old = bench.world.land("hgraph", "Old (#2)", &[]);
    let at = bench.now() - Duration::days(1);
    bench.world.publish("hgraph", "0.9.41", &old, at);
    bench.world.land("hgraph", "New (#3)", &[]);
    let unit = bench.preparer();
    unit.start("hgraph", "ask-1", None).await.unwrap();
    bench.world.down(Some("no route"));
    unit.advance_all().await;
    assert!(bench.alerts().is_empty(), "it is still tried");
    bench.clock.advance(Duration::minutes(1));
    bench
}

/// The operator's `again`.
async fn again(bench: &Bench) {
    let asked = Asked {
        id: &new_id(),
        repo: "hgraph",
        run: None,
        version: None,
        reason: None,
        act: Act::Again,
    };
    let went = bench.preparer().act(&asked).await.unwrap();
    assert_eq!(went, Started::Yes);
}

// --- A run -------------------------------------------------------------------------------

#[tokio::test]
async fn a_run_that_stops_is_told_once_and_anew_when_it_stops_again() {
    let bench = stopped().await;
    for _ in 0..3 {
        bench.preparer().advance_all().await;
    }
    let run = bench.run("hgraph").await;
    let alerts = bench.alerts();
    assert_eq!(alerts.len(), 1);
    let (id, repo, body) = &alerts[0];
    assert_eq!(
        (id.as_str(), repo.as_str()),
        (run["stop"]["id"].as_str().unwrap(), "hgraph")
    );
    assert_eq!(
        *body,
        json!({
            "what": "run", "cause": "stopped", "run": "ask-1", "version": "0.9.42",
            "step": run["stop"]["step"], "reason": run["stop"]["reason"],
            "command": "hgl-ai release again hgraph", "at": run["stop"]["at"],
        })
    );

    // It goes on and stops in the same second.
    again(&bench).await;
    bench.settings("retry_for = \"1s\"");
    bench.preparer().advance_all().await;
    bench.clock.advance(Duration::seconds(1));
    bench.preparer().advance_all().await;
    let second = bench.run("hgraph").await["stop"].clone();
    again(&bench).await;
    let same = |run: &mut serde_json::Value| {
        run["stop"] = second.clone();
        run["stop"]["id"] = json!("another-stop");
    };
    bench.change("hgraph", same).await;
    bench.preparer().advance_all().await;
    let alerts = bench.alerts();
    assert_eq!(alerts.len(), 3);
    assert_eq!(alerts[1].2["at"], alerts[2].2["at"]);
    assert_eq!(
        (alerts[1].0.as_str(), alerts[2].0.as_str()),
        (second["id"].as_str().unwrap(), "another-stop")
    );
}

/// A stop that an earlier version of the unit wrote has no id.
#[tokio::test]
async fn a_stop_without_an_id_is_told_once_too() {
    let bench = stopped().await;
    let without = json!({ "step": "needs", "reason": "PyPI", "at": "20261224T060000Z" });
    bench.change("hgraph", |run| run["stop"] = without).await;
    for _ in 0..3 {
        bench.preparer().advance_all().await;
    }
    assert_eq!(bench.causes(), ["stopped"]);
}

/// The hub goes away at each write around the event, and the unit starts again.
#[tokio::test]
async fn an_alert_goes_out_once_wherever_the_unit_is_cut_off() {
    for (name, after) in [
        ("doc.release.run.hgraph", 0),
        ("doc.release.stops.run.hgraph", 0),
        ("evt.release.stopped", 0),
        ("doc.release.stops.run.hgraph", 1),
    ] {
        let bench = stopped().await;
        bench.bus.cut(name, after);
        for _ in 0..3 {
            bench.preparer().advance_all().await;
        }
        assert_eq!(bench.alerts().len(), 1, "{name} {after}");
        let id = &bench.run("hgraph").await["stop"]["id"];
        assert_eq!(*id, bench.alerts()[0].0, "{name} {after}");
    }
}

/// A record that cannot be read costs one alert too many, and not every later one.
#[tokio::test]
async fn a_record_that_cannot_be_read_is_begun_anew() {
    let bench = stopped().await;
    let unit = bench.unit();
    let bad = json!({ "stops": "none" });
    unit.doc_create("doc.release.stops.run.hgraph", bad)
        .await
        .unwrap();
    for _ in 0..2 {
        bench.preparer().advance_all().await;
    }
    assert_eq!(bench.causes(), ["stopped"]);
}

/// hgl-compiler, whose cut needs hgraph 0.9.42 and a commit of hgl_spec. The newest landing of
/// hgraph.
fn needing(bench: &Bench) -> String {
    let world = &bench.world;
    let cargo = |version: &str| format!("[workspace.package]\nversion = \"{version}\"\n");
    let version = "2026.12.4";
    let note = format!("docs/releases/{version}.md");
    let files = [
        ("Cargo.toml", cargo("2026.12.3")),
        ("HGRAPH_TAG", "0.9.42\n".into()),
    ];
    let files: Vec<_> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let old = world.land("hgl-compiler", "Old (#10)", &files);
    world.publish(
        "hgl-compiler",
        "2026.12.3",
        &old,
        bench.now() - Duration::days(9),
    );
    let new = cargo(version);
    let files = [("Cargo.toml", new.as_str()), (note.as_str(), "New.\n")];
    world.land("hgl-compiler", "Release (#12)", &files);
    let url = Some("https://github.example/some/hgl_spec.git");
    world.pin("hgl-compiler", "spec", url, PIN);
    world.land("hgl_spec", "Older", &[]);
    world.land("hgraph", "Old (#2)", &[])
}

#[tokio::test]
async fn a_need_that_nothing_brings_is_told_after_a_while() {
    let bench = Bench::new();
    let old = needing(&bench);
    let run = bench.prepare("hgl-compiler", "tick-1").await;
    assert_eq!(run["needs"].as_array().unwrap().len(), 2, "{run}");
    assert!(bench.alerts().is_empty());
    // A run of hgraph that is under way brings its release, and tells of its own stops.
    bench
        .world
        .publish("hgraph", "0.9.41", &old, bench.now() - Duration::days(1));
    bench.world.land("hgraph", "New (#3)", &[]);
    bench
        .preparer()
        .start("hgraph", "ask-1", None)
        .await
        .unwrap();
    bench.clock.advance(Duration::minutes(15));
    let looked = async || {
        let r = bench.list.release("hgl-compiler").unwrap();
        bench.preparer().advance(r).await
    };
    looked().await;
    let spec = format!("need hgl_spec {PIN}");
    assert_eq!(bench.causes(), std::slice::from_ref(&spec));
    let body = &bench.alerts()[0].2;
    assert_eq!(body["command"], "hgl-ai release sync hgl_spec");
    // That run is ended by hand.
    let over = |run: &mut serde_json::Value| {
        run["state"] = json!("withdrawn");
        run["ended_at"] = json!(utc_stamp(bench.now()));
    };
    bench.change("hgraph", over).await;
    looked().await;
    bench.clock.advance(Duration::minutes(15));
    looked().await;
    looked().await;
    let both = [spec, "need hgraph 0.9.42".to_owned()];
    assert_eq!(bench.causes(), both);
}

/// The sync beside it brings the commit; only where one has passed and it is not there, nothing
/// does.
#[tokio::test]
async fn a_commit_that_the_sync_brings_is_no_stop() {
    let bench = Bench::new();
    needing(&bench);
    bench.world.forge_tag("hgraph", "0.9.42");
    let settings = format!(
        "{}\n[release.sync]\nserves = [\"hgl_spec\"]\n",
        std::fs::read_to_string(bench.file()).unwrap()
    );
    std::fs::write(bench.file(), settings).unwrap();
    let syncer = std::sync::Arc::new(bench.syncer());
    let unit = bench.preparer().beside(syncer.clone());
    unit.start("hgl-compiler", "tick-1", None).await.unwrap();
    for _ in 0..3 {
        unit.advance_all().await;
        bench.clock.advance(Duration::minutes(15));
    }
    assert!(bench.alerts().is_empty());
    syncer.ask_all();
    syncer.pass().await;
    for _ in 0..3 {
        bench.clock.advance(Duration::minutes(15));
        unit.advance_all().await;
    }
    assert_eq!(bench.causes(), [format!("need hgl_spec {PIN}")]);
    // Told is told, also while another sync is under way.
    syncer.ask_all();
    unit.advance_all().await;
    syncer.pass().await;
    bench.clock.advance(Duration::hours(1));
    unit.advance_all().await;
    assert_eq!(bench.alerts().len(), 1);
}

// --- A sync ------------------------------------------------------------------------------

fn synced(repos: &[&str]) -> Bench {
    let bench = Bench::new();
    for repo in repos {
        bench.world.land(repo, "First (#1)", &[]);
    }
    bench.sync_settings(repos, "retry_for = \"1m\"");
    bench
}

/// A tick of the service, until nothing is tried again.
async fn tick(bench: &Bench, syncer: &Syncer) {
    syncer.ask_all();
    while let Some(next) = syncer.pass().await {
        bench.clock.set(next);
    }
}

#[tokio::test]
async fn a_sync_that_stops_is_told_once_until_one_has_passed() {
    let bench = synced(&["hgl_spec", "hgraph"]);
    let _forge = bench.adaptor(None).await;
    bench.world.own("hgl_spec", Some(OWN));
    bench.world.own("hgraph", Some(OWN));
    // The next ticks, more landings, the operator's `sync`, and restarts.
    for n in 0..3 {
        let syncer = bench.syncer();
        tick(&bench, &syncer).await;
        syncer.ask("hgraph").unwrap();
        tick(&bench, &syncer).await;
        bench.world.land("hgraph", &format!("More (#{n})"), &[]);
        bench.pass(1);
    }
    let alerts = bench.alerts();
    let repos: Vec<_> = alerts.iter().map(|a| a.1.as_str()).collect();
    assert_eq!(repos, ["hgl_spec", "hgraph"]);
    assert_ne!(alerts[0].0, alerts[1].0);
    let body = &alerts[1].2;
    assert_eq!(
        (&body["what"], &body["cause"]),
        (&json!("sync"), &json!("foreign_commit"))
    );
    assert_eq!(
        (&body["of"], &body["command"]),
        (&json!(OWN), &json!("hgl-ai release sync hgraph"))
    );
    assert!(
        body["reason"].as_str().unwrap().contains("Issue hgraph#"),
        "{body}"
    );

    // One passes, and the other does not. Then both hold a commit again.
    bench.world.own("hgraph", None);
    tick(&bench, &bench.syncer()).await;
    bench.world.own("hgraph", Some(OWN));
    bench.world.land("hgraph", "Last (#9)", &[]);
    tick(&bench, &bench.syncer()).await;
    let alerts = bench.alerts();
    assert_eq!(alerts.len(), 3);
    assert_eq!(alerts[2].1, "hgraph");
    assert_ne!(alerts[2].0, alerts[1].0);
}

/// Each needs another repair, so each is told of. One that fails earlier shows nothing of the
/// others, and one that comes further shows that what stopped it before is mended.
#[tokio::test]
async fn another_cause_is_another_stop() {
    let bench = synced(&["hgraph"]);
    let world = &bench.world;
    let go = async || tick(&bench, &bench.syncer()).await;
    let no_main = || world.wrong("hgraph", Some(("no_main", None)));
    no_main();
    go().await;
    world.down(Some("no route"));
    go().await;
    world.down(None);
    go().await;
    assert_eq!(bench.causes(), ["no_main", "limit read-forge"]);
    let tree = || world.wrong("hgraph", Some(("other_tree", Some(OWN))));
    tree();
    go().await;
    go().await;
    assert_eq!(bench.causes()[2..], [format!("other_tree {OWN}")]);
    // It is gone once more, and the tree still stands.
    no_main();
    go().await;
    tree();
    go().await;
    assert_eq!(bench.causes()[3..], ["no_main"]);
    // A refusal is told from another, and from no answer.
    world.wrong("hgraph", None);
    for status in [Some(403), Some(422), Some(403), Some(502), Some(503)] {
        world.refuses("hgraph", status);
        go().await;
    }
    let pushes = [
        "limit push-github:403",
        "limit push-github:422",
        "limit push-github",
    ];
    assert_eq!(bench.causes()[4..], pushes);
}

/// Two reads of the forge are one cause and two checks. An error between them shows nothing of
/// the second.
#[tokio::test]
async fn a_failure_goes_on_while_a_sync_does_not_come_past_it() {
    let bench = synced(&["hgraph"]);
    let go = async |fails: Option<&'static str>| {
        bench.world.fails("hgraph", fails);
        tick(&bench, &bench.syncer()).await;
    };
    for fails in ["pins", "is_synced", "pins"] {
        go(Some(fails)).await;
    }
    let both = ["limit read-forge", "limit read-github"];
    assert_eq!(bench.causes(), both);
    // It came past GitHub's.
    go(Some("is_synced")).await;
    assert_eq!(bench.causes()[2..], ["limit read-github"]);
    go(None).await;
    bench.world.land("hgraph", "More (#2)", &[]);
    go(Some("pins")).await;
    assert_eq!(bench.causes()[3..], ["limit read-forge"]);
}

/// Each pin is a check of its own, and so is reading the repository that it is of.
#[tokio::test]
async fn a_pin_that_is_there_ends_its_stop_whatever_the_next_does() {
    let bench = synced(&["hgl_core", "hgl_spec", "hgraph"]);
    bench.sync_settings(&["hgl_core"], "retry_for = \"1m\"");
    let world = &bench.world;
    let go = async || tick(&bench, &bench.syncer()).await;
    let spec = Some("https://github.example/some/hgl_spec.git");
    let graph = Some("https://github.example/some/hgraph.git");
    world.pin("hgl_core", "spec", spec, OWN);
    world.pin("hgl_core", "graph", graph, OWN);
    go().await;
    world.push("hgl_spec", OWN);
    go().await;
    go().await;
    assert_eq!(bench.causes(), ["pin hgl_spec", "pin hgraph"]);
    // The first pins another commit that is not there. Of the second nothing is seen.
    world.land("hgl_core", "Pin (#2)", &[]);
    world.unpin("hgl_core");
    world.pin("hgl_core", "spec", spec, PIN);
    world.pin("hgl_core", "graph", graph, OWN);
    go().await;
    assert_eq!(bench.causes()[2..], ["pin hgl_spec"]);
    world.fails("hgl_spec", Some("on_main"));
    go().await;
    world.fails("hgl_spec", None);
    go().await;
    assert_eq!(bench.causes()[3..], ["limit read-github"]);
    world.push("hgl_spec", PIN);
    go().await;
    assert_eq!(bench.causes().len(), 4);
    // It can be there at one of two commits.
    world.land("hgl_core", "Pin (#3)", &[]);
    world.unpin("hgl_core");
    world.pin("hgl_core", "one", spec, PIN);
    world.pin("hgl_core", "two", spec, OWN);
    world.pin("hgl_core", "three", spec, &"7".repeat(40));
    go().await;
    go().await;
    assert_eq!(bench.causes()[4..], ["pin hgl_spec"]);
}

/// The push shows that no commit is foreign any more, and one that is there again is new.
#[tokio::test]
async fn a_push_that_fails_ends_what_kept_it_from_being_tried() {
    let bench = synced(&["hgraph"]);
    let _forge = bench.adaptor(None).await;
    let world = &bench.world;
    let go = async || tick(&bench, &bench.syncer()).await;
    world.refuses("hgraph", Some(403));
    let foreign = format!("foreign_commit {OWN}");
    for own in [Some(OWN), None, Some(OWN), None] {
        world.own("hgraph", own);
        go().await;
    }
    let told = [&*foreign, "limit push-github:403", &*foreign];
    assert_eq!(bench.causes(), told);
    // Also a push after which GitHub has no `main`.
    world.refuses("hgraph", None);
    world.own("hgraph", Some(OWN));
    go().await;
    world.own("hgraph", None);
    world.fails("hgraph", Some("after"));
    go().await;
    world.own("hgraph", Some(OWN));
    go().await;
    assert_eq!(bench.causes()[3..], [&*foreign, "no_main", &*foreign]);
}

/// What was to be told of is, also where the next try finds it gone.
#[tokio::test]
async fn an_event_that_could_not_go_out_goes_out_though_its_stop_has_ended() {
    const KEY: &str = "doc.release.stops.sync.hgraph";
    // Written down and not sent, or neither.
    for (name, restart) in [("evt.release.stopped", true), (KEY, false)] {
        let bench = synced(&["hgraph"]);
        bench.world.wrong("hgraph", Some(("no_main", None)));
        bench.bus.cut(name, 0);
        bench.bus.cut(name, 0);
        let mut syncer = bench.syncer();
        syncer.ask_all();
        assert!(syncer.pass().await.is_some());
        assert!(bench.alerts().is_empty());
        let began = json!(utc_stamp(bench.now()));
        bench.clock.advance(Duration::minutes(5));
        let tree = Some(("other_tree", Some(OWN)));
        bench.world.wrong("hgraph", tree);
        if restart {
            syncer = bench.syncer();
        }
        tick(&bench, &syncer).await;
        tick(&bench, &syncer).await;
        assert_eq!(
            bench.causes(),
            ["no_main", &format!("other_tree {OWN}")],
            "{name}"
        );
        assert_eq!(bench.alerts()[0].2["at"], began, "{name}");
        // It has ended, so the next one is new.
        bench.world.wrong("hgraph", Some(("no_main", None)));
        tick(&bench, &syncer).await;
        assert_eq!(bench.causes()[2..], ["no_main"], "{name}");
    }
}

/// Documents can be written and no event can go out. What a later pass finds is written down all
/// the same, so a restart sends each, in their order.
#[tokio::test]
async fn a_later_stop_is_kept_while_an_earlier_event_cannot_go_out() {
    let bench = synced(&["hgraph"]);
    // Two sends a pass: after the try, and at its end.
    for _ in 0..4 {
        bench.bus.cut("evt.release.stopped", 0);
    }
    let syncer = bench.syncer();
    for wrong in [("no_main", None), ("other_tree", Some(OWN))] {
        bench.world.wrong("hgraph", Some(wrong));
        syncer.ask_all();
        assert!(syncer.pass().await.is_some());
        assert!(bench.alerts().is_empty());
        bench.clock.advance(Duration::minutes(5));
    }
    bench.world.wrong("hgraph", None);
    tick(&bench, &bench.syncer()).await;
    tick(&bench, &bench.syncer()).await;
    let alerts = bench.alerts();
    assert_eq!(bench.causes(), ["no_main", &format!("other_tree {OWN}")]);
    assert_ne!(alerts[0].2["at"], alerts[1].2["at"]);
}

#[tokio::test]
async fn a_repository_that_waits_for_another_is_told_of_as_well() {
    let bench = synced(&["hgl_spec", "hgl_core"]);
    let world = &bench.world;
    let url = Some("https://github.example/some/hgl_spec.git");
    let commit = world.main("hgl_spec");
    world.pin("hgl_core", "spec", url, &commit);
    world.wrong("hgl_spec", Some(("no_main", None)));
    let syncer = bench.syncer();
    tick(&bench, &syncer).await;
    tick(&bench, &syncer).await;
    let alerts = bench.alerts();
    let of = |at: usize| {
        (
            alerts[at].1.as_str(),
            alerts[at].2["cause"].as_str().unwrap(),
        )
    };
    assert_eq!(alerts.len(), 2);
    assert_eq!(
        [of(0), of(1)],
        [("hgl_spec", "no_main"), ("hgl_core", "pin")]
    );
    assert_eq!(alerts[1].2["of"], "hgl_spec");
    assert_eq!(alerts[1].2["command"], "hgl-ai release sync hgl_spec");
}

#[tokio::test]
async fn a_submodule_that_cannot_be_read_is_named() {
    let bench = synced(&["hgraph"]);
    bench.world.pin("hgraph", "ext/spec", None, OWN);
    tick(&bench, &bench.syncer()).await;
    assert_eq!(bench.causes(), ["submodule ext/spec"]);
}

/// The hub goes away at each write around the event, and is not back by the end of the pass.
/// The same service sends it later, or the next start does.
#[tokio::test]
async fn the_alert_of_a_sync_goes_out_once_over_a_cut() {
    const KEY: &str = "doc.release.stops.sync.hgraph";
    for (name, after) in [(KEY, 0), ("evt.release.stopped", 0), (KEY, 1)] {
        for restart in [false, true] {
            let bench = synced(&["hgraph"]);
            bench.world.wrong("hgraph", Some(("no_main", None)));
            bench.bus.cut(name, after);
            bench.bus.cut(name, 0);
            let syncer = bench.syncer();
            syncer.ask_all();
            let next = syncer.pass().await;
            assert!(next.is_some(), "{name} {after}: it is told later");
            match restart {
                true => tick(&bench, &bench.syncer()).await,
                false => {
                    bench.clock.set(next.unwrap());
                    assert_eq!(syncer.pass().await, None);
                }
            }
            tick(&bench, &bench.syncer()).await;
            assert_eq!(bench.causes(), ["no_main"], "{name} {after} {restart}");
        }
    }
}
