//! Preparing a release on the kit's hub in memory, with a scripted forge and GitHub. Time
//! is the scripted clock's, and nothing here starts a program.
use chrono::Duration;
use futures::StreamExt as _;
use hgl_ai_kit::{
    Answer, Ctx as ServiceCtx, Draft, Handled, Hub, Reply, Time, Unit as _,
    clock::utc_stamp,
    command::Ctx,
    hub::{HubError, is_head},
    way::{Level, State as Said},
};
use hgl_ai_release::{
    List,
    command::{self, Cmd},
    list::Scheme,
    prepare::Started,
    service::Release,
    status,
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
#[path = "support/world.rs"]
mod world;
use world::{Bench, step};

const PIN: &str = "0123456789abcdef0123456789abcdef01234567";
const RUN: &str = "doc.release.run.hgraph";

fn days_ago(bench: &Bench, days: i64) -> Time {
    bench.now() - Duration::days(days)
}

/// hgraph with 0.9.41 out for `days`, and one landing since.
fn hgraph(bench: &Bench, days: i64) -> String {
    let world = &bench.world;
    world.land("hgraph", "Older (#1)", &[]);
    let last = world.land("hgraph", "Old (#2)", &[]);
    world.publish("hgraph", "0.9.40", &last, days_ago(bench, days + 1));
    world.publish("hgraph", "0.9.41", &last, days_ago(bench, days));
    world.land("hgraph", "Keep the order (#3)", &[])
}

fn cargo(version: &str) -> String {
    format!("[workspace.package]\nversion = \"{version}\"\n")
}

/// hgl-compiler with 2026.12.3 out, which needs hgraph 0.9.41, and one landing since.
fn compiler(bench: &Bench) {
    let world = &bench.world;
    let files = [
        ("Cargo.toml", &*cargo("2026.12.3")),
        ("HGRAPH_TAG", "0.9.41\n"),
    ];
    let last = world.land("hgl-compiler", "Release 2026.12.3 (#10)", &files);
    world.publish("hgl-compiler", "2026.12.3", &last, days_ago(bench, 3));
    world.land("hgl-compiler", "Fold a constant (#11)", &[]);
    world.land("hgraph", "Old (#2)", &[]);
    world.forge_tag("hgraph", "0.9.41");
}

/// The landing of a version of hgl-compiler with its note.
fn land_compiler(bench: &Bench, version: &str) -> String {
    let note = format!("docs/releases/{version}.md");
    let files = [("Cargo.toml", &*cargo(version)), (&note, "What is new.\n")];
    let subject = format!("Release {version} (#12)");
    bench.world.land("hgl-compiler", &subject, &files)
}

/// The operator ended the run.
fn withdrawn(bench: &Bench, run: &mut Value) {
    run["state"] = json!("withdrawn");
    run["ended_at"] = json!(utc_stamp(bench.now()));
}

// --- What is new, the version and the cut ----------------------------------------------

#[tokio::test]
async fn a_tag_release_is_cut_at_main_and_noted_by_its_headlines() {
    let bench = Bench::new();
    let first = hgraph(&bench, 1);
    let second = bench.world.land("hgraph", "Merge pull request #4", &[]);
    bench.world.title("hgraph", 4, "Read a \u{1b}[2Jlong\nkey");
    let third = bench.world.land("hgraph", "By hand", &[]);
    let run = bench.prepare("hgraph", "ask-1").await;
    assert_eq!(run["version"], "0.9.42");
    assert_eq!(run["commit"], json!(third));
    assert_eq!(run["since"]["tag"], "0.9.41");
    assert!(is_head(run["since"]["commit"].as_str().unwrap()));
    let title = run["changes"][1]["title"].as_str().unwrap().to_owned();
    assert!(!title.contains(['\u{1b}', '\n']), "{title:?}");
    assert_eq!(
        run["changes"],
        json!([
            { "commit": first, "pr": 3, "title": "Keep the order" },
            { "commit": second, "pr": 4, "title": title },
            { "commit": third, "title": "By hand" },
        ])
    );
    let note = format!("## 0.9.42\n\n- Keep the order\n- {title}\n- By hand\n");
    assert_eq!(run["note"], json!(note));
    // It needs nothing, and stays there: no setting says where it is proven.
    assert_eq!(run["needs"], json!([]));
    assert_eq!(step(&run, "version")["state"], "done");
    assert_eq!(step(&run, "needs")["state"], "done");
    assert_eq!(
        (&run["state"], &run["stop"]),
        (&json!("preparing"), &Value::Null)
    );
    assert!(bench.issues.all().is_empty());
}

#[tokio::test]
async fn a_sync_tag_must_still_be_on_the_starting_commit_before_the_first_pin() {
    let bench = Bench::new();
    let old = hgraph(&bench, 1);
    let at = days_ago(&bench, 1);
    bench.world.publish_sync("hgraph", "0.9.42", &old, at);
    bench.world.land("hgraph", "Next (#4)", &[]);
    let unit = bench.preparer();
    let started = unit.start("hgraph", "ask-1", None).await.unwrap();
    assert_eq!(started, Started::Yes);
    bench.world.move_tag("hgraph", "0.9.42", &"d".repeat(40));
    bench.preparer().advance_all().await;
    let run = bench.run("hgraph").await;
    assert_eq!(run["stop"]["command"], "hgl-ai release withdraw hgraph");
    let pin = bench.unit().doc_get("doc.release.base.hgraph").await;
    assert!(pin.unwrap().is_none());
}

#[tokio::test]
async fn a_saved_invalid_version_cannot_admit_an_older_cut() {
    let bench = Bench::new();
    compiler(&bench);
    let repo = "hgl-compiler";
    let _forge = bench.adaptor(None).await;
    let run = bench.prepare(repo, "ask-1").await;
    let last = run["since"]["commit"].as_str().unwrap();
    let at = days_ago(&bench, 3);
    bench.world.publish(repo, "2026.12.03", last, at);
    let alias = |r: &mut Value| r["since"]["tag"] = json!("2026.12.03");
    bench.change(repo, alias).await;
    land_compiler(&bench, "2026.12.2");
    bench.preparer().advance_all().await;
    let run = bench.run(repo).await;
    assert!(run["commit"].is_null());
    assert_eq!(
        run["stop"]["command"],
        "hgl-ai release withdraw hgl-compiler"
    );
}

/// v2 tagged a commit that only GitHub has. Its tree is a landing's.
#[tokio::test]
async fn a_tag_on_a_sync_commit_stands_for_the_landing_with_its_tree() {
    let bench = Bench::new();
    let new = hgraph(&bench, 1);
    let old = bench.world.land("hgl_std", "Old (#1)", &[("hgl.toml", "")]);
    let at = days_ago(&bench, 1);
    bench.world.publish_sync("hgraph", "0.9.42", &new, at);
    let why = bench.refused("hgraph", None).await;
    assert_eq!(why, "nothing is new in hgraph since 0.9.42");
    let next = bench.world.land("hgraph", "Newer (#5)", &[]);
    let run = bench.prepare("hgraph", "ask-1").await;
    assert_eq!(run["changes"].as_array().unwrap().len(), 1);
    assert_eq!(run["changes"][0]["commit"], json!(next));

    // A revert has the tree of an earlier landing. The parent of the tag's commit says which
    // of the two was released; without one that is not guessed, and no row is taken away.
    bench.world.land("hgraph", "Revert \"Newer\" (#6)", &[]);
    bench.world.like("hgraph", &new);
    let start = async |id: &str| {
        bench.change("hgraph", |run| withdrawn(&bench, run)).await;
        bench.preparer().start("hgraph", id, None).await
    };
    let error = format!("{:#}", start("ask-2").await.unwrap_err());
    assert!(
        error.contains("2 landings") && error.contains(&new),
        "{error}"
    );
    bench.world.parents("hgraph", "0.9.42", &["0", &new]);
    start("ask-3").await.unwrap();
    let run = bench.run("hgraph").await;
    assert_eq!(run["changes"].as_array().unwrap().len(), 2);
    // GitHub had the older one, and got the revert: that is out, and nothing is new.
    let revert = run["changes"][1]["commit"].as_str().unwrap();
    bench.world.parents("hgraph", "0.9.42", &[&new, revert]);
    bench.change("hgraph", |run| withdrawn(&bench, run)).await;
    let why = bench.refused("hgraph", None).await;
    assert_eq!(why, "nothing is new in hgraph since 0.9.42");
    // The commit that GitHub had before alone does not say which of the two it got.
    bench.world.parents("hgraph", "0.9.42", &[&new]);
    let error = bench.preparer().start("hgraph", "ask-4", None).await;
    assert!(format!("{:#}", error.unwrap_err()).contains("2 landings"));

    // One whose commit and tree the forge never had is no place to count from.
    bench.world.publish_sync("hgl_std", "2026.12.1", &old, at);
    let elsewhere = Bench::new();
    elsewhere.world.land("hgl_std", "Other", &[]);
    let other = elsewhere.world.land("hgl_std", "Another", &[]);
    elsewhere.world.publish("hgl_std", "2026.12.1", &other, at);
    elsewhere.world.forget("hgl_std", &other);
    let error = elsewhere.preparer().start("hgl_std", "ask", None).await;
    let error = format!("{:#}", error.unwrap_err());
    assert!(error.contains("never had"), "{error}");
}

#[tokio::test]
async fn what_the_operator_cannot_start() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    for (repo, version, why) in [
        ("elsewhere", None, "not in the release list"),
        ("hgl_spec", None, "only synced"),
        ("hgraph", Some("0.9.40"), "0.9.40 was used before"),
        (
            "hgraph",
            Some("0.9.39"),
            "no version of hgraph after 0.9.41",
        ),
        ("hgraph", Some("0.9.42-rc1"), "no version of hgraph after"),
    ] {
        let got = bench.refused(repo, version).await;
        assert!(got.contains(why), "{got}");
    }
    let named = bench
        .preparer()
        .start("hgraph", "ask-1", Some("0.10.0"))
        .await;
    assert_eq!(named.unwrap(), Started::Yes);
    assert_eq!(bench.run("hgraph").await["version"], "0.10.0");
    let got = bench.refused("hgraph", None).await;
    assert!(got.contains("a run that is not over: preparing"), "{got}");
    // The same request, given again, is the run that it started.
    let again = bench
        .preparer()
        .start("hgraph", "ask-1", Some("0.10.0"))
        .await;
    assert_eq!(again.unwrap(), Started::Yes);
    assert_eq!(bench.bus.writes().len(), 1);
}

