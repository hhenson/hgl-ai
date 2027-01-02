//! The list, the plan and the status on the kit's hub in memory. Nothing here starts a
//! program or reads a clock.

use std::fs;

use chrono::Duration;
use futures::StreamExt as _;
use hgl_ai_kit::{
    Hub, Reply,
    command::{Ctx, Done, Usage, WithValue},
    hub::memory::MemoryHub,
    key_token,
    testing::hub_process::OwnedDir,
    way::{Check, Level},
};
use hgl_ai_release::{
    List,
    command::{self, Cmd},
    installed::Installed,
    list::{Cut, From, How, Next, Prepare, Rehearsal},
    plan, published, status, way,
};
use serde_json::{Value, json};

#[path = "support/inputs.rs"]
mod inputs;
use inputs::CONTRACTS;

/// The list as the unit has it built in.
const OWN: &str = include_str!("../release.toml");

const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";

/// v2's own file, as its tests read it.
const V2: &str = r#"
[[release]]
[release.version]
source = "cargo-workspace"
scheme = "year.month.count"
tag = "{version}"
sources = [
  { kind = "cargo-workspace", path = "Cargo.toml" },
  { kind = "cargo-lock", path = "Cargo.lock", packages = ["demo", "demo-cli"] },
  { kind = "toml-key", path = "containers/versions.toml", key = "demo" },
]
[release.trigger]
kind = "tag"
workflows = ["Release"]
timeout = "110m"
[[release.target]]
name = "assets"
kind = "github-release"
assets = ["demo-{version}-{target}.tar.gz"]
companions = ["sigstore.json"]
targets = ["x86_64-unknown-linux-musl", "aarch64-apple-darwin"]
checksums = "sha256"
"#;

/// A released repository whose version is its tag, with `more` in the entry.
fn tagged(repo: &str, more: &str) -> String {
    format!(
        "[[release]]\nrepo = \"{repo}\"\n{more}\n\
         [release.version]\nscheme = \"semver\"\ntag = \"{{version}}\"\nnext = \"tag\"\nsources = []\n\
         [release.trigger]\nkind = \"none\"\ntimeout = \"10m\"\n"
    )
}

fn list(text: &str) -> List {
    List::parse(text, "demo").unwrap()
}

fn refused(text: &str) -> String {
    format!("{:#}", List::parse(text, "demo").unwrap_err())
}

fn names(steps: &[plan::Step]) -> Vec<&str> {
    steps.iter().map(|s| s.name.as_str()).collect()
}

#[test]
fn nightly_steps_have_only_nightly_prerequisites() {
    let recipe: Value = toml::from_str(include_str!("../tests.toml")).unwrap();
    let steps = recipe["step"].as_array().unwrap();
    let nightly = |step: &Value| {
        step["on"]
            .as_array()
            .is_some_and(|on| on.iter().any(|trigger| trigger == "nightly"))
    };
    for step in steps.iter().filter(|step| nightly(step)) {
        for need in step["needs"].as_array().into_iter().flatten() {
            let Some(name) = need.as_str().and_then(|need| need.strip_prefix("step:")) else {
                continue;
            };
            let prerequisite = steps.iter().find(|step| step["name"] == name).unwrap();
            assert!(
                nightly(prerequisite),
                "{} needs {name}, which nightly does not select",
                step["name"]
            );
        }
    }
}

/// By the installed file, `None` where there is none: the level of the check, and its words.
#[test]
fn the_installed_list_has_to_be_the_units_own() {
    let dir = OwnedDir::new("release-list").unwrap();
    let (host, path) = (dir.path().join("host.toml"), dir.path().join("list.toml"));
    let own = List::own().unwrap();
    let installed = Installed::new(Some(host.clone()));
    let check = || {
        let check = installed.check(&own);
        assert_eq!(check.name, "list");
        (check.level, check.detail)
    };
    fs::write(&host, "[release]\n").unwrap();
    assert_eq!(check().0, Level::Warn);
    fs::write(&host, format!("[release]\nlist = {path:?}\n")).unwrap();
    let (level, detail) = check();
    assert!(
        level == Level::Fail && detail.contains("cannot be read"),
        "{detail}"
    );
    // Each is seen with no new start. A comment changes nothing.
    let other = OWN.replacen("hgraph", "another", 1);
    assert_ne!(other, OWN);
    for (text, wanted, why) in [
        (OWN.to_owned(), Level::Ok, "as installed"),
        (format!("# newer\n{OWN}"), Level::Ok, "as installed"),
        (other, Level::Fail, "is not the one"),
        (String::new(), Level::Fail, "is not the one"),
        ("hidden".into(), Level::Fail, "not TOML"),
    ] {
        fs::write(&path, text).unwrap();
        let (level, detail) = check();
        assert!(level == wanted && detail.contains(why), "{detail}");
        assert!(!detail.contains("hidden"), "{detail}");
    }
    fs::write(&host, "[release\nlist = \"hidden\"").unwrap();
    let (level, detail) = check();
    assert!(
        level == Level::Fail && !detail.contains("hidden"),
        "{detail}"
    );
}

