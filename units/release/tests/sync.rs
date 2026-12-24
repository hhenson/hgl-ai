//! The sync on the kit's hub in memory, with a scripted forge and GitHub: the order, what
//! stops one repository, the issue, the limit, and the service. What is pushed is tested in
//! `github.rs`, and with real Git in `integration.rs`. Time is the scripted clock's.
use chrono::Duration;
use hgl_ai_kit::{Draft, Handled, Hub, clock::utc_stamp, way::Level};
use hgl_ai_release::{command, service, status, sync::Syncer};
use serde_json::json;

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::Bench;

const TAP: &str = "homebrew-hgraph";
const OWN: &str = "0123456789abcdef0123456789abcdef01234567";

/// Each repository with one landing that GitHub lacks, and all of them served.
fn bench(serves: &[&str], more: &str) -> Bench {
    let bench = Bench::new();
    for repo in serves {
        bench.world.land(repo, "First (#1)", &[]);
    }
    bench.sync_settings(serves, more);
    bench
}

/// `repo` pins the newest landing of `of`.
fn pin(bench: &Bench, repo: &str, of: &str) -> String {
    let commit = bench.world.main(of);
    let url = format!("https://github.example/some/{of}.git");
    bench.world.pin(repo, of, Some(&url), &commit);
    commit
}

/// How the sync of a repository stands in `health`: its level, detail and command.
fn stand(syncer: &Syncer, repo: &str) -> (Level, String, Option<String>) {
    let name = format!("sync-{repo}");
    let mut checks = syncer.checks().into_iter();
    let check = checks.find(|c| c.name == name).unwrap();
    (check.level, check.detail, check.fix)
}

/// Every repository of the settings, once.
async fn all(syncer: &Syncer) -> Option<hgl_ai_kit::Time> {
    syncer.ask_all();
    syncer.pass().await
}

// --- The order ---------------------------------------------------------------------------

#[tokio::test]
async fn the_settings_give_the_order_and_a_pin_goes_first() {
    let bench = bench(&["hgl-project", "hgl_std", "hgl_spec", "hgl_core"], "");
    pin(&bench, "hgl-project", "hgl_core");
    pin(&bench, "hgl_core", "hgl_spec");
    let syncer = bench.syncer();
    assert_eq!(all(&syncer).await, None);
    let order = ["hgl_spec", "hgl_core", "hgl-project", "hgl_std"];
    assert_eq!(bench.world.synced(), order);
    for repo in order {
        let (level, detail, _) = stand(&syncer, repo);
        assert_eq!(level, Level::Ok);
        let main = bench.world.main(repo);
        assert!(detail.contains(&format!("in sync with {main}")), "{detail}");
    }
    // Nothing has landed since: nothing is pushed.
    all(&syncer).await;
    assert!(bench.world.synced().is_empty());
    // And one alone, with what it pins.
    bench.world.land("hgl_spec", "Second (#2)", &[]);
    bench.world.land("hgl-project", "Second (#2)", &[]);
    pin(&bench, "hgl-project", "hgl_spec");
    syncer.ask("hgl-project").unwrap();
    syncer.pass().await;
    assert_eq!(bench.world.synced(), ["hgl_spec", "hgl-project"]);
}

#[tokio::test]
async fn one_that_fails_holds_only_those_that_pin_it() {
    let bench = bench(&["hgl_spec", "hgl_core", "hgraph"], "");
    let pinned = pin(&bench, "hgl_core", "hgl_spec");
    bench.world.down_for("hgl_spec", Some("no route"));
    let syncer = bench.syncer();
    let again = all(&syncer).await.unwrap();
    assert_eq!(again, bench.now() + Duration::minutes(1));
    assert_eq!(bench.world.synced(), ["hgraph"]);
    let (level, detail, _) = stand(&syncer, "hgl_core");
    assert!(level == Level::Ok && detail.contains(&pinned), "{detail}");

    bench.world.down_for("hgl_spec", None);
    bench.clock.advance(Duration::minutes(1));
    assert_eq!(syncer.pass().await, None);
    assert_eq!(bench.world.synced(), ["hgl_spec", "hgl_core"]);
}

#[tokio::test]
async fn a_pin_that_cannot_come_to_github_stops_at_its_limit_with_the_way() {
    // hgl_spec is of the list, and the settings do not name it.
    let bench = bench(&["hgl_core", "hgraph_spec", "hgraph"], "retry_for = \"1m\"");
    bench.world.land("hgl_spec", "First (#1)", &[]);
    pin(&bench, "hgl_core", "hgl_spec");
    // Two that pin each other: neither can go first.
    pin(&bench, "hgraph", "hgraph_spec");
    pin(&bench, "hgraph_spec", "hgraph");
    let syncer = bench.syncer();
    all(&syncer).await.unwrap();
    bench.clock.advance(Duration::minutes(1));
    assert_eq!(syncer.pass().await, None);
    assert!(bench.world.synced().is_empty());
    let (level, detail, command) = stand(&syncer, "hgl_core");
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("[release.sync] does not name"), "{detail}");
    assert_eq!(command.unwrap(), "hgl-ai release sync hgl_core");
    let (_, _, command) = stand(&syncer, "hgraph");
    assert_eq!(command.unwrap(), "hgl-ai release sync hgraph_spec");
}