#[tokio::test]
async fn a_first_release_has_no_since() {
    let bench = Bench::new();
    bench.world.land("hgraph", "First", &[]);
    let error = bench.preparer().start("hgraph", "ask", None).await;
    let error = error.unwrap_err().to_string();
    assert!(error.contains("name the version"), "{error}");
    let named = bench.preparer().start("hgraph", "ask", Some("0.1.0")).await;
    assert_eq!(named.unwrap(), Started::Yes);
    let run = bench.run("hgraph").await;
    assert_eq!(
        (&run["version"], &run["since"]),
        (&json!("0.1.0"), &Value::Null)
    );

    // The calendar has a first number, and the cut names a compiler that is out.
    let files = [("hgl.toml", "[library]\ncompiler = \"2026.12.3\"\n")];
    bench.world.land("hgl_std", "First", &files);
    bench.world.forge_tag("hgl-compiler", "2026.12.3");
    bench.world.land("hgl-compiler", "First", &[]);
    let run = bench.prepare("hgl_std", "ask-2").await;
    assert_eq!(run["version"], "2026.12.1");
    let need =
        json!({ "repo": "hgl-compiler", "names": "release", "value": "2026.12.3", "met": true });
    assert_eq!(run["needs"], json!([need]));
}

#[tokio::test]
async fn an_abandoned_number_is_never_used_again_and_was_never_released() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let cut = bench.prepare("hgraph", "ask-1").await["commit"].clone();
    // Its tag went out before it was given up.
    let at = bench.now();
    bench
        .world
        .publish("hgraph", "0.9.42", cut.as_str().unwrap(), at);
    let stamp = utc_stamp(at);
    bench
        .change("hgraph", |run| {
            run["state"] = json!("abandoned");
            run["ended_at"] = json!(stamp);
            run["abandoned"] = json!([{ "version": "0.9.42", "at": stamp }]);
        })
        .await;
    let used = bench.refused("hgraph", Some("0.9.42")).await;
    assert_eq!(used, "0.9.42 was used before");
    let run = bench.prepare("hgraph", "ask-2").await;
    assert_eq!(
        (&run["version"], &run["since"]["tag"]),
        (&json!("0.9.43"), &json!("0.9.41"))
    );
    assert_eq!(run["commit"], cut);
    assert_eq!(run["abandoned"][0]["version"], "0.9.42");
}

#[tokio::test]
async fn a_version_that_has_not_landed_is_asked_for_once_and_waited_for() {
    let bench = Bench::new();
    compiler(&bench);
    bench.world.title("hgl-compiler", 11, "unused");
    let _forge = bench.adaptor(None).await;
    let run = bench.prepare("hgl-compiler", "tick-1").await;
    assert_eq!(
        (&run["version"], &run["issue"]),
        (&json!("2026.12.4"), &json!(800))
    );
    assert_eq!((&run["commit"], &run["note"]), (&Value::Null, &Value::Null));
    assert_eq!(step(&run, "version")["state"], "open");
    let issue = &bench.issues.all()[0];
    assert_eq!(
        issue["title"],
        "Release 2026.12.4: land the version and its note"
    );
    assert_eq!(issue["repo"], "hgl-compiler");
    let body = issue["body"].as_str().unwrap();
    for part in [
        "2026.12.4 in `Cargo.toml`, and the release note `docs/releases/2026.12.4.md`",
        "New since 2026.12.3:\n\n- Fold a constant (#11)\n",
        "hgl-ai release withdraw hgl-compiler",
    ] {
        assert!(body.contains(part), "{part}: {body}");
    }

    // The number without its note is not whole; nothing is asked again.
    let number = [("Cargo.toml", &*cargo("2026.12.4"))];
    bench.world.land("hgl-compiler", "Number (#13)", &number);
    bench.preparer().advance_all().await;
    assert_eq!(bench.run("hgl-compiler").await["commit"], Value::Null);
    let landed = land_compiler(&bench, "2026.12.4");
    bench.world.land("hgl-compiler", "After it (#14)", &[]);
    bench.preparer().advance_all().await;
    let run = bench.run("hgl-compiler").await;
    // The cut is that landing, and what came after it waits for the next release.
    assert_eq!(run["commit"], json!(landed));
    assert_eq!(run["note"], "What is new.\n");
    let prs: Vec<_> = run["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["pr"])
        .collect();
    assert_eq!(prs, [11, 13, 12]);
    let step = step(&run, "version");
    assert_eq!(
        (&step["state"], &step["found"]),
        (&json!("done"), &Value::Null)
    );
    assert_eq!(run["needs"][0]["met"], true);
    assert_eq!(bench.issues.all().len(), 1);
}

#[tokio::test]
async fn a_version_that_is_on_main_is_found_and_not_asked_for() {
    let bench = Bench::new();
    compiler(&bench);
    let landed = land_compiler(&bench, "2026.12.7");
    let got = bench.refused("hgl-compiler", Some("2026.12.8")).await;
    assert_eq!(got, "main of hgl-compiler already holds 2026.12.7");
    let run = bench.prepare("hgl-compiler", "tick-1").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.7"), &json!(landed))
    );
    assert_eq!(step(&run, "version")["found"], true);
    assert_eq!(run["issue"], Value::Null);
    assert!(bench.issues.all().is_empty());
}

/// What landed after the version is not in the release: it does not count for its size.
#[tokio::test]
async fn landings_after_a_version_that_is_on_main_are_not_counted() {
    let bench = Bench::new();
    compiler(&bench);
    let landed = land_compiler(&bench, "2026.12.7");
    let first = bench.prepare("hgl-compiler", "tick-1").await;
    let count = first["changes"].as_array().unwrap().len();
    for n in 0..5 {
        let subject = format!("Later (#{})", 90 + n);
        bench.world.land("hgl-compiler", &subject, &[]);
    }
    bench
        .change("hgl-compiler", |run| withdrawn(&bench, run))
        .await;
    bench.settings(&format!("max_changes = {count}"));
    let run = bench.prepare("hgl-compiler", "tick-2").await;
    assert_eq!(run["commit"], json!(landed));
    assert_eq!(run["changes"], first["changes"]);
}

#[tokio::test]
async fn the_number_that_lands_is_the_one_released() {
    let bench = Bench::new();
    compiler(&bench);
    let _forge = bench.adaptor(None).await;
    bench.prepare("hgl-compiler", "tick-1").await;
    // An older number is none, and another free one will do.
    land_compiler(&bench, "2026.12.2");
    bench.preparer().advance_all().await;
    assert_eq!(bench.run("hgl-compiler").await["commit"], Value::Null);
    let landed = land_compiler(&bench, "2026.12.9");
    bench.preparer().advance_all().await;
    let run = bench.run("hgl-compiler").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.9"), &json!(landed))
    );
}

/// Every file of the list has to hold the number, also where one cannot be read.
#[tokio::test]
async fn a_version_is_landed_once_each_of_its_files_has_it() {
    let list = r#"
[[release]]
repo = "demo"
[release.version]
source = "cargo-workspace"
scheme = "semver"
tag = "v{version}"
sources = [
  { kind = "cargo-workspace", path = "Cargo.toml" },
  { kind = "cargo-lock", path = "Cargo.lock", packages = ["demo", "demo-cli"] },
  { kind = "toml-key", path = "versions.toml", key = "demo" },
]
[release.trigger]
kind = "none"
timeout = "10m"
"#;
    let bench = Bench::of(List::parse(list, "demo").unwrap());
    let lock = |cli: &str| {
        let of =
            |name: &str, v: &str| format!("[[package]]\nname = \"{name}\"\nversion = \"{v}\"\n");
        of("demo", "1.2.4") + &of("demo-cli", cli)
    };
    let old = bench
        .world
        .land("demo", "Release", &[("Cargo.toml", &cargo("1.2.3"))]);
    bench.world.publish("demo", "v1.2.3", &old, bench.now());
    bench
        .world
        .land("demo", "One file", &[("Cargo.toml", &cargo("1.2.4"))]);
    let _forge = bench.adaptor(None).await;
    for files in [
        [
            ("Cargo.lock", lock("1.2.3")),
            ("versions.toml", "demo = \"1.2.4\"".into()),
        ],
        [
            ("Cargo.lock", lock("1.2.4")),
            ("versions.toml", "demo = 1".into()),
        ],
    ] {
        let files = files.each_ref().map(|(path, text)| (*path, text.as_str()));
        bench.world.land("demo", "Not whole", &files);
    }
    let run = bench.prepare("demo", "tick-1").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("1.2.4"), &Value::Null)
    );
    let body = bench.issues.all()[0]["body"].as_str().unwrap().to_owned();
    let files = "1.2.4 in `Cargo.toml`; `Cargo.lock`, for the 2 workspace packages; \
                 `versions.toml`, key `demo`. That";
    assert!(body.contains(files), "{body}");
    let whole = bench
        .world
        .land("demo", "Whole", &[("versions.toml", "demo = \"1.2.4\"")]);
    bench.world.land("demo", "Later", &[]);
    bench.preparer().advance_all().await;
    assert_eq!(bench.run("demo").await["commit"], json!(whole));
}

/// The plugin: `main` holds the number that comes next, and the cut is the commit before
/// the landing that raises it.
#[tokio::test]
async fn a_release_before_its_version_landing_is_cut_at_the_commit_before() {
    let bench = Bench::new();
    let world = &bench.world;
    let repo = "hgl_jetbrains_plugin";
    let number = |v: &str| format!("org.gradle.caching=true\npluginVersion = {v}\n");
    let pin = format!("{PIN}\n");
    let files = [
        ("gradle.properties", &*number("2026.12.1")),
        ("tools/test-compiler.pin", &pin),
    ];
    let last = world.land(repo, "Old (#1)", &files);
    world.publish(repo, "2026.12.1", &last, days_ago(&bench, 1));
    world.push("hgl-compiler", PIN);
    world.land(
        repo,
        "Next (#2)",
        &[("gradle.properties", &number("2026.12.2"))],
    );
    // The landing that raised the number is behind the last release, and is not new alone.
    let why = bench.refused(repo, None).await;
    assert!(why.contains("nothing is new"), "{why}");
    let noted = [("docs/release-notes/2026.12.2.md", "Draft\n")];
    let cut = world.land(repo, "Colour a keyword (#3)", &noted);

    let _forge = bench.adaptor(None).await;
    let run = bench.prepare(repo, "tick-1").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.2"), &Value::Null)
    );
    let body = bench.issues.all()[0]["body"].as_str().unwrap().to_owned();
    assert!(
        body.contains("The commit just before it is released as 2026.12.2."),
        "{body}"
    );

    world.land(
        repo,
        "Next (#4)",
        &[("gradle.properties", &number("2026.12.3"))],
    );
    world.land(repo, "More (#5)", &[]);
    bench.preparer().advance_all().await;
    let run = bench.run(repo).await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.2"), &json!(cut))
    );
    assert_eq!(run["note"], "Draft\n");
    let need = json!({ "repo": "hgl-compiler", "names": "commit", "value": PIN, "met": true });
    assert_eq!(run["needs"], json!([need]));
    assert_eq!(run["changes"].as_array().unwrap().len(), 2);
}