/// The table of the design on hgl-ai#4341, section 1.
#[test]
fn the_list_is_the_table_of_the_design() {
    let list = List::own().unwrap();
    let rows: Vec<_> = list
        .releases
        .iter()
        .map(|r| {
            let needs: Vec<_> = r.needs.iter().map(|n| n.path.as_str()).collect();
            (r.repo.as_str(), r.how.next(), r.cut, needs, r.pypi.len())
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("hgraph", Next::Tag, Cut::Main, vec![], 5),
            (
                "hgl-compiler",
                Next::File,
                Cut::VersionLanding,
                vec!["HGRAPH_TAG"],
                0
            ),
            (
                "hgl_jetbrains_plugin",
                Next::File,
                Cut::BeforeVersionLanding,
                vec!["tools/test-compiler.pin"],
                0
            ),
            ("hgl_std", Next::Tag, Cut::Main, vec!["hgl.toml"], 0),
            ("hgl-ai", Next::File, Cut::VersionLanding, vec![], 0),
        ]
    );
    // Every repository that the daily job syncs (the operator, 24 December, on
    // hgl-ai#4348), and the tap alone from GitHub.
    let mut to_github: Vec<_> = list.releases.iter().map(|r| r.repo.as_str()).collect();
    let (forge, github): (Vec<_>, Vec<_>) = list.sync.iter().partition(|s| s.from == From::Forge);
    to_github.extend(forge.iter().map(|s| s.repo.as_str()));
    to_github.sort_unstable();
    assert_eq!(
        to_github,
        [
            "hgl-ai",
            "hgl-compiler",
            "hgl-project",
            "hgl-runtime",
            "hgl_core",
            "hgl_jetbrains_plugin",
            "hgl_spec",
            "hgl_std",
            "hgraph",
            "hgraph_spec",
            "hgraph_spec_audit",
            "hgraph_std",
        ]
    );
    assert!(to_github.iter().all(|repo| list.to_github(repo)));
    let github: Vec<_> = github.iter().map(|s| s.repo.as_str()).collect();
    assert_eq!(github, ["homebrew-hgraph"]);
    assert!(!list.to_github("homebrew-hgraph") && !list.to_github("not-listed"));
}

#[test]
fn what_an_entry_leaves_out_is_as_the_contract_says() {
    let list = list(&format!("{V2}{}", tagged("tool", "")));
    let (own, tool) = (&list.releases[0], &list.releases[1]);
    assert_eq!((own.repo.as_str(), own.cut), ("demo", Cut::VersionLanding));
    assert_eq!(own.rehearsal, Rehearsal::Branch);
    assert_eq!((tool.cut, tool.rehearsal), (Cut::Main, Rehearsal::None));
    assert!(own.prepare.is_none() && !own.github_release);
}