// --- A commit of its own -----------------------------------------------------------------

#[tokio::test]
async fn a_commit_that_only_github_has_stops_that_repository_and_is_one_issue() {
    let bench = bench(&["hgl_spec", "hgraph"], "");
    let _forge = bench.adaptor(None).await;
    bench.world.own("hgl_spec", Some(OWN));
    let syncer = bench.syncer();
    assert_eq!(all(&syncer).await, None);
    assert_eq!(bench.world.synced(), ["hgraph"]);
    let (level, detail, command) = stand(&syncer, "hgl_spec");
    assert_eq!(level, Level::Warn);
    assert!(
        detail.contains(OWN) && detail.contains("hgl_spec#800"),
        "{detail}"
    );
    assert_eq!(command.unwrap(), "hgl-ai release sync hgl_spec");
    let issues = bench.issues.all();
    assert_eq!(issues[0]["repo"], "hgl_spec");
    let body = issues[0]["body"].as_str().unwrap();
    assert!(body.contains(&format!("git merge {OWN}")), "{body}");

    // The next day, by another start of the service, with more landed: still that one.
    bench.pass(1);
    bench.world.land("hgl_spec", "Second (#2)", &[]);
    all(&bench.syncer()).await;
    assert_eq!(bench.issues.all().len(), 1);
    // The forge has it now.
    bench.world.own("hgl_spec", None);
    all(&syncer).await;
    assert_eq!(bench.world.synced(), ["hgl_spec"]);
    assert_eq!(stand(&syncer, "hgl_spec").0, Level::Ok);
}

#[tokio::test]
async fn a_commit_whose_time_is_still_to_come_is_one_issue_too() {
    let bench = bench(&["hgl_spec"], "");
    let _forge = bench.adaptor(None).await;
    bench.world.own("hgl_spec", Some(OWN));
    bench
        .world
        .own_at("hgl_spec", bench.now() + Duration::seconds(30));
    let syncer = bench.syncer();
    // Before that time, and after it.
    for _ in 0..2 {
        assert_eq!(all(&syncer).await, None);
        let (_, detail, _) = stand(&syncer, "hgl_spec");
        assert!(detail.contains("Issue hgl_spec#800"), "{detail}");
        bench.clock.advance(Duration::minutes(1));
    }
    assert_eq!(bench.issues.all().len(), 1);
}

#[tokio::test]
async fn an_issue_that_cannot_be_filed_is_tried_again() {
    let bench = bench(&["hgl_spec"], "");
    let forge = bench.adaptor(Some("the forge is closed")).await;
    bench.world.own("hgl_spec", Some(OWN));
    let syncer = bench.syncer();
    all(&syncer).await.unwrap();
    let (_, detail, _) = stand(&syncer, "hgl_spec");
    assert!(
        detail.contains(OWN) && detail.contains("the forge is closed"),
        "{detail}"
    );
    forge.stop().await.unwrap();
    let _forge = bench.adaptor(None).await;
    bench.clock.advance(Duration::minutes(1));
    assert_eq!(syncer.pass().await, None);
    assert_eq!(bench.issues.all().len(), 1);
}

// --- The tap -----------------------------------------------------------------------------

#[tokio::test]
async fn the_tap_comes_to_the_forge_and_only_forward() {
    let bench = bench(&[TAP], "");
    let _forge = bench.adaptor(None).await;
    bench.world.first(TAP, OWN);
    let syncer = bench.syncer();
    all(&syncer).await;
    assert_eq!(bench.world.synced(), [TAP]);
    assert_eq!(bench.world.main(TAP), OWN);
    all(&syncer).await;
    assert!(bench.world.synced().is_empty());

    // The forge's has a commit of its own.
    let next = "f".repeat(40);
    bench.world.first(TAP, &next);
    bench.world.own(TAP, Some(OWN));
    assert_eq!(all(&syncer).await, None);
    assert!(bench.world.synced().is_empty());
    let (level, detail, _) = stand(&syncer, TAP);
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("The forge's main holds"), "{detail}");
    assert_eq!(bench.issues.all()[0]["repo"], TAP);
}

// --- The limit and the settings ----------------------------------------------------------