/// Where the number was only corrected, the note of the first one went with it.
#[tokio::test]
async fn a_number_that_was_corrected_is_no_release_before_its_landing() {
    let bench = Bench::new();
    let world = &bench.world;
    let repo = "hgl_jetbrains_plugin";
    let number = |v: &str| format!("pluginVersion={v}\n");
    let last = world.land(repo, "Old", &[("gradle.properties", &number("2026.12.1"))]);
    world.publish(repo, "2026.12.1", &last, bench.now());
    world.land(repo, "Next", &[("gradle.properties", &number("2026.12.2"))]);
    world.land(
        repo,
        "Corrected",
        &[("gradle.properties", &number("2026.12.5"))],
    );
    let _forge = bench.adaptor(None).await;
    let run = bench.prepare(repo, "tick-1").await;
    assert_eq!(
        (&run["version"], &run["commit"]),
        (&json!("2026.12.5"), &Value::Null)
    );
}

// --- When a run starts -------------------------------------------------------------------

/// Start what is due, and whether hgraph then has the run of that tick.
async fn tick(bench: &Bench, id: &str) -> bool {
    assert_eq!(bench.preparer().start_due(id).await, [""; 0]);
    let doc = bench.unit().doc_get(RUN).await.unwrap();
    doc.is_some_and(|doc| doc.value["id"] == id)
}

fn only_hgraph(bench: &Bench, more: &str) {
    let text = format!("[release.prepare]\nserves = [\"hgraph\"]\n{more}\n");
    std::fs::write(bench.file(), text).unwrap();
}

#[tokio::test]
async fn a_release_is_due_once_its_days_have_passed_and_something_is_new() {
    let bench = Bench::new();
    only_hgraph(&bench, "");
    let new = hgraph(&bench, 5);
    assert!(!tick(&bench, "tick-1").await);
    bench.pass(1);
    assert!(!tick(&bench, "tick-2").await);
    bench.pass(1);
    assert!(tick(&bench, "tick-3").await);
    // One that is not over holds the next one back.
    bench.pass(30);
    assert!(!tick(&bench, "tick-4").await);

    let quiet = Bench::new();
    only_hgraph(&quiet, "");
    hgraph(&quiet, 30);
    let out = days_ago(&quiet, 20);
    quiet.world.publish("hgraph", "0.9.42", &new, out);
    assert!(!tick(&quiet, "tick-1").await);
}

/// The architect on hgl-ai#4351: nobody is asked again the day after a "not now".
#[tokio::test]
async fn after_not_now_or_a_withdrawal_the_days_count_from_there() {
    for (state, counts) in [
        ("declined", true),
        ("withdrawn", true),
        ("abandoned", false),
    ] {
        let bench = Bench::new();
        only_hgraph(&bench, "");
        hgraph(&bench, 30);
        assert!(tick(&bench, "tick-1").await);
        let stamp = utc_stamp(bench.now());
        bench
            .change("hgraph", |run| {
                run["state"] = json!(state);
                run["ended_at"] = json!(stamp);
                match state {
                    "abandoned" => {
                        run["abandoned"] = json!([{ "version": "0.9.42", "at": stamp }]);
                    }
                    "declined" => {
                        run["question"] = json!({
                            "id": "q-0123abcd", "version": "0.9.42", "commit": run["commit"],
                            "stored_at": stamp,
                        });
                        run["answer"] = json!({ "id": "a-1", "choice": "not_now", "at": stamp });
                    }
                    _ => {}
                }
            })
            .await;
        bench.pass(1);
        assert_eq!(tick(&bench, "tick-2").await, !counts, "{state}");
        if counts {
            bench.pass(5);
            assert!(!tick(&bench, "tick-3").await, "{state}");
            // The operator does not wait for it.
            let other = bench.preparer().start("hgraph", "ask", None).await;
            assert_eq!(other.unwrap(), Started::Yes);
            bench
                .change("hgraph", |run| {
                    run["state"] = json!("withdrawn");
                    run["ended_at"] = json!(stamp);
                })
                .await;
            bench.pass(1);
            assert!(tick(&bench, "tick-4").await, "{state}");
        }
    }
}

#[tokio::test]
async fn a_release_follows_the_one_that_the_list_names_and_each_once() {
    let bench = Bench::new();
    compiler(&bench);
    let _forge = bench.adaptor(None).await;
    let follow = |id: &'static str| {
        let bench = &bench;
        async move {
            let unit = bench.preparer();
            let failed = unit.start_after("hgraph", id, bench.now()).await;
            assert_eq!(failed, [""; 0]);
            let doc = bench.unit().doc_get("doc.release.run.hgl-compiler").await;
            doc.unwrap().is_some_and(|doc| doc.value["id"] == id)
        }
    };
    // hgl_std follows hgl-compiler, which is not what came out.
    assert!(follow("out-1").await);
    let keys = bench.unit().doc_keys("doc.release.run.").await.unwrap();
    assert_eq!(keys, ["doc.release.run.hgl-compiler"]);
    bench.pass(1);
    let end = |stamp: String| {
        bench.change("hgl-compiler", move |run| {
            run["state"] = json!("withdrawn");
            run["ended_at"] = json!(stamp);
        })
    };
    end(utc_stamp(bench.now())).await;
    // The same event again, or a release from before that end, starts nothing.
    assert!(!follow("out-2").await);
    bench.pass(1);
    assert!(follow("out-3").await);
}

/// The tick starts what an event did not, from the document of the release before.
#[tokio::test]
async fn a_tick_starts_the_follower_of_a_release_that_is_out() {
    let bench = Bench::new();
    compiler(&bench);
    hgraph(&bench, 1);
    let _forge = bench.adaptor(None).await;
    let unit = bench.preparer();
    let failed = unit.start_due("tick-1").await;
    // The two repositories that the forge does not have here.
    assert_eq!(failed.len(), 1, "{failed:?}");
    let run = bench.unit().doc_get("doc.release.run.hgl-compiler").await;
    assert!(run.unwrap().is_none());

    bench.prepare("hgraph", "ask-1").await;
    bench.pass(1);
    let stamp = utc_stamp(bench.now());
    bench
        .change("hgraph", |run| {
            run["state"] = json!("published");
            run["ended_at"] = json!(stamp);
        })
        .await;
    unit.start_due("tick-2").await;
    assert_eq!(bench.run("hgl-compiler").await["id"], "tick-2");
}

// --- What it needs first -----------------------------------------------------------------

#[tokio::test]
async fn a_cut_waits_for_each_thing_that_it_needs() {
    let bench = Bench::new();
    compiler(&bench);
    let world = &bench.world;
    world.land(
        "hgl-compiler",
        "Raise hgraph (#15)",
        &[("HGRAPH_TAG", "0.9.42\n")],
    );
    land_compiler(&bench, "2026.12.4");
    let url = Some("https://github.example/some/hgl_spec.git");
    world.pin("hgl-compiler", "spec", url, PIN);
    let other = Some("https://github.example/other/zlib");
    world.pin("hgl-compiler", "zlib", other, PIN);
    world.land("hgl_spec", "Older", &[]);
    let run = bench.prepare("hgl-compiler", "tick-1").await;
    let needs = |release: bool, spec: bool| {
        json!([
            { "repo": "hgraph", "names": "release", "value": "0.9.42", "met": release },
            { "repo": "hgl_spec", "names": "commit", "value": PIN, "met": spec },
        ])
    };
    assert_eq!(run["needs"], needs(false, false));
    assert_eq!(step(&run, "needs")["state"], "open");
    // `status` has the way to each of them.
    let shown = status::status(&bench.bus.connect("operator"), &bench.list, &Ok(Vec::new())).await;
    let text = shown.unwrap().text;
    assert!(text.contains("hgl-ai release prepare hgraph"), "{text}");
    assert!(text.contains("hgl-ai release sync hgl_spec"), "{text}");
    // Nothing moved: nothing is written.
    let writes = bench.bus.writes().len();
    bench.preparer().advance_all().await;
    assert_eq!(bench.bus.writes().len(), writes);

    world.push("hgl_spec", PIN);
    bench.preparer().advance_all().await;
    assert_eq!(bench.run("hgl-compiler").await["needs"], needs(false, true));
    world.forge_tag("hgraph", "0.9.42");
    bench.preparer().advance_all().await;
    let run = bench.run("hgl-compiler").await;
    assert_eq!(run["needs"], needs(true, true));
    assert_eq!(step(&run, "needs")["state"], "done");
}

#[tokio::test]
async fn a_cut_that_names_nothing_stops_at_once() {
    for (named, url, why) in [
        (
            "main\n",
            Some("x/hgl_spec"),
            "HGRAPH_TAG at the cut names no release of hgraph",
        ),
        ("0.9.41\n", None, "has no URL in .gitmodules"),
    ] {
        let bench = Bench::new();
        compiler(&bench);
        bench
            .world
            .land("hgl-compiler", "Name", &[("HGRAPH_TAG", named)]);
        land_compiler(&bench, "2026.12.4");
        bench.world.pin("hgl-compiler", "spec", url, PIN);
        let run = bench.prepare("hgl-compiler", "tick-1").await;
        let stop = &run["stop"];
        assert_eq!(stop["step"], "needs");
        assert!(stop["reason"].as_str().unwrap().contains(why), "{stop}");
        assert_eq!(stop["command"], "hgl-ai release withdraw hgl-compiler");
        // A run that stopped goes on by a command only.
        let writes = bench.bus.writes().len();
        bench.preparer().advance_all().await;
        assert_eq!(bench.bus.writes().len(), writes);
    }
}

// --- Going on ----------------------------------------------------------------------------