/// v2: `schema_supports_named_releases_and_rejects_ambiguous_or_unsafe_config`, without
/// the choice of a release by its name and the version arithmetic, which are not here.
#[test]
fn v2_an_ambiguous_or_unsafe_list_is_refused() {
    let list = list(V2);
    let How::Sources(release) = &list.releases[0].how else {
        panic!("an adapter")
    };
    assert_eq!(release.version.sources.len(), 3);
    let secret = "ghp_abcdefghijklmnopqrstuvwxyz";
    for text in [
        format!("{V2}{V2}"),
        V2.replace("source = \"cargo-workspace\"", "source = \"file\""),
        V2.replace("tag = \"{version}\"", "tag = \"{version}.lock\""),
        V2.replace("containers/versions.toml", "../versions.toml"),
        V2.replace("containers/versions.toml", "Cargo.toml"),
        V2.replace("[\"Release\"]", &format!("[\"{secret}\"]")),
        V2.replace("kind = \"tag\"", &format!("kind = \"{secret}\"")),
        V2.replace("[\"Release\"]", r#"["Release\nspoofed"]"#),
        V2.replace("110m", "0m"),
        V2.replace("[\"sigstore.json\"]", "[\"sha256\"]"),
        V2.replace("kind = \"tag\"", "kind = \"tag\"\nunrecognized = 1"),
    ] {
        assert!(!refused(&text).contains(secret));
    }
}

/// v2: `one_repository_can_preview_explicit_files_and_existing_adapter_declarations`; here
/// a repository has one entry, so the adapter is of another one.
#[test]
fn v2_explicit_files_and_an_adapter_stand_in_one_list() {
    let adapter = r#"
[[release]]
repo = "plugin"
[release.version]
source = "plugin-xml"
scheme = "semver"
tag = "plugin-v{version}"
[release.trigger]
kind = "workflow-dispatch"
[[release.target]]
name = "ide"
kind = "jetbrains-marketplace"
"#;
    let list = list(&format!("{V2}{adapter}"));
    assert!(matches!(list.releases[0].how, How::Sources(_)));
    let How::Adapter(plugin) = &list.releases[1].how else {
        panic!("not an adapter")
    };
    assert_eq!(plugin.target[0].name, "ide");
    let ok = |from: &str, to: &str| {
        let text = format!("{V2}{}", adapter.replace(from, to));
        List::parse(&text, "demo").is_ok()
    };
    assert!(ok("ide", "studio"));
    assert!(!ok("plugin-v{version}", "plugin-v"));
    assert!(!ok("plugin-v{version}", "a b{version}"));
    assert!(!ok("name = \"ide\"", "name = \"../ide\""));
    // Explicit sources that are wrong are never read as an adapter's declaration.
    assert!(!ok(
        "source = \"plugin-xml\"",
        "source = \"plugin-xml\"\nsources = 1"
    ));
}

#[test]
fn a_list_that_contradicts_itself_is_refused() {
    let need = |repo: &str, names: &str| {
        format!("needs = [{{ repo = \"{repo}\", path = \"PIN\", names = \"{names}\" }}]")
    };
    let synced =
        |repo: &str, from: &str| format!("[[sync]]\nrepo = \"{repo}\"\nfrom = \"{from}\"\n");
    let after = |repo: &str| format!("prepare = {{ after = \"{repo}\" }}");
    let two = |a: &str, b: &str| tagged("a", a) + &tagged("b", b);
    for (text, why) in [
        ("release = []".into(), "at least one release"),
        (two("", "").replace("\"b\"", "\"a\""), "valid and unique"),
        (
            tagged("a", "") + &synced("a", "forge"),
            "a is in the list twice",
        ),
        (
            tagged("a", "") + &synced("b", "forge") + &synced("b", "github"),
            "b is in the list twice",
        ),
        (tagged("a", &need("b", "release")), "not released"),
        (tagged("a", &need("a", "release")), "not released"),
        (
            tagged("a", &need("b", "release")) + &synced("b", "forge"),
            "not released",
        ),
        (
            tagged("a", &need("b", "commit")) + &synced("b", "github"),
            "not synced to GitHub",
        ),
        (tagged("a", &after("b")), "which the list does not release"),
        (tagged("a", &after("a")), "after itself"),
        (two(&after("b"), &after("a")), "after itself"),
        (tagged("a", "note = \"notes/{version}.md\""), "no landing"),
        (tagged("a", "cut = \"version-landing\""), "no landing"),
        (tagged("a", "rehearsal = \"branch\""), "no workflow"),
        (
            tagged("a", "").replace("next = \"tag\"", "next = \"file\""),
            "needs its sources",
        ),
        (
            V2.replace("sources = [", "next = \"tag\"\nsources = ["),
            "needs its sources",
        ),
        (
            V2.replace("[[release]]", "[[release]]\nnote = \"notes.md\""),
            "one {version}",
        ),
        (tagged("a", "pypi = [\"x\", \"x\"]"), "PyPI packages"),
        (
            tagged(
                "a",
                "proof = [{ platform = \"linux-arm64\" }, { platform = \"linux-arm64\" }]",
            ),
            "proof platforms",
        ),
    ] {
        // The one schema that all of these pass: it is the reader that refuses them.
        let got = refused(&text);
        assert!(got.contains(why), "{why}: {got}");
    }
    // What the same words say where they are right.
    list(&(tagged("a", &need("b", "commit")) + &synced("b", "forge")));
    let chain = list(&(two(&after("b"), "") + &tagged("c", &after("a"))));
    assert!(matches!(&chain.releases[2].prepare, Some(Prepare::After(a)) if a == "a"));
}

/// The reader takes a proof by the unit `integration`; the unit's own list may not have it
/// yet (hgl-ai#5177).
#[test]
fn a_proof_by_integration_is_read_and_not_yet_served() {
    let with = |rows: &str| tagged("a", &format!("proof = [{rows}]"));
    let build = r#"{ platform = "linux-x86_64" }"#;
    let run = r#"{ platform = "linux-x86_64", integration = true }"#;
    for (rows, wanted) in [
        (
            run.to_owned(),
            json!([{ "platform": "linux-x86_64", "integration": true }]),
        ),
        (
            format!("{build}, {run}"),
            json!([
                { "platform": "linux-x86_64" },
                { "platform": "linux-x86_64", "integration": true },
            ]),
        ),
    ] {
        let list = list(&with(&rows));
        assert_eq!(json!(list.releases[0].proof), wanted);
        let got = format!("{:#}", list.served().unwrap_err());
        assert!(got.contains("does not serve"), "{got}");
    }
    let beside = run.replace("true", "true, status = \"ci\"");
    // The contract refuses this one too from hgl-ai#5152 on, and it is asked first: by whose
    // words it is refused is not held here.
    refused(&with(&run.replace("true", "false")));
    for (rows, why) in [
        (beside, "not both"),
        (format!("{run}, {run}"), "proof platforms"),
        (format!("{run}, {build}, {build}"), "proof platforms"),
    ] {
        let got = refused(&with(&rows));
        assert!(got.contains(why), "{why}: {got}");
    }
    list(&with(build)).served().unwrap();
    list(OWN).served().unwrap();
}

/// Each check after publication is a step of its own, by a name that the run, `settle` and
/// the published event all take (hgl-ai#4665).
#[test]
fn a_target_whose_check_cannot_be_named_is_refused() {
    let sources = |name: &str, more: &str| {
        V2.replace("name = \"assets\"", &format!("name = \"{name}\""))
            .replacen("[[release]]", &format!("[[release]]\n{more}"), 1)
    };
    let adapter = |name: &str, more: &str| {
        format!(
            "[[release]]\n{more}\n\
             [release.version]\nsource = \"file\"\nscheme = \"semver\"\ntag = \"{{version}}\"\n\
             path = \"VERSION\"\n[release.trigger]\nkind = \"none\"\n\
             [[release.target]]\nname = \"{name}\"\nkind = \"script\"\n"
        )
    };
    let pypi = "pypi = [\"demo\"]";
    let longest = "a".repeat(94);
    let patterns = [
        (
            "doc.release.run.v1",
            "/properties/steps/items/properties/name",
        ),
        ("doc.release.run.v1", "/properties/stop/properties/step"),
        (
            "override.release.v4",
            "/oneOf/2/properties/item/properties/step",
        ),
        (
            "evt.release.published.v1",
            "/properties/set_aside/items/properties/step",
        ),
    ]
    .map(|(id, at)| {
        let schema: Value =
            serde_json::from_str(&CONTRACTS[&format!("release/{id}.schema.json")]).unwrap();
        let pattern = schema.pointer(at).unwrap()["pattern"].as_str().unwrap();
        regex::Regex::new(pattern).unwrap()
    });
    for form in [&sources as &dyn Fn(&str, &str) -> String, &adapter] {
        for name in [&longest, "Assets.2_x-y", "pypi"] {
            let list = list(&form(name, ""));
            let check = format!("check-{name}");
            assert!(names(&plan::after(&list.releases[0])).contains(&check.as_str()));
            for pattern in &patterns {
                assert!(pattern.is_match(&check), "{check} by {pattern}");
            }
        }
        for name in [&format!("{longest}a"), "_assets", "-assets", ""] {
            let got = refused(&form(name, ""));
            assert!(got.contains("publish target names"), "{name}: {got}");
        }
        let got = refused(&form("pypi", pypi));
        assert!(got.contains("is named `pypi`"), "{got}");
        list(&form("assets", pypi));
    }
}

#[test]
fn hgl_ai_uses_the_cli_version_in_the_manifest_and_lock() {
    let list = List::own().unwrap();
    let how = &list.release("hgl-ai").unwrap().how;
    assert_eq!(
        how.files(),
        ["units/cli/Cargo.toml", "units/cli/Cargo.lock"]
    );

    let manifest = how.read(0, include_str!("../../cli/Cargo.toml")).unwrap();
    let lock = how.read(1, include_str!("../../cli/Cargo.lock")).unwrap();
    assert_eq!(manifest, lock);
}

/// The steps of each repository, in their order, by their names in `doc.release.run.v1`.
#[test]
fn the_plan_has_the_steps_of_each_repository() {
    let list = List::own().unwrap();
    let first = ["version", "needs", "proof", "reviews", "blockers", "sync"];
    let last = ["forge-tag", "event"];
    for (repo, rehearsed, published) in [
        ("hgraph", true, vec!["workflow", "check-pypi"]),
        (
            "hgl-compiler",
            true,
            vec![
                "workflow",
                "check-assets",
                "tap",
                "check-tap-hgl",
                "check-tap-hgl-debug",
            ],
        ),
        (
            "hgl_jetbrains_plugin",
            false,
            vec![
                "rehearsal",
                "github-release",
                "workflow",
                "check-assets",
                "check-marketplace",
            ],
        ),
        ("hgl_std", false, vec![]),
        (
            "hgl-ai",
            true,
            vec!["workflow", "check-assets", "tap", "check-tap-hgl-ai"],
        ),
    ] {
        let entry = list.release(repo).unwrap();
        let mut before = first.to_vec();
        before.extend(rehearsed.then_some("rehearsal"));
        before.extend(["recheck", "question"]);
        assert_eq!(names(&plan::before(entry)), before, "{repo}");
        let after = [&["recheck", "tag"][..], &published, &last].concat();
        assert_eq!(names(&plan::after(entry)), after, "{repo}");
    }
}

#[test]
fn the_plan_names_what_the_list_names() {
    let list = List::own().unwrap();
    let of = |repo: &str| command::plan(&list, repo).unwrap();
    let compiler = of("hgl-compiler");
    for part in [
        "the note docs/releases/{version}.md",
        "the release of hgraph in HGRAPH_TAG is published",
        "hgl-debug-{version}-macos-arm64.tar.gz",
        "after each release of hgraph",
        "before publishing; nothing is published:",
        "publishing:",
        "no open P1 bug or issue with the label release-blocker",
        "only where approval is owner",
        "checked again before the tag:",
    ] {
        assert!(compiler.text.contains(part), "{part}: {}", compiler.text);
    }
    assert!(
        !compiler.text.contains("the owner is asked once")
            && !compiler.text.contains("after the owner's yes"),
        "{}",
        compiler.text
    );
    assert_eq!(compiler.value["version"]["files"], json!(["Cargo.toml"]));
    assert!(of("hgl_std").text.contains("library.compiler of hgl.toml"));
    assert!(
        of("hgraph")
            .text
            .contains("windows-x86_64 by the commit status windows")
    );
    let tap = of("homebrew-hgraph");
    assert_eq!(
        (&tap.value["released"], &tap.value["from"]),
        (&json!(false), &json!("github"))
    );
    let unknown = command::plan(&list, "elsewhere").unwrap_err().to_string();
    assert!(
        unknown.contains("elsewhere is not in the release list"),
        "{unknown}"
    );
}

#[test]
fn the_words_of_the_command() {
    let parse = |words: &str| {
        command::parse(&Ctx {
            args: words.split_whitespace().map(str::to_owned).collect(),
            ..Ctx::default()
        })
    };
    assert_eq!(parse("").unwrap(), Cmd::Serve);
    assert_eq!(parse("release serve").unwrap(), Cmd::Serve);
    let wait = Duration::seconds;
    let status = |repo: Option<&str>, seconds| Cmd::Status {
        repo: repo.map(str::to_owned),
        wait: wait(seconds),
    };
    assert_eq!(parse("status").unwrap(), status(None, 10));
    assert_eq!(
        parse("release status --wait 2m").unwrap(),
        status(None, 120)
    );
    assert_eq!(parse("status a.b").unwrap(), status(Some("a.b"), 10));
    let narrowed = parse("release status --wait 5s a.b").unwrap();
    assert_eq!(narrowed, status(Some("a.b"), 5));
    assert_eq!(parse("release intake").unwrap(), Cmd::Intake(None));
    let one = Cmd::Intake(Some("a.b".into()));
    assert_eq!(parse("intake a.b").unwrap(), one);
    let sync = |seconds| Cmd::Sync {
        repo: "a.b".into(),
        wait: wait(seconds),
    };
    assert_eq!(parse("release sync a.b").unwrap(), sync(900));
    assert_eq!(parse("sync --wait 5s a.b").unwrap(), sync(5));
    assert_eq!(parse("release plan a.b").unwrap(), Cmd::Plan("a.b".into()));
    for bad in [
        "release",
        "plan",
        "plan a/b",
        "plan a b",
        "release prepare",
        "status a/b",
        "status a b",
        "status --now",
        "intake a/b",
        "intake a b",
        "intake --now",
        "intake a --wait 5s",
        "status --wait",
        "sync",
        "sync a/b",
        "sync a b",
        "sync a --now",
    ] {
        assert!(parse(bad).unwrap_err().is::<Usage>(), "{bad}");
    }
}

// --- publication ----------------------------------------------------------------------

/// The contract takes any value there, as the key is open in targets of other kinds.
#[test]
fn a_marketplace_plugin_of_number_zero_is_refused_before_the_tag() {
    let path = "release/file.release.release.v1.examples/reader-bad/zero-marketplace-plugin.json";
    let mut value: Value = serde_json::from_str(&CONTRACTS[path]).unwrap();
    let can_check = |value: &Value| {
        let list = list(&toml::to_string(value).unwrap());
        published::can_check(&list.releases[0])
    };
    let why = can_check(&value).unwrap_err().to_string();
    assert!(why.contains("`plugin` of ide"), "{why}");
    // Nothing else in the example is refused.
    value["release"][0]["target"][0]["plugin"] = json!(1);
    can_check(&value).unwrap();
}

// --- status ---------------------------------------------------------------------------

fn run(name: &str) -> Value {
    let path = format!("release/doc.release.run.v1.examples/ok/{name}.json");
    serde_json::from_str(&CONTRACTS[&path]).unwrap()
}

/// `status` of the unit's own list with `runs` on the hub. It reads only: the hub has what
/// it had.
async fn status(runs: &[Value]) -> anyhow::Result<Done> {
    let (bus, _) = MemoryHub::scripted();
    let unit = bus.connect("release");
    for run in runs {
        let key = key_token(run["repo"].as_str().unwrap()).unwrap();
        let name = format!("doc.release.run.{key}");
        unit.doc_create(&name, run.clone()).await.unwrap();
    }
    let synced = Ok(Vec::new());
    let done = status::status(&bus.connect("operator"), &List::own().unwrap(), &synced).await;
    assert_eq!(bus.writes().len(), runs.len());
    assert!(bus.stored().is_empty());
    done
}

fn row<'a>(value: &'a Value, repo: &str) -> &'a Value {
    let mut rows = value["releases"].as_array().unwrap().iter();
    rows.find(|r| r["repo"] == repo).unwrap()
}