#[tokio::test]
async fn a_failure_is_tried_until_the_limit_and_then_left_to_the_next_one() {
    let settings = "retry_every = \"10m\"\nretry_for = \"25m\"";
    let bench = bench(&["hgraph"], settings);
    bench.world.down_for("hgraph", Some("no \u{1b}route"));
    let syncer = bench.syncer();
    let mut next = all(&syncer).await;
    let mut waits = Vec::new();
    while let Some(at) = next {
        waits.push((at - bench.now()).num_minutes());
        let (level, detail, _) = stand(&syncer, "hgraph");
        assert!(level == Level::Ok && detail.contains(&format!("tries: {}", waits.len())));
        bench.clock.set(at);
        next = syncer.pass().await;
    }
    assert_eq!(waits, [10, 10, 5]);
    let (level, detail, command) = stand(&syncer, "hgraph");
    assert_eq!(level, Level::Warn);
    assert!(
        detail.contains("until the limit") && !detail.contains('\u{1b}'),
        "{detail}"
    );
    assert_eq!(command.unwrap(), "hgl-ai release sync hgraph");
    // Asked for again, it has a new limit.
    syncer.ask("hgraph").unwrap();
    assert!(syncer.pass().await.is_some());
    bench.world.down_for("hgraph", None);
    syncer.ask("hgraph").unwrap();
    assert_eq!(syncer.pass().await, None);
    assert_eq!(bench.world.synced(), ["hgraph"]);
}

#[tokio::test]
async fn the_settings_are_read_again_and_a_bad_one_changes_nothing() {
    let bench = bench(&["hgraph", "hgl_spec"], "");
    let syncer = bench.syncer();
    let settings = || syncer.checks().swap_remove(0);
    let good = settings();
    assert!(good.level == Level::Ok && good.detail.contains("syncs hgraph, hgl_spec; of the list"));
    for (serves, more, why) in [
        (&["elsewhere"][..], "", "not in the release list"),
        (&["hgraph", "hgraph"], "", "twice"),
        (&["hgraph"], "retry_for = \"0s\"", "retry_for"),
        (&["hgraph"], "committer = \"nobody\"", "committer"),
        (&["hgraph"], "every = 1", "unknown field"),
    ] {
        bench.sync_settings(serves, more);
        let check = settings();
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains(why), "{}", check.detail);
        assert!(check.detail.contains("syncs hgraph, hgl_spec;"));
    }
    bench.sync_settings(&["hgl_spec"], "");
    all(&syncer).await;
    assert_eq!(bench.world.synced(), ["hgl_spec"]);
    let e = syncer.ask("hgraph").unwrap_err();
    assert!(e.contains("does not name it"), "{e}");
    assert!(syncer.ask("elsewhere").unwrap_err().contains("not in the"));
    // Without the table nothing is synced.
    std::fs::write(bench.file(), "[release]\n").unwrap();
    all(&syncer).await;
    assert!(bench.world.synced().is_empty() && syncer.checks().len() == 1);
}

// --- The service -------------------------------------------------------------------------

#[tokio::test]
async fn the_service_syncs_at_its_start_on_the_tick_and_when_it_is_asked() {
    let bench = bench(&["hgraph", "hgl_spec"], "");
    let hub = std::sync::Arc::new(bench.unit());
    let mut running = service::start(hub, bench.preparer(), bench.syncer(), bench.installed())
        .await
        .unwrap();
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    bench.world.until_synced(&["hgraph", "hgl_spec"]).await;
    let in_sync = async |repo: &str| {
        let checks = status::synced(&operator, wait).await.unwrap();
        let name = format!("sync-{repo}");
        let check = checks.iter().find(|c| c.name == name).unwrap();
        let main = format!("in sync with {}", bench.world.main(repo));
        assert!(check.detail.starts_with(&main), "{}", check.detail);
    };
    in_sync("hgraph").await;
    // Its check of the installed list is among them: this host file names none.
    let checks = status::synced(&operator, wait).await.unwrap();
    let list = checks.iter().find(|c| c.name == "list").unwrap();
    assert_eq!(list.level, Level::Warn);

    // A tick of another schedule, one that is too old, and the sync's own.
    bench.world.land("hgraph", "Second (#2)", &[]);
    let scheduler = bench.bus.connect("scheduler");
    for (schedule, minutes) in [("watch", 5), ("github-sync", -1), ("github-sync", 5)] {
        let now = bench.now();
        let body = json!({
            "schedule": schedule, "seq": 3, "due": utc_stamp(now - Duration::hours(1)),
            "not_after": utc_stamp(now + Duration::minutes(minutes)),
        });
        let id = format!("tick-{schedule}-{minutes}");
        let event = Draft::new("evt.scheduler.tick", body).id(&id);
        scheduler.publish(event).await.unwrap();
        let done = running.wait(|s| s.handled.iter().any(|h| h.1 == id)).await;
        assert_eq!(done.handled.last().unwrap().2, Handled::Done);
        if minutes < 0 {
            assert!(bench.world.synced().is_empty());
        }
    }
    bench.world.until_synced(&["hgraph"]).await;
    in_sync("hgraph").await;

    bench.world.land("hgl_spec", "Second (#2)", &[]);
    let done = command::sync(&operator, "hgl_spec", wait).await.unwrap();
    assert!(done.text.starts_with("hgl_spec: the sync has started"));
    bench.world.until_synced(&["hgl_spec"]).await;
    in_sync("hgl_spec").await;
    let refused = command::sync(&operator, "hgl_core", wait).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("does not sync hgl_core"), "{refused}");
}