/// Another HGRAPH_TAG alone does not help: the cut is where the version landed. The stops say
/// that a new version has to land, and that one is cut with the mend.
#[tokio::test]
async fn a_need_that_never_comes_is_mended_by_a_new_version() {
    for (named, unmet) in [("0.9.42\n", true), ("main\n", false)] {
        let bench = Bench::new();
        compiler(&bench);
        let land = |subject: &str, value: &str| {
            let world = &bench.world;
            world.land("hgl-compiler", subject, &[("HGRAPH_TAG", value)]);
        };
        land("Name one that never comes", named);
        land_compiler(&bench, "2026.12.4");
        let run = bench.prepare("hgl-compiler", "ask-1").await;
        let operator = bench.bus.connect("operator");
        let shown = status::status(&operator, &bench.list, &Ok(Vec::new())).await;
        let text = shown.unwrap().text;
        let says = "a landing that sets a new version in Cargo.toml";
        assert!(text.contains(says), "{text}");
        assert_eq!(run["stop"].is_null(), unmet, "{run}");

        land("Name one that is there", "0.9.41\n");
        let again = async |ask: &str| {
            let end = |run: &mut Value| {
                withdrawn(&bench, run);
                run.as_object_mut().unwrap().remove("stop");
            };
            bench.change("hgl-compiler", end).await;
            bench.prepare("hgl-compiler", ask).await
        };
        let same = again("ask-2").await;
        assert_eq!(same["commit"], run["commit"]);
        let new = land_compiler(&bench, "2026.12.5");
        let next = again("ask-3").await;
        assert_eq!(next["commit"], json!(new));
        assert_eq!(step(&next, "needs")["state"], "done", "{next}");
    }
}

/// The run of hgl-compiler from its start to what it needs, with the hub going away at each
/// of its writes in turn, and a new start of the unit after that.
#[tokio::test]
async fn a_run_that_is_stopped_after_any_step_goes_on_and_does_nothing_twice() {
    const KEY: &str = "doc.release.run.hgl-compiler";
    let whole = |cut: Option<usize>| async move {
        let bench = Bench::new();
        compiler(&bench);
        let _forge = bench.adaptor(None).await;
        if let Some(cut) = cut {
            bench.bus.cut(KEY, cut);
        }
        for round in 0..3 {
            match round {
                1 => drop(land_compiler(&bench, "2026.12.4")),
                2 => bench.world.forge_tag("hgraph", "0.9.42"),
                _ => {
                    let raise = [("HGRAPH_TAG", "0.9.42")];
                    bench.world.land("hgl-compiler", "Raise (#9)", &raise);
                }
            }
            // The second time is after the restart; without one it finds nothing to do.
            for _ in 0..2 {
                let unit = bench.preparer();
                if let Err(e) = unit.start("hgl-compiler", "tick-1", None).await {
                    assert!(e.is::<HubError>(), "{e:#}");
                }
                unit.advance_all().await;
            }
        }
        // Those of the run: the adaptor's kit keeps documents of its own.
        let writes = bench.bus.writes().into_iter().filter(|w| w.name == KEY);
        assert_eq!(bench.issues.all().len(), 1, "{cut:?}");
        (bench.run("hgl-compiler").await, writes.count())
    };
    let (expected, writes) = whole(None).await;
    assert_eq!(step(&expected, "needs")["state"], "done");
    assert!(writes >= 5, "{writes}");
    for cut in 0..writes {
        assert_eq!(whole(Some(cut)).await, (expected.clone(), writes), "{cut}");
    }
}

#[tokio::test]
async fn a_read_that_fails_is_tried_until_its_limit_and_then_the_run_stops() {
    let bench = Bench::new();
    compiler(&bench);
    bench.settings("retry_every = \"10m\"\nretry_for = \"25m\"");
    let unit = bench.preparer();
    unit.start("hgl-compiler", "tick-1", None).await.unwrap();
    bench
        .world
        .down(Some("no route\ntoken=ghp_abcdefghijklmnopqrstuvwxyz"));
    let start = bench.now();
    for (tries, wait) in [(1, 10), (2, 10), (3, 5)] {
        let next = unit.advance_all().await;
        assert_eq!(next, bench.now() + Duration::minutes(wait));
        let run = bench.run("hgl-compiler").await;
        let step = step(&run, "version");
        assert_eq!(
            (&step["state"], &step["tries"]),
            (&json!("open"), &json!(tries))
        );
        assert_eq!(step["until"], utc_stamp(start + Duration::minutes(25)));
        bench.clock.set(next);
    }
    unit.advance_all().await;
    let run = bench.run("hgl-compiler").await;
    assert_eq!(step(&run, "version")["state"], "stopped");
    let stop = &run["stop"];
    assert_eq!(stop["command"], "hgl-ai release again hgl-compiler");
    let reason = stop["reason"].as_str().unwrap();
    assert!(
        reason.contains("no route") && reason.contains("until the limit"),
        "{reason}"
    );
    assert!(
        !reason.contains("ghp_") && !reason.contains('\n'),
        "{reason}"
    );
}

#[tokio::test]
async fn a_step_that_goes_well_again_has_a_new_limit() {
    let bench = Bench::new();
    compiler(&bench);
    let refuses = bench.adaptor(Some("no such label")).await;
    let unit = bench.preparer();
    unit.start("hgl-compiler", "tick-1", None).await.unwrap();
    unit.advance_all().await;
    assert_eq!(
        step(&bench.run("hgl-compiler").await, "version")["tries"],
        1
    );
    refuses.stop().await.unwrap();
    bench.world.down(Some("no route"));
    unit.advance_all().await;
    assert_eq!(
        step(&bench.run("hgl-compiler").await, "version")["tries"],
        2
    );
    bench.world.down(None);
    let _forge = bench.adaptor(None).await;
    unit.advance_all().await;
    let run = bench.run("hgl-compiler").await;
    assert_eq!(run["issue"], 800);
    assert_eq!(step(&run, "version")["tries"], Value::Null);
}

#[tokio::test]
async fn a_title_that_the_run_has_is_not_read_again() {
    let bench = Bench::new();
    compiler(&bench);
    bench
        .world
        .land("hgl-compiler", "Merge pull request #16", &[]);
    bench.world.title("hgl-compiler", 16, "Ping @someone");
    let _forge = bench.adaptor(None).await;
    bench.prepare("hgl-compiler", "tick-1").await;
    let body = bench.issues.all()[0]["body"].to_string();
    assert!(!body.contains("@someone"), "{body}");
    land_compiler(&bench, "2026.12.4");
    bench.preparer().advance_all().await;
    assert_eq!(
        bench.run("hgl-compiler").await["changes"][1]["title"],
        "Ping @someone"
    );
    assert_eq!(bench.world.titles_read(), [16]);
}

// --- The settings ------------------------------------------------------------------------

#[tokio::test]
async fn the_settings_change_without_a_restart_and_a_bad_one_changes_nothing() {
    let bench = Bench::new();
    hgraph(&bench, 5);
    let unit = bench.preparer();
    let check = || unit.checks().remove(0);
    let good = "[release.prepare]\nserves = [\"hgraph\"]\n[release.prepare.every_days]\nhgraph = 5\n\
                [release.prepare.timeout]\nhgraph = \"200m\"\n";
    // A table that names nothing serves nothing.
    std::fs::write(bench.file(), "[release]\n").unwrap();
    assert!(
        check().detail.contains("prepares no repository"),
        "{:?}",
        check()
    );
    let why = unit.start("hgraph", "ask", None).await.unwrap();
    assert!(matches!(why, Started::No(why) if why.contains("does not release hgraph yet")));
    std::fs::write(bench.file(), good).unwrap();
    let line = check().detail;
    for part in [
        "prepares hgraph;",
        "hgraph 5, hgl-ai 7",
        "hgraph 200m, hgl-compiler 180m",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
    for (bad, why) in [
        ("[release.prepare", "cannot be read as TOML"),
        (
            "[release.prepare]\nserves = [\"elsewhere\"]\n",
            "elsewhere is not a released",
        ),
        ("[release.prepare]\nserve = []\n", "unknown field"),
        (
            "[release.prepare]\nretry_for = \"soon\"\n",
            "retry_for is not a duration",
        ),
        (
            "[release.prepare]\nlook_every = \"0s\"\n",
            "look_every is not a duration",
        ),
        (
            "[release.prepare]\nmax_title = 0\n",
            "max_title is not from 1 to 200",
        ),
        (
            "[release.prepare.every_days]\nhgraph = 0\n",
            "every_days.hgraph is not from",
        ),
        (
            "[release.prepare.every_days]\nhgl_std = 7\n",
            "does not prepare it by days",
        ),
        (
            "[release.prepare.timeout]\nhgraph = \"soon\"\n",
            "timeout.hgraph is not a duration",
        ),
        (
            "[release.prepare.gate]\nelsewhere = [\"linux-x86_64\"]\n",
            "gate.elsewhere: not a released",
        ),
        (
            "[release.prepare.gate]\nhgraph = [\"linux\"]\n",
            "gate.hgraph is not a list of platforms",
        ),
        (
            "[release.prepare.gate]\nhgraph = []\n",
            "gate.hgraph is not a list of platforms",
        ),
        (
            "[release.prepare]\nstatus_by = [\"\"]\n",
            "status_by is not a list of forge logins",
        ),
        (
            "[release.prepare]\nmax_issues = 0\n",
            "max_issues is not from 1 to 1000",
        ),
    ] {
        std::fs::write(bench.file(), bad).unwrap();
        let check = check();
        assert_eq!(check.level, Level::Warn, "{bad}");
        assert!(check.detail.contains(why), "{why}: {}", check.detail);
        assert!(check.detail.ends_with(&line), "{}", check.detail);
    }
    // The last good one is in force: 5 days, not the list's 7.
    assert!(unit.start_due("tick-1").await.is_empty());
    assert_eq!(bench.run("hgraph").await["id"], "tick-1");
    std::fs::write(bench.file(), good).unwrap();
    assert_eq!(check().level, Level::Ok);
}

#[tokio::test]
async fn a_release_that_is_too_large_is_refused_and_named() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    bench
        .world
        .land("hgraph", "A headline that is long (#4)", &[]);
    let start = |settings: &'static str| {
        bench.settings(settings);
        let unit = bench.preparer();
        async move { unit.start("hgraph", "ask", None).await }
    };
    for (settings, why) in [
        ("max_changes = 1", "2 landings are more than max_changes"),
        ("max_note_bytes = 20", "more than max_note_bytes"),
    ] {
        let error = format!("{:#}", start(settings).await.unwrap_err());
        assert!(error.contains(why), "{error}");
    }
    start("max_title = 10").await.unwrap();
    let run = bench.run("hgraph").await;
    assert_eq!(run["changes"][1]["title"], "A headlin…");
}

// --- The service -------------------------------------------------------------------------

fn tick_event(bench: &Bench, schedule: &str, id: &str) -> Draft {
    let now = bench.now();
    let body = json!({
        "schedule": schedule, "seq": 3, "due": utc_stamp(now),
        "not_after": utc_stamp(now + Duration::minutes(5)),
    });
    Draft::new("evt.scheduler.tick", body).id(id)
}