/// The stops of `run` as `(step, command)`, each of which is in the text too.
async fn stops(run: Value) -> Vec<(String, Option<String>)> {
    let done = status(std::slice::from_ref(&run)).await.unwrap();
    let row = row(&done.value, run["repo"].as_str().unwrap());
    let stops = row["stops"].as_array().unwrap().iter();
    stops
        .map(|stop| {
            let word = |key: &str| stop[key].as_str().map(str::to_owned);
            assert!(
                done.text.contains(&word("reason").unwrap()),
                "{}",
                done.text
            );
            if let Some(command) = word("command") {
                assert!(done.text.contains(&command), "{}", done.text);
            }
            (word("step").unwrap(), word("command"))
        })
        .collect()
}

fn stop(step: &str, command: &str) -> (String, Option<String>) {
    (step.into(), Some(command.into()))
}

#[tokio::test]
async fn with_no_run_each_repository_of_the_list_is_named() {
    let done = status(&[]).await.unwrap();
    // Each has its line, and one for its sync.
    let list = List::own().unwrap();
    let all = list.releases.len() + list.sync.len();
    assert_eq!(done.text.lines().count(), 2 * all);
    assert_eq!(done.value["releases"].as_array().unwrap().len(), all);
    assert!(
        done.text.contains("\nhgl_spec: only synced\n"),
        "{}",
        done.text
    );
    assert!(
        done.text.starts_with("hgraph: no run yet\n"),
        "{}",
        done.text
    );
    assert_eq!(row(&done.value, "hgl-ai")["run"], Value::Null);
}