#[tokio::test]
async fn the_service_starts_runs_and_takes_them_on() {
    let bench = Bench::new();
    compiler(&bench);
    let _forge = bench.adaptor(None).await;
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    let done = bench
        .ask_service(
            &mut running,
            command::prepare(&operator, "hgl-compiler", None, wait),
        )
        .await;
    assert!(done.unwrap().text.contains("a run is prepared"));
    let has = |key: &'static str| {
        move |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
            let writes = hub.writes();
            let last = writes
                .iter()
                .rfind(|w| w.name == "doc.release.run.hgl-compiler");
            last.is_some_and(|w| !w.value[key].is_null())
        }
    };
    bench.bus.until(has("issue")).await;
    let again = command::prepare(&operator, "hgl-compiler", None, wait).await;
    let again = again.unwrap_err().to_string();
    assert!(
        again.starts_with("refused: hgl-compiler has a run"),
        "{again}"
    );

    // A landing wakes it.
    land_compiler(&bench, "2026.12.4");
    let about = json!({ "repo": "hgl-compiler", "pr": 12, "head": PIN });
    let mut landed = Draft::new(
        "evt.lander.landed",
        json!({
            "merge": { "merge_commit": PIN, "resulting_main": PIN },
            "units": [], "mark": "owner",
        }),
    );
    landed.about = serde_json::from_value(about).unwrap();
    bench.bus.connect("lander").publish(landed).await.unwrap();
    bench.bus.until(has("commit")).await;

    // The tick: one of another schedule, and the unit's own.
    hgraph(&bench, 30);
    only_hgraph(&bench, "");
    let scheduler = bench.bus.connect("scheduler");
    for (schedule, id) in [("watch", "tick-a"), ("release-prepare", "tick-b")] {
        let event = tick_event(&bench, schedule, id);
        scheduler.publish(event).await.unwrap();
    }
    let status = running.wait(|s| s.handled.iter().any(|h| h.1 == "tick-b"));
    let status = status.await;
    assert!(
        status.handled.iter().all(|h| h.2 == Handled::Done),
        "{status:?}"
    );
    bench.wait_run_id("hgraph", "tick-b").await;
    assert_eq!(bench.run("hgraph").await["id"], "tick-b");

    // What the run is not in the state for is refused by its reason.
    for (action, version, why) in [
        ("abandon", "0.9.1", "is for 0.9.42"),
        ("withdraw", "0.9.1", "is for 0.9.42"),
        ("again", "0.9.1", "is for 0.9.42"),
        ("again", "0.9.42", "has not stopped"),
    ] {
        let body = json!({ "action": action, "repo": "hgraph", "version": version });
        let asked = Draft::new("req.release.run", body);
        let answer = operator.request(asked, bench.now() + wait).await.unwrap();
        let Answer::Reply(m) = answer else {
            panic!("no answer")
        };
        let reply = Reply::of(&m.body).unwrap().1;
        assert_eq!(reply.state, Said::Refused);
        assert!(reply.reason.unwrap().contains(why));
    }
}

async fn request_health(bench: &Bench, operator: &hgl_ai_kit::hub::memory::MemoryClient) -> String {
    let asked = Draft::new("req.release.health", json!({}));
    let until = bench.now() + Duration::minutes(1);
    let Answer::Reply(m) = operator.request(asked, until).await.unwrap() else {
        panic!("no answer")
    };
    m.body.to_string()
}

/// Start a service with `hgraph` due and its forge fetches held, publish a `release-prepare` tick,
/// confirm the event finishes immediately while `health` answers during the held fetch, and return
/// the running service and fetch gate.
async fn start_held_tick(
    bench: &Bench,
    id: &str,
) -> (hgl_ai_kit::Running, std::sync::Arc<world::Gate>) {
    hgraph(bench, 30);
    only_hgraph(bench, "");
    let fetches = bench.world.hold_fetches("hgraph");
    let mut running = bench.start().await;
    bench
        .bus
        .connect("scheduler")
        .publish(tick_event(bench, "release-prepare", id))
        .await
        .unwrap();
    let status = running.wait(|s| s.handled.iter().any(|h| h.1 == id)).await;
    assert!(
        status
            .handled
            .iter()
            .any(|h| h.1 == id && h.2 == Handled::Done),
        "{status:?}"
    );
    fetches.came().await;
    let operator = bench.bus.connect("operator");
    let _ = request_health(bench, &operator).await;
    (running, fetches)
}

/// A tick whose repositories cannot be read does not block later events or `health`: it writes
/// down its wish, is tried beside the messages until `not_after`, and names the failure in
/// `health`.
#[tokio::test]
async fn a_tick_that_cannot_be_acted_on_is_named_in_health() {
    let bench = Bench::new();
    let (_running, fetches) = start_held_tick(&bench, "tick-a").await;
    let operator = bench.bus.connect("operator");
    // Fail the held fetch and advance past `not_after` so the wish is cleared while `health` keeps
    // `start-hgraph`.
    bench.world.down(Some("no route"));
    fetches.open();
    bench.clock.advance(Duration::minutes(10));
    bench
        .bus
        .until(|hub| {
            hub.writes()
                .iter()
                .rfind(|w| w.name == "doc.release.want.hgraph")
                .is_some_and(|w| w.value["due"].is_null())
        })
        .await;
    let body = request_health(&bench, &operator).await;
    assert!(body.contains("start-hgraph"), "{body}");
    assert!(body.contains("no route"), "{body}");
}

/// While a `release-prepare` tick or `evt.release.published` fetches, `health` and commands do not
/// wait; and a restart finishes a recorded wish that was not completed yet.
#[tokio::test]
async fn event_driven_starts_do_not_block_health_and_survive_a_restart() {
    // 1. `evt.scheduler.tick` (`release-prepare`) held at a fetch while `health` answers.
    let bench = Bench::new();
    let (running, fetches) = start_held_tick(&bench, "tick-1").await;
    // Stop before the fetch completes: the recorded wish stays in `doc.release.want.hgraph`, and
    // the restarted service finishes it and starts the run.
    running.stop().await.unwrap();
    fetches.stay_open();
    let _running = bench.start().await;
    bench.wait_run_id("hgraph", "tick-1").await;
    assert_eq!(bench.run("hgraph").await["id"], "tick-1");

    // 2. `evt.release.published` held at a fetch while `health` answers, then starts follower.
    let bench = Bench::new();
    compiler(&bench);
    let _forge = bench.adaptor(None).await;
    let fetches = bench.world.hold_fetches("hgl-compiler");
    let mut running = bench.start().await;
    let mut published = Draft::new(
        "evt.release.published",
        json!({
            "release_commit": PIN, "fork_commit": PIN, "tree": PIN, "history": "full",
            "version": "0.9.41", "tag": "0.9.41", "approval": "none",
        }),
    )
    .id("pub-1");
    published.about = serde_json::from_value(json!({ "repo": "hgraph" })).unwrap();
    bench
        .bus
        .connect("release")
        .publish(published)
        .await
        .unwrap();
    let status = running
        .wait(|s| s.handled.iter().any(|h| h.1 == "pub-1"))
        .await;
    assert!(
        status
            .handled
            .iter()
            .any(|h| h.1 == "pub-1" && h.2 == Handled::Done),
        "{status:?}"
    );
    fetches.came().await;
    let operator = bench.bus.connect("operator");
    let _ = request_health(&bench, &operator).await;
    fetches.stay_open();
    bench.wait_run_id("hgl-compiler", "pub-1").await;
    assert_eq!(bench.run("hgl-compiler").await["id"], "pub-1");

    // 3. A `release-prepare` tick that fails once is retried beside the messages before `not_after`
    // and starts the run once the forge recovers.
    let bench = Bench::new();
    hgraph(&bench, 30);
    only_hgraph(&bench, "");
    let unit = bench.preparer();
    let until = bench.now() + Duration::minutes(5);
    unit.ask_due("tick-retry", until).await.unwrap();
    bench.world.down(Some("no route"));
    let retry_at = unit.advance_starts().await.unwrap();
    assert_eq!(retry_at, bench.now() + Duration::minutes(1));
    assert!(
        unit.checks()
            .iter()
            .any(|c| c.name == "start-hgraph" && c.detail.contains("no route"))
    );
    bench.world.down(None);
    bench.clock.set(retry_at);
    assert_eq!(unit.advance_starts().await, None);
    assert_eq!(bench.run("hgraph").await["id"], "tick-retry");
    assert!(!unit.checks().iter().any(|c| c.name == "start-hgraph"));
}

/// A `release-prepare` tick re-evaluates eligibility when `doc.release.run.REPO` changes during
/// its fetch, so a manual run that started and was withdrawn meanwhile is not bypassed.
#[tokio::test]
async fn a_due_tick_rechecks_eligibility_after_a_manual_run_is_withdrawn() {
    let bench = Bench::new();
    hgraph(&bench, 30);
    only_hgraph(&bench, "");
    let fetches = bench.world.hold_fetches("hgraph");
    let unit = bench.preparer();
    let until = bench.now() + Duration::minutes(5);
    unit.ask_due("tick-race", until).await.unwrap();
    let mut tick = Box::pin(unit.advance_starts());
    tokio::select! {
        done = &mut tick => panic!("tick finished while fetch held: {done:?}"),
        () = fetches.came() => {}
    }
    // While the tick is fetching, a manual run starts and is withdrawn at `now`.
    let manual = json!({
        "repo": "hgraph",
        "id": "manual-1",
        "state": "withdrawn",
        "started_at": utc_stamp(bench.now()),
        "ended_at": utc_stamp(bench.now()),
        "version": "0.9.42",
    });
    bench.unit().doc_create(RUN, manual).await.unwrap();
    fetches.stay_open();
    assert_eq!(tick.await, None);
    // Re-evaluating eligibility saw the fresh withdrawal within `every_days` and started nothing.
    assert_eq!(bench.run("hgraph").await["id"], "manual-1");
    assert_eq!(bench.run("hgraph").await["state"], "withdrawn");
}

/// Repositories in a `release-prepare` tick are dispatched independently, so one slow fetch past
/// `not_after` does not prevent another repository from starting.
#[tokio::test]
async fn a_slow_fetch_for_one_repository_does_not_expire_another_in_the_same_tick() {
    let bench = Bench::new();
    hgraph(&bench, 30);
    let old = bench.world.land(
        "hgl-ai",
        "Old (#1)",
        &[("units/cli/Cargo.toml", "[package]\nversion = \"0.1.0\"\n")],
    );
    bench
        .world
        .publish("hgl-ai", "v0.1.0", &old, days_ago(&bench, 30));
    bench.world.land("hgl-ai", "New (#2)", &[]);
    std::fs::write(
        bench.file(),
        "[release.prepare]\nserves = [\"hgl-ai\", \"hgraph\"]\n",
    )
    .unwrap();
    let held = bench.world.hold_fetches("hgl-ai");
    let _running = bench.start().await;
    bench
        .bus
        .connect("scheduler")
        .publish(tick_event(&bench, "release-prepare", "tick-both"))
        .await
        .unwrap();
    held.came().await;
    // `hgraph` starts even while `hgl-ai` is held at its fetch.
    bench.wait_run_id("hgraph", "tick-both").await;
    assert_eq!(bench.run("hgraph").await["id"], "tick-both");
    held.stay_open();
}

/// A persisted `after` wish carries its source repository: if the release list changes on restart
/// so the repository no longer follows that source, the wish is cleared without starting a run.
#[tokio::test]
async fn an_after_wish_whose_source_changed_in_the_list_is_cleared_without_starting() {
    let bench = Bench::new();
    compiler(&bench);
    let until = bench.now() + Duration::hours(1);
    bench
        .preparer()
        .ask_after("hgraph", "pub-old", bench.now(), until)
        .await
        .unwrap();
    // Restart with a list where `hgl-compiler` is prepared manually rather than after `hgraph`.
    let manual = r#"
[[release]]
repo = "hgl-compiler"
[release.version]
scheme = "year.month.count"
tag = "{version}"
next = "file"
sources = [{ kind = "cargo-workspace", path = "Cargo.toml" }]
[release.trigger]
kind = "none"
timeout = "10m"
"#;
    let changed = Bench::of(List::parse(manual, "manual").unwrap());
    let doc = bench
        .unit()
        .doc_get("doc.release.want.hgl-compiler")
        .await
        .unwrap()
        .unwrap();
    changed
        .unit()
        .doc_create("doc.release.want.hgl-compiler", doc.value)
        .await
        .unwrap();
    changed.world.land("hgl-compiler", "New (#1)", &[]);
    assert_eq!(changed.preparer().advance_starts().await, None);
    assert!(
        changed
            .unit()
            .doc_get("doc.release.run.hgl-compiler")
            .await
            .unwrap()
            .is_none()
    );
    let want = changed
        .unit()
        .doc_get("doc.release.want.hgl-compiler")
        .await
        .unwrap()
        .unwrap();
    assert!(want.value["after"].is_null());
}

fn preparer_with(
    bench: &Bench,
    hub: std::sync::Arc<dyn Hub>,
    world: &world::World,
) -> hgl_ai_release::prepare::Preparer {
    hgl_ai_release::prepare::Preparer::new(
        hub,
        bench.list.clone(),
        std::sync::Arc::new(hgl_ai_release::figures::Live::new(Some(bench.file()))),
        std::sync::Arc::new(world.clone()),
        std::sync::Arc::new(world.clone()),
        hgl_ai_release::revoked::Rules::new(Some(bench.file())),
    )
}

fn prepare_draft(id: &str) -> Draft {
    Draft::new(
        "req.release.run",
        json!({ "action": "prepare", "repo": "hgraph" }),
    )
    .id(id)
}

async fn wait_prepare_done(bench: &Bench, repo: &str, id: &str) {
    bench.wait_run_id(repo, id).await;
    let key = format!("doc.release.started.{id}");
    bench
        .bus
        .until(move |hub| {
            hub.writes()
                .iter()
                .rfind(|w| w.name == key)
                .is_some_and(|w| w.value["came"] == "done")
        })
        .await;
}

fn two_preparers_held() -> (
    Bench,
    hgl_ai_release::prepare::Preparer,
    world::World,
    hgl_ai_release::prepare::Preparer,
    std::sync::Arc<world::Gate>,
) {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let good = bench.preparer();
    let other_world = world::World::default();
    other_world.land("hgraph", "Old (#1)", &[]);
    let other = preparer_with(&bench, std::sync::Arc::new(bench.unit()), &other_world);
    let good_gate = bench.world.hold_fetches("hgraph");
    (bench, good, other_world, other, good_gate)
}

/// A hub error reading `doc.release.want.REPO` surfaces alongside any existing `start-REPO`
/// failure in `health` and clears only itself on recovery.
#[tokio::test]
async fn a_hub_error_reading_start_wishes_shows_in_health_and_clears_on_recovery() {
    let bench = Bench::new();
    hgraph(&bench, 30);
    only_hgraph(&bench, "");
    // Allow reading runs and bases, but deny `doc.release.want.>`.
    bench.bus.reads(
        "other",
        &["doc.release.run.>".into(), "doc.release.base.>".into()],
    );
    bench.bus.grant("other", "doc.release.>");
    let unit = preparer_with(
        &bench,
        std::sync::Arc::new(bench.bus.connect("other")),
        &bench.world,
    );
    // First record a fetch failure so `trouble` is populated.
    let until = bench.now() + Duration::minutes(10);
    bench
        .preparer()
        .ask_due("tick-both-causes", until)
        .await
        .unwrap();
    bench.world.down(Some("no route"));
    assert!(!unit.start_due("tick-both-causes").await.is_empty());
    // Next fail wish reads: both causes appear in the single `start-hgraph` check.
    let next = unit.advance_starts().await;
    assert_eq!(next, Some(bench.now() + Duration::minutes(1)));
    let check = unit
        .checks()
        .into_iter()
        .find(|c| c.name == "start-hgraph")
        .expect("start-hgraph check");
    assert!(check.detail.contains("no route"), "{}", check.detail);
    assert!(
        check.detail.contains("start wishes could not be read"),
        "{}",
        check.detail
    );
    assert!(check.detail.contains(status::ALSO), "{}", check.detail);
    // Restoring wish reads clears only the wish-read failure; the fetch failure stays.
    bench.bus.reads("other", &["doc.release.>".into()]);
    let retry_at = unit.advance_starts().await.unwrap();
    let check = unit
        .checks()
        .into_iter()
        .find(|c| c.name == "start-hgraph")
        .expect("start-hgraph check");
    assert!(check.detail.contains("no route"), "{}", check.detail);
    assert!(
        !check.detail.contains("start wishes could not be read"),
        "{}",
        check.detail
    );
    // Once the forge recovers at retry time, the run starts and `start-hgraph` clears.
    bench.world.down(None);
    bench.clock.set(retry_at);
    assert_eq!(unit.advance_starts().await, None);
    assert_eq!(bench.run("hgraph").await["id"], "tick-both-causes");
    assert!(!unit.checks().iter().any(|c| c.name == "start-hgraph"));
}

/// An unreadable own run keeps event-driven start retries and `start-REPO` health until repaired,
/// while operator `prepare` still refuses with instructions to end the unreadable run.
#[tokio::test]
async fn an_unreadable_run_keeps_event_start_retries_and_health_until_repaired() {
    let bench = Bench::new();
    hgraph(&bench, 30);
    only_hgraph(&bench, "");
    let rev = bench
        .unit()
        .doc_create(
            RUN,
            json!({ "repo": "hgraph", "id": "bad-1", "state": "bogus" }),
        )
        .await
        .unwrap();
    let unit = bench.preparer();
    let until = bench.now() + Duration::minutes(10);
    unit.ask_due("tick-unreadable", until).await.unwrap();
    let retry_at = unit.advance_starts().await.unwrap();
    assert_eq!(retry_at, bench.now() + Duration::minutes(1));
    assert!(
        unit.checks()
            .iter()
            .any(|c| c.name == "start-hgraph" && c.detail.contains("cannot be read"))
    );
    // The wish was retained for retry rather than dropped.
    let want = bench
        .unit()
        .doc_get("doc.release.want.hgraph")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(want.value["due"]["id"], "tick-unreadable");
    // Operator `prepare` still gets a refusal rather than an error.
    let Started::No(why) = unit.start("hgraph", "op-1", None).await.unwrap() else {
        panic!("operator prepare must refuse an unreadable run");
    };
    assert!(why.contains("cannot be read"), "{why}");
    // Once the unreadable run is replaced with an old withdrawn run, the retry starts it.
    let fixed = json!({
        "repo": "hgraph",
        "id": "bad-1",
        "state": "withdrawn",
        "started_at": utc_stamp(days_ago(&bench, 31)),
        "ended_at": utc_stamp(days_ago(&bench, 31)),
        "version": "0.9.41",
    });
    bench.unit().doc_update(RUN, fixed, rev).await.unwrap();
    bench.clock.set(retry_at);
    assert_eq!(unit.advance_starts().await, None);
    assert_eq!(bench.run("hgraph").await["id"], "tick-unreadable");
    assert!(!unit.checks().iter().any(|c| c.name == "start-hgraph"));
}

/// Overlapping deliveries of the same `prepare` request id with different forge read results keep
/// the first committed terminal decision immutable and never overwrite `done` or reopen `refused`.
#[tokio::test]
async fn overlapping_prepare_deliveries_keep_immutable_terminal_decisions() {
    // 1. Both deliveries start while no record exists. First succeeds and commits `done`;
    //    second wakes from its held fetch, fails its forge read, and returns `Started::Yes`
    //    without overwriting `done`.
    let (bench, good, down_world, bad, good_gate) = two_preparers_held();
    let bad_gate = down_world.hold_fetches("hgraph");
    let mut first = Box::pin(good.start_request("hgraph", "dup-done", None));
    let mut second = Box::pin(bad.start_request("hgraph", "dup-done", None));
    tokio::select! {
        done = &mut first => panic!("first finished while held: {done:?}"),
        () = good_gate.came() => {}
    }
    tokio::select! {
        done = &mut second => panic!("second finished while held: {done:?}"),
        () = bad_gate.came() => {}
    }
    // Fail the second delivery's forge read after `good` commits `done`.
    down_world.down(Some("no route"));
    good_gate.stay_open();
    assert_eq!(first.await.unwrap(), Started::Yes);
    bad_gate.stay_open();
    assert_eq!(second.await.unwrap(), Started::Yes);
    let rec = bench
        .unit()
        .doc_get("doc.release.started.dup-done")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.value["came"], "done");

    // 2. Failing delivery commits `refused` while a healthy overlapping delivery is mid-fetch;
    //    the healthy delivery sees the immutable refusal and writes no run.
    let (bench, good, down_world, bad, good_gate) = two_preparers_held();
    down_world.down(Some("no route"));
    let mut first = Box::pin(good.start_request("hgraph", "dup-refused", None));
    tokio::select! {
        done = &mut first => panic!("first finished while held: {done:?}"),
        () = good_gate.came() => {}
    }
    let Started::No(why) = bad
        .start_request("hgraph", "dup-refused", None)
        .await
        .unwrap()
    else {
        panic!("down forge must refuse");
    };
    assert!(why.contains("no route"), "{why}");
    good_gate.stay_open();
    assert_eq!(first.await.unwrap(), Started::No(why.clone()));
    assert!(bench.unit().doc_get(RUN).await.unwrap().is_none());
    let rec = bench
        .unit()
        .doc_get("doc.release.started.dup-refused")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.value["came"]["refused"], why);
}