/// One repository alone, with its run or its sync. What holds all of them holds it too.
#[tokio::test]
async fn the_status_of_one_repository_is_shown_alone() {
    let (bus, _) = MemoryHub::scripted();
    let unit = bus.connect("release");
    let mut left = run("stopped");
    left["repo"] = json!("old.repo_1");
    for (key, run) in [
        ("hgraph", run("stopped")),
        ("old_2erepo_5f1", left),
        // Neither of these is asked for, so neither fails the command.
        ("hgl-ai", json!({})),
        ("a_zz", json!({})),
    ] {
        let name = format!("doc.release.run.{key}");
        unit.doc_create(&name, run).await.unwrap();
    }
    let operator = bus.connect("operator");
    let list = List::own().unwrap();
    let why = "cannot get past m-1: it is no request";
    let synced = Ok(vec![
        Check::ok("sync-hgl_spec", "in sync with 0123"),
        Check::warn("messages", why, "none"),
    ]);
    for (repo, shown) in [
        ("hgraph", "hgraph: publishing 0.9.42"),
        (
            "hgl_spec",
            "hgl_spec: only synced\n  sync: in sync with 0123\n",
        ),
        (
            "old.repo_1",
            "old.repo_1: (not in the release list) publishing",
        ),
    ] {
        let done = status::narrowed(&operator, &list, &synced, Some(repo)).await;
        let done = done.unwrap();
        assert!(done.text.starts_with(shown), "{}", done.text);
        let rows = done.value["releases"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{repo}");
        assert_eq!(rows[0]["repo"], repo);
        assert_eq!(done.value["stuck"]["message"], "m-1");
    }
    let error = status::narrowed(&operator, &list, &synced, Some("hgl-ai")).await;
    let error = error.unwrap_err().to_string();
    assert_eq!(error, "a run cannot be read: hgl-ai");
    let error = status::narrowed(&operator, &list, &synced, Some("elsewhere")).await;
    let error = error.unwrap_err().to_string();
    assert!(
        error.contains("elsewhere is not in the release list"),
        "{error}"
    );
}

/// The service's own words on each sync, a stop among the stops, and no guess where the
/// service did not say.
#[tokio::test]
async fn the_sync_of_each_repository_is_shown() {
    let (bus, _) = MemoryHub::scripted();
    let operator = bus.connect("operator");
    let list = List::own().unwrap();
    let show = async |synced| status::status(&operator, &list, &synced).await.unwrap();
    let command = "hgl-ai release sync hgraph";
    let done = show(Ok(vec![
        Check::ok("list", "5 released"),
        Check::ok("sync-hgl_spec", "in sync with 0123"),
        Check::warn("sync-hgraph", "GitHub's main holds more", command),
    ]))
    .await;
    let text = &done.text;
    assert!(
        text.contains("hgl_spec: only synced\n  sync: in sync with 0123\n"),
        "{text}"
    );
    let stopped = format!("  stop at sync: GitHub's main holds more\n    {command}\n");
    assert!(text.contains(&stopped), "{text}");
    assert!(
        text.contains("  sync: not synced: `serves` of [release.sync]"),
        "{text}"
    );
    let stop = json!({ "step": "sync", "reason": "GitHub's main holds more", "command": command });
    assert_eq!(row(&done.value, "hgraph")["stops"], json!([stop]));
    assert_eq!(row(&done.value, "hgl_spec")["sync"]["level"], "ok");

    let done = show(Err("the service did not answer in 10s".into())).await;
    assert!(
        done.text
            .ends_with("How the sync stands is not known: the service did not answer in 10s\n")
    );
    assert_eq!(row(&done.value, "hgraph")["sync"], Value::Null);
    assert!(done.value["sync_unknown"].is_string());
}

/// `release status` shows each released repository's `approval` setting from the `prepare`
/// check, including when a bad table leaves the last good one in force or none was read yet.
#[tokio::test]
async fn the_approval_setting_is_shown_in_status() {
    let (bus, _) = MemoryHub::scripted();
    let operator = bus.connect("operator");
    let list = List::own().unwrap();
    let show = async |checks| status::status(&operator, &list, &Ok(checks)).await.unwrap();

    let detail = "prepares hgraph; approval: hgraph owner, hgl-compiler none, \
                  hgl_jetbrains_plugin none, hgl_std none, hgl-ai none; every_days: hgraph 7";
    let done = show(vec![Check::ok("prepare", detail)]).await;
    assert!(
        done.text
            .contains("hgraph: no run yet\n  approval: owner\n"),
        "{}",
        done.text
    );
    assert!(
        done.text
            .contains("hgl-compiler: no run yet\n  approval: none\n"),
        "{}",
        done.text
    );
    assert_eq!(row(&done.value, "hgraph")["approval"], json!("owner"));
    assert_eq!(row(&done.value, "hgl-compiler")["approval"], json!("none"));
    assert!(row(&done.value, "hgl_spec").get("approval").is_none());

    // A bad table after a good one keeps the last good one in force.
    let kept = format!("[release.prepare] is not taken: bad. In force: {detail}");
    let done = show(vec![Check::warn("prepare", kept, "mend")]).await;
    assert_eq!(row(&done.value, "hgraph")["approval"], json!("owner"));

    // Until a table was read well once, status does not claim `none`.
    let none = "[release.prepare] is not taken: bad. No table has been read yet";
    let done = show(vec![Check::warn("prepare", none, "mend")]).await;
    assert!(
        done.text
            .contains("approval: not known: no [release.prepare] has been read yet"),
        "{}",
        done.text
    );
    assert_eq!(row(&done.value, "hgraph")["approval"], Value::Null);
}

#[tokio::test]
async fn a_stop_has_its_reason_and_its_command() {
    let run = run("stopped");
    let text = status(std::slice::from_ref(&run)).await.unwrap().text;
    assert!(text.contains("hgraph: publishing 0.9.42 at 89abcdef0123, since 20261224T050000Z\n"));
    let shown = "  stop at check-pypi: PyPI did not answer until the limit.\n    hgl-ai release again hgraph\n";
    assert!(text.contains(shown), "{text}");
    let settle = stop(
        "check-pypi",
        &format!(
            "hgl-ai release override settle hgraph check-pypi --run {} --reason REASON",
            run["id"].as_str().unwrap()
        ),
    );
    assert_eq!(
        stops(run.clone()).await,
        [
            stop("check-pypi", "hgl-ai release again hgraph"),
            settle.clone()
        ]
    );
    // An earlier version reported a moved tag under the check's name.
    let mut run = run;
    let abandon = "hgl-ai release abandon hgraph 0.9.42";
    run["stop"]["command"] = json!(abandon);
    assert_eq!(stops(run.clone()).await, [stop("check-pypi", abandon)]);
    // Where a person has to act first there is no command, and the status says so.
    run["stop"].as_object_mut().unwrap().remove("command");
    assert_eq!(
        stops(run.clone()).await,
        [("check-pypi".into(), None), settle]
    );
    assert!(
        status(&[run])
            .await
            .unwrap()
            .text
            .contains("no command: put right")
    );
}

#[tokio::test]
async fn a_need_that_is_not_met_names_the_way_to_it() {
    let mut run = run("waits-for-a-release");
    assert_eq!(
        stops(run.clone()).await,
        [stop("needs", "hgl-ai release prepare hgraph")]
    );
    run["needs"][1]["met"] = json!(false);
    let two = [
        stop("needs", "hgl-ai release prepare hgraph"),
        stop("needs", "hgl-ai release sync hgl_spec"),
    ];
    assert_eq!(stops(run.clone()).await, two);
    // One that the list never sends to GitHub does not come: another cut is needed.
    let ends = stop("needs", "hgl-ai release withdraw hgl-compiler");
    for repo in ["elsewhere", "homebrew-hgraph"] {
        run["needs"][1]["repo"] = json!(repo);
        assert_eq!(stops(run.clone()).await[1], ends, "{repo}");
    }
}

#[tokio::test]
async fn a_version_that_does_not_land_names_its_issue() {
    let mut run = run("waits-for-a-release");
    run["steps"] = json!([{ "name": "version", "state": "open" }]);
    run["needs"] = json!([]);
    assert_eq!(
        stops(run.clone()).await,
        [stop("version", "hgl-ai release withdraw hgl-compiler")]
    );
    assert!(
        status(&[run])
            .await
            .unwrap()
            .text
            .contains("Issue hgl-compiler#812")
    );
}

#[tokio::test]
async fn a_proof_that_is_missing_has_its_way() {
    let mut run = run("started");
    run["commit"] = json!(HEAD);
    run["proofs"] = json!([
        { "platform": "linux-x86_64", "state": "not_run", "build": "20261224-050112-7f3a20" },
        { "platform": "linux-arm64", "state": "not_run", "build": "20261224-050112-7f3a21",
          "run": "20261224-052532-91c020" },
        { "platform": "macos-arm64", "state": "failed" },
        { "platform": "windows-x86_64", "state": "open", "status": "windows" },
        { "platform": "windows-arm64", "state": "replaced" },
        { "platform": "macos-x86_64", "state": "passed", "status": "macos" },
    ]);
    let publish = format!("hgl-ai release override publish hgraph {HEAD} --reason REASON");
    let three = [
        stop("proof", "hgl-ai build again 20261224-050112-7f3a20"),
        stop("proof", "hgl-ai test again 20261224-052532-91c020"),
        stop("proof", &publish),
    ];
    assert_eq!(stops(run.clone()).await, three);
    // Set aside by the override, it holds nothing up.
    run["missing"] = json!(["proof"]);
    run["override"] = json!("allow");
    run["steps"] = json!([{ "name": "proof", "state": "set_aside", "override": "allow" }]);
    assert!(stops(run).await.is_empty());
}

#[tokio::test]
async fn a_run_that_goes_on_or_is_over_has_no_stop() {
    for name in [
        "asked",
        "asked-with-something-missing",
        "publishing",
        "tag-found",
        "started",
        "question-withdrawn",
        "step-of-a-later-unit",
        "published-with-a-check-set-aside",
        "declined",
        "withdrawn",
        "abandoned",
    ] {
        assert!(stops(run(name)).await.is_empty(), "{name}");
    }
    // What a run that ended left open holds nothing up.
    let mut over = run("stopped");
    over["state"] = json!("abandoned");
    over["ended_at"] = json!("20261224T110000Z");
    over["abandoned"] = json!([{ "version": "0.9.42", "at": "20261224T110000Z" }]);
    assert!(stops(over).await.is_empty());
    let text = |name: &str| {
        let run = run(name);
        async move { status(&[run]).await.unwrap().text }
    };
    assert!(
        text("asked")
            .await
            .contains("waits for the owner's answer to q-0123abcd")
    );
    assert!(
        text("asked-with-something-missing")
            .await
            .contains("goes without: proof on windows-x86_64: failed")
    );
    assert!(
        text("question-withdrawn")
            .await
            .contains("q-0123abcd withdrawn: An open issue")
    );
    assert!(
        text("publishing")
            .await
            .contains("at step workflow, tries: 2, until 20261224T103000Z")
    );
    assert!(
        text("withdrawn")
            .await
            .contains("ended 20261224T080000Z: The version change")
    );
}

#[tokio::test]
async fn a_run_of_a_repository_that_left_the_list_is_shown() {
    let mut run = run("stopped");
    run["repo"] = json!("old.repo_1");
    let done = status(&[run]).await.unwrap();
    assert_eq!(row(&done.value, "old.repo_1")["listed"], json!(false));
    assert!(
        done.text
            .contains("old.repo_1: (not in the release list) publishing")
    );
}

/// One document that cannot be read hides no other run, and none of it is shown.
#[tokio::test]
async fn a_run_that_cannot_be_read_fails_the_command_and_hides_nothing() {
    let mut bad = run("asked");
    bad["repo"] = json!("hgl-ai");
    bad["question"]["id"] = json!("no-question");
    let error = status(&[bad, run("stopped")]).await.unwrap_err();
    assert!(error.to_string().contains("a run cannot be read: hgl-ai"));
    let shown = error.downcast_ref::<WithValue>().unwrap();
    assert!(shown.text.contains("stop at check-pypi"), "{}", shown.text);
    assert!(!format!("{} {}", shown.text, shown.value["releases"][4]).contains("no-question"));
    assert!(row(&shown.value, "hgl-ai")["error"].is_string());

    // A document of another repository under this key, and a key of no repository.
    let (bus, _) = MemoryHub::scripted();
    let unit = bus.connect("release");
    unit.doc_create("doc.release.run.hgl-ai", run("asked"))
        .await
        .unwrap();
    unit.doc_create("doc.release.run.a_zz", run("asked"))
        .await
        .unwrap();
    let error = status::status(&unit, &List::own().unwrap(), &Ok(Vec::new()))
        .await
        .unwrap_err();
    let shown = error.downcast_ref::<WithValue>().unwrap();
    assert!(
        shown.text.contains("it names another repository"),
        "{}",
        shown.text
    );
    assert!(
        shown.text.contains("doc.release.run.a_zz: not the key"),
        "{}",
        shown.text
    );
}

#[tokio::test]
async fn the_text_of_others_is_masked_and_on_its_line() {
    let mut run = run("stopped");
    run["stop"]["reason"] =
        json!("GitHub's answer:\n\u{1b}[2Jtoken=ghp_abcdefghijklmnopqrstuvwxyz\u{202e}");
    let text = status(&[run]).await.unwrap().text;
    assert!(
        text.contains("stop at check-pypi: GitHub's answer: \u{fffd}[2J"),
        "{text}"
    );
    assert!(
        !text.contains("ghp_") && !text.contains(['\u{1b}', '\u{202e}']),
        "{text}"
    );
}

/// A repeated renewal needs no read of its record when its reply names the old issues.
#[tokio::test]
async fn a_repeated_renewal_reads_set_aside_from_its_reply() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.release.override", &["operator"]);
    let service = bus.connect("release");
    let mut requests = service.requests("release").await.unwrap();
    let operator = bus.connect("operator");
    let order = way::parse(&[
        "review-renew",
        "hgraph",
        "4",
        "--at",
        "1",
        "--reason",
        "unread",
        "--id",
        "renew-1",
    ])
    .unwrap();
    let aside = json!(["the review that hgraph#800 asked for"]);
    let reply = Reply::value(json!({ "set_aside": aside }))
        .repeated()
        .body("renew-1");
    let served = async {
        let given = requests.next().await.unwrap().unwrap();
        let msg = given.message.as_ref().unwrap();
        service.answer(msg, reply).await.unwrap();
        given.ack().await.unwrap();
    };
    let (done, ()) = tokio::join!(way::send(&operator, &order), served);
    let done = done.unwrap();
    assert_eq!(done.value["set_aside"], aside);
    assert!(
        done.text
            .contains("Set aside: the review that hgraph#800 asked for. That issue can be closed"),
        "{}",
        done.text
    );
    assert!(!done.text.contains("which was not read"), "{}", done.text);
}