/// Two distinct `prepare` attempts racing during a roll (paused between writing `open` and
/// creating `doc.release.run.REPO`) never mark each other refused before the run revision
/// actually changes: whichever wins `doc_create` records `done`, and the loser settles as
/// overtaken once `doc.release.run.REPO` has moved past the revision it could write.
#[tokio::test]
async fn competing_prepare_attempts_paused_before_run_creation_settle_after_revision_changes() {
    async fn assert_overtaken(unit: &hgl_ai_release::prepare::Preparer, result: Started, id: &str) {
        let Started::No(why) = result else {
            panic!("losing attempt {id} must settle as overtaken, got {result:?}");
        };
        assert!(why.contains("overtaken"), "{why}");
        assert_eq!(
            unit.started_decided("hgraph", id).await.unwrap(),
            Some(Started::No(why))
        );
    }

    async fn run_order(first_wins: bool) {
        let bench = Bench::new();
        hgraph(&bench, 1);
        let a = bench.preparer();
        let b = bench.preparer();
        let gate_a = bench.bus.gate("create:doc.release.run.hgraph");
        let mut run_a = Box::pin(a.start_request("hgraph", "prep-a", None));
        tokio::select! {
            done = &mut run_a => panic!("a finished while gated: {done:?}"),
            () = gate_a.reached() => {}
        }
        let gate_b = bench.bus.gate("create:doc.release.run.hgraph");
        let mut run_b = Box::pin(b.start_request("hgraph", "prep-b", None));
        tokio::select! {
            done = &mut run_b => panic!("b finished while gated: {done:?}"),
            () = gate_b.reached() => {}
        }
        // Neither attempt prematurely refused the other while `doc.release.run.hgraph` is absent.
        let rec_a = bench
            .unit()
            .doc_get("doc.release.started.prep-a")
            .await
            .unwrap()
            .unwrap();
        assert!(rec_a.value["came"]["open"].is_object(), "{}", rec_a.value);
        let winner_id = if first_wins {
            gate_a.open();
            assert_eq!(run_a.await.unwrap(), Started::Yes);
            gate_b.open();
            assert_overtaken(&b, run_b.await.unwrap(), "prep-b").await;
            "prep-a"
        } else {
            gate_b.open();
            assert_eq!(run_b.await.unwrap(), Started::Yes);
            gate_a.open();
            assert_overtaken(&a, run_a.await.unwrap(), "prep-a").await;
            "prep-b"
        };
        assert_eq!(bench.run("hgraph").await["id"], winner_id);
        assert_eq!(
            a.started_decided("hgraph", winner_id).await.unwrap(),
            Some(Started::Yes)
        );
    }

    run_order(true).await;
    run_order(false).await;
}

/// Once `doc.release.started.ID` durably commits `open` with the prepared run, both a delayed
/// `create` in flight and a failed run write (`cut`) complete that committed run on redelivery
/// even if `serves` is later removed — without bumping `doc.release.run.REPO` or interfering with
/// other competing prepares.
#[tokio::test]
async fn an_open_prepare_durably_completes_across_delayed_or_failed_writes() {
    // 1. Delayed `create` in flight: A pauses at `create:doc.release.run.hgraph`, clock advances
    //    30s and `serves` is removed, B receives redelivery of the same id and completes the
    //    committed run; releasing A converges on `Started::Yes` with `done` in replay.
    let bench = Bench::new();
    hgraph(&bench, 1);
    let a = bench.preparer();
    let b = bench.preparer();
    let gate_a = bench.bus.gate("create:doc.release.run.hgraph");
    let mut run_a = Box::pin(a.start_request("hgraph", "delayed-create", None));
    tokio::select! {
        done = &mut run_a => panic!("a finished while gated: {done:?}"),
        () = gate_a.reached() => {}
    }
    bench.clock.advance(Duration::seconds(30));
    std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
    assert_eq!(
        b.start_request("hgraph", "delayed-create", None)
            .await
            .unwrap(),
        Started::Yes
    );
    gate_a.open();
    assert_eq!(run_a.await.unwrap(), Started::Yes);
    assert_eq!(bench.run("hgraph").await["id"], "delayed-create");
    assert_eq!(
        a.started_decided("hgraph", "delayed-create").await.unwrap(),
        Some(Started::Yes)
    );

    // 2. Failed write (`cut` at RUN) on an absent run or an ended run followed by `serves`
    //    removal: redelivery completes the committed run instead of looping on `Conflict`.
    for (with_earlier, id) in [(false, "cut-create"), (true, "cut-upd")] {
        let bench = Bench::new();
        hgraph(&bench, 1);
        if with_earlier {
            bench.prepare("hgraph", "earlier").await;
            bench.change("hgraph", |run| withdrawn(&bench, run)).await;
        }
        let unit = bench.preparer();
        bench.bus.cut(RUN, 0);
        assert!(unit.start_request("hgraph", id, None).await.is_err());
        std::fs::write(bench.file(), "[release.prepare]\nserves = []\n").unwrap();
        assert_eq!(
            unit.start_request("hgraph", id, None).await.unwrap(),
            Started::Yes
        );
        assert_eq!(bench.run("hgraph").await["id"], id);
        assert_eq!(
            unit.started_decided("hgraph", id).await.unwrap(),
            Some(Started::Yes)
        );
    }

    // 3. A failed forge read on another request never bumps an ended run's revision, so a valid
    //    competing prepare paused at `put:doc.release.run.hgraph` still succeeds.
    let bench = Bench::new();
    hgraph(&bench, 1);
    bench.prepare("hgraph", "earlier").await;
    bench.change("hgraph", |run| withdrawn(&bench, run)).await;
    let valid = bench.preparer();
    let down_world = world::World::default();
    down_world.down(Some("no route"));
    let failing = preparer_with(&bench, std::sync::Arc::new(bench.unit()), &down_world);
    let gate = bench.bus.gate("put:doc.release.run.hgraph");
    let mut run_valid = Box::pin(valid.start_request("hgraph", "prep-valid", None));
    tokio::select! {
        done = &mut run_valid => panic!("valid finished while gated: {done:?}"),
        () = gate.reached() => {}
    }
    let Started::No(why) = failing
        .start_request("hgraph", "prep-fail", None)
        .await
        .unwrap()
    else {
        panic!("down forge must refuse");
    };
    assert!(why.contains("no route"), "{why}");
    gate.open();
    assert_eq!(run_valid.await.unwrap(), Started::Yes);
    assert_eq!(bench.run("hgraph").await["id"], "prep-valid");
}

/// Replacing a run settles `unread-*` run ids by direct lookup using the raw stored run id, and
/// any interrupted open attempt settles as overtaken once `doc.release.run.REPO` moves past its
/// target revision without scanning historical `doc.release.started.*`.
#[tokio::test]
async fn settlement_handles_unread_prefix_run_ids_and_orphaned_open_attempts() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let unit = bench.preparer();
    // 1. An attempt whose run creation fails leaves an `open` record bound to `at = None`.
    bench.bus.cut(RUN, 0);
    assert!(
        unit.start_request("hgraph", "orphan-1", None)
            .await
            .is_err()
    );
    let rec = bench
        .unit()
        .doc_get("doc.release.started.orphan-1")
        .await
        .unwrap()
        .unwrap();
    assert!(rec.value["came"]["open"].is_object(), "{}", rec.value);
    // 2. A second request with an `unread-` id creates `doc.release.run.hgraph`, while its own
    //    `done` write is cut so `unread-1` stays `open`. Because `doc.release.run.hgraph` moved
    //    past `at = None`, `orphan-1` settles as overtaken on lookup.
    bench.bus.cut("doc.release.started.unread-1", 1);
    assert_eq!(
        unit.start_request("hgraph", "unread-1", None)
            .await
            .unwrap(),
        Started::Yes
    );
    let Started::No(why) = unit
        .started_decided("hgraph", "orphan-1")
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("overtaken attempt must settle to refused");
    };
    assert!(why.contains("overtaken"), "{why}");
    let rec = bench
        .unit()
        .doc_get("doc.release.started.unread-1")
        .await
        .unwrap()
        .unwrap();
    assert!(rec.value["came"]["open"].is_object(), "{}", rec.value);
    // 3. Withdraw and replace `unread-1`: settlement recognizes `unread-1` as the stored run id
    //    and records `done`.
    bench.change("hgraph", |run| withdrawn(&bench, run)).await;
    assert_eq!(
        unit.start_request("hgraph", "prep-next", None)
            .await
            .unwrap(),
        Started::Yes
    );
    assert_eq!(
        unit.started_decided("hgraph", "unread-1").await.unwrap(),
        Some(Started::Yes)
    );
}

/// Transient hub errors in `prepare` (both on redelivery replay lookup while a fetch is in flight
/// and inside the worker's run write) defer and retry from durable state instead of sending a
/// final refusal.
#[tokio::test]
async fn a_transient_hub_error_on_prepare_defers_instead_of_refusing() {
    // 1. Replay lookup hub error on redelivery while the first fetch is still in flight.
    let bench = Bench::new();
    hgraph(&bench, 1);
    bench.bus.grant("other", "doc.release.>");
    let other_hub = std::sync::Arc::new(bench.bus.connect("other"));
    let preparer = preparer_with(&bench, other_hub, &bench.world);
    let unit = Release::unit(preparer, bench.syncer(), bench.intake(), bench.installed());
    let release_hub = std::sync::Arc::new(bench.unit());
    let ctx = ServiceCtx {
        unit: "release".into(),
        hub: release_hub.clone(),
    };
    let fetches = bench.world.hold_fetches("hgraph");
    let mut deliveries = release_hub.requests("release").await.unwrap();
    let operator = bench.bus.connect("operator");
    let mut pending = Box::pin(operator.request(
        prepare_draft("prep-read-err"),
        bench.now() + Duration::minutes(5),
    ));
    let delivery = tokio::select! {
        done = &mut pending => panic!("request finished before delivery: {done:?}"),
        got = deliveries.next() => got.unwrap().unwrap(),
    };
    let msg = delivery.message.unwrap();
    let reply = unit.request(&ctx, &msg).await;
    assert!(!unit.answer_or_later(&ctx, &msg, reply).await.unwrap());
    assert!(unit.has_pending_prepare("hgraph"));
    fetches.came().await;
    // Limit reads to exclude `doc.release.started.>` during redelivery: must defer rather than
    // sending a final refusal while the first fetch is still running.
    bench.bus.reads(
        "other",
        &["doc.release.run.>".into(), "doc.release.base.>".into()],
    );
    let reply = unit.request(&ctx, &msg).await;
    assert!(!unit.answer_or_later(&ctx, &msg, reply).await.unwrap());
    assert!(unit.has_pending_prepare("hgraph"));
    // Restore reads and release the fetch: next redelivery delivers `accepted` without deferring.
    bench.bus.reads("other", &["doc.release.>".into()]);
    fetches.stay_open();
    wait_prepare_done(&bench, "hgraph", "prep-read-err").await;
    let reply = unit.request(&ctx, &msg).await;
    assert_eq!(reply.state, Said::Accepted);
    assert!(unit.answer_or_later(&ctx, &msg, reply).await.unwrap());
    let Answer::Reply(m) = pending.await.unwrap() else {
        panic!("no answer")
    };
    assert_eq!(Reply::of(&m.body).unwrap().1.state, Said::Accepted);

    // 2. Worker hub error writing `doc.release.run.hgraph` defers and succeeds on redelivery.
    let bench = Bench::new();
    hgraph(&bench, 1);
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    bench.bus.cut(RUN, 0);
    let done = bench
        .ask_service(
            &mut running,
            command::prepare(&operator, "hgraph", None, wait),
        )
        .await
        .unwrap();
    assert!(done.text.contains("a run is prepared"), "{}", done.text);
    assert_eq!(bench.run("hgraph").await["version"], "0.9.42");
}

/// A deferred `prepare` outcome is persisted in `doc.release.started.ID`, so even if the created
/// run is withdrawn and replaced and the service restarts before redelivery, the original request
/// still receives `accepted` and does not start another run.
#[tokio::test]
async fn a_deferred_prepare_outcome_survives_replacement_and_restart() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let fetches = bench.world.hold_fetches("hgraph");
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    let mut pending = Box::pin(operator.request(prepare_draft("prep-persist"), bench.now() + wait));
    tokio::select! {
        done = &mut pending => panic!("prepare finished before fetch: {done:?}"),
        () = fetches.came() => {}
    }
    running.wait(|s| !s.deferred.is_empty()).await;
    fetches.stay_open();
    wait_prepare_done(&bench, "hgraph", "prep-persist").await;
    running.stop().await.unwrap();
    bench.change("hgraph", |run| withdrawn(&bench, run)).await;
    bench.prepare("hgraph", "replacement").await;
    let _running = bench.start().await;
    bench.clock.advance(Duration::seconds(30));
    let Answer::Reply(m) = pending.await.unwrap() else {
        panic!("no answer")
    };
    let (_, reply) = Reply::of(&m.body).unwrap();
    assert_eq!(reply.state, Said::Accepted);
    assert_eq!(bench.run("hgraph").await["id"], "replacement");
}

/// A `prepare` request without a reply address is refused directly by the handler without
/// scheduling a background task or blocking a subsequent `prepare`.
#[tokio::test]
async fn a_prepare_without_a_reply_address_is_refused() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let (mut env, body) = prepare_draft("no-reply-prep").stamp("operator", &bench.clock);
    env.until = Some(bench.now() + Duration::minutes(5));
    let request = hgl_ai_kit::Message {
        env,
        body,
        place: hgl_ai_kit::hub::Place::new("REQ", 0),
    };
    // 1. Direct handler check: refuses immediately and registers no pending task.
    let unit = Release::unit(
        bench.preparer(),
        bench.syncer(),
        bench.intake(),
        bench.installed(),
    );
    let ctx = ServiceCtx {
        unit: "release".into(),
        hub: std::sync::Arc::new(bench.unit()),
    };
    let reply = unit.request(&ctx, &request).await;
    assert_eq!(reply.state, Said::Refused);
    assert_eq!(
        reply.reason.as_deref(),
        Some("prepare needs a reply address")
    );
    assert!(!unit.has_pending_prepare("hgraph"));
    assert!(
        bench
            .unit()
            .doc_get("doc.release.started.no-reply-prep")
            .await
            .unwrap()
            .is_none()
    );
    assert!(bench.unit().doc_get(RUN).await.unwrap().is_none());

    // 2. Through a running service without held fetches: leaves no run and does not block a
    //    subsequent normal `prepare`.
    let mut running = bench.start().await;
    bench.bus.inject("req.release.run", request.encode());
    running
        .wait(|s| s.answered.iter().any(|id| id == "no-reply-prep"))
        .await;
    let operator = bench.bus.connect("operator");
    let done = bench
        .ask_service(
            &mut running,
            command::prepare(&operator, "hgraph", None, Duration::minutes(5)),
        )
        .await
        .unwrap();
    assert!(done.text.contains("a run is prepared"), "{}", done.text);
    assert_ne!(bench.run("hgraph").await["id"], "no-reply-prep");
}

/// A `prepare` request whose forge fetch hangs does not block `health` or a second `prepare`,
/// and still replies `accepted` only once the run is written (or `refused` with the exact reason).
#[tokio::test]
async fn a_prepare_request_does_not_block_health_while_fetching() {
    let bench = Bench::new();
    hgraph(&bench, 1);
    let fetches = bench.world.hold_fetches("hgraph");
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let wait = Duration::minutes(5);
    let mut first = Box::pin(command::prepare(&operator, "hgraph", None, wait));
    // Wait until the background task is held in `forge.look` and the delivery was deferred.
    tokio::select! {
        done = &mut first => panic!("prepare finished before fetch: {done:?}"),
        () = fetches.came() => {}
    }
    running.wait(|s| !s.deferred.is_empty()).await;
    // `health` answers immediately while `prepare` is held in its fetch.
    let _ = request_health(&bench, &operator).await;
    // A second `prepare` for the same repository waits without starting a second fetch.
    let mut second = Box::pin(command::prepare(&operator, "hgraph", None, wait));
    let seen = running.status().deferred.len();
    tokio::select! {
        done = &mut second => panic!("second prepare finished before first: {done:?}"),
        _ = running.wait(|s| s.deferred.len() > seen) => {}
    }
    // Release the fetch; once the run is written and the next retry fires, the first replies
    // `accepted` and the second replies `refused` because a run is now open.
    fetches.stay_open();
    bench
        .bus
        .until(|hub| hub.writes().iter().any(|w| w.name == RUN))
        .await;
    bench.clock.advance(Duration::seconds(30));
    let done = first.await.unwrap();
    assert!(done.text.contains("a run is prepared"), "{}", done.text);
    assert_eq!(bench.run("hgraph").await["version"], "0.9.42");
    let refused = second.await.unwrap_err().to_string();
    assert!(
        refused.starts_with("refused: hgraph has a run that is not over"),
        "{refused}"
    );

    // A `prepare` that is refused after reading the forge (e.g. nothing is new) still returns the
    // exact refusal reason.
    let bench = Bench::new();
    let last = bench.world.land("hgraph", "Old (#1)", &[]);
    bench
        .world
        .publish("hgraph", "0.9.41", &last, days_ago(&bench, 1));
    let mut running = bench.start().await;
    let operator = bench.bus.connect("operator");
    let refused = bench
        .ask_service(
            &mut running,
            command::prepare(&operator, "hgraph", None, wait),
        )
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refused, "refused: nothing is new in hgraph since 0.9.41");
}

#[test]
fn the_words_of_prepare() {
    let parse = |words: &str| {
        command::parse(&Ctx {
            args: words.split_whitespace().map(str::to_owned).collect(),
            ..Ctx::default()
        })
    };
    let prepare = |version: Option<&str>, minutes| Cmd::Prepare {
        repo: "hgraph".into(),
        version: version.map(str::to_owned),
        wait: Duration::minutes(minutes),
    };
    assert_eq!(parse("release prepare hgraph").unwrap(), prepare(None, 15));
    let named = parse("prepare hgraph 0.10.0 --wait 2m").unwrap();
    assert_eq!(named, prepare(Some("0.10.0"), 2));
    for bad in [
        "prepare",
        "prepare a/b",
        "prepare a 1 2",
        "prepare a --wait",
        "prepare a --wait 0s",
        "prepare a --wait 2d",
        "prepare a --now",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

/// v2: the version arithmetic of
/// `schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config`, and the cases of
/// `next_calendar` and `next_semver`.
#[test]
fn v2_the_next_number_is_after_every_one_that_was_used() {
    let today = |s: &str| s.parse().unwrap();
    let next = |scheme: Scheme, used: &[&str], day: &str| {
        scheme.next(used.iter().copied(), today(day)).ok()
    };
    let (calendar, semver) = (Scheme::Calendar, Scheme::Semver);
    let december = "2026-12-24";
    for (scheme, used, expected) in [
        (
            calendar,
            &["2026.12.9", "2026.12.10", "2026.11.30"][..],
            Some("2026.12.11"),
        ),
        (calendar, &["2026.11.30"], Some("2026.12.1")),
        (calendar, &[], Some("2026.12.1")),
        // Not of the scheme: passed over.
        (
            calendar,
            &["2026.12.09", "2026.13.1", "v2026.12.8", "1.2.3"],
            Some("2026.12.1"),
        ),
        // Ahead of the month: a clock or a tag is wrong.
        (calendar, &["2027.1.1"], None),
        (calendar, &["2026.12.18446744073709551615"], None),
        (
            semver,
            &["1.9.0", "1.10.0", "1.11.0-rc.1", "2.0.0+x"],
            Some("1.10.1"),
        ),
        (semver, &["0.0.18446744073709551615"], None),
        (semver, &[], None),
    ] {
        assert_eq!(
            next(scheme, used, december).as_deref(),
            expected,
            "{used:?}"
        );
    }
    assert!(semver.after(Some("1.9.0"), "1.10.0") && !semver.after(Some("1.9.0"), "1.9.0"));
    assert!(!calendar.after(Some("2026.12.03"), "2026.12.2"));
    assert!(!semver.after(Some("2.0.0-rc.1"), "1.0.0"));
    assert!(semver.after(None, "1.0.0"));
    assert!(calendar.after(None, "2026.1.1") && !calendar.after(None, "2026.01.1"));
}
