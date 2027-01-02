//! The unit and platform of a Ready build, and what the worker is told of it (hgl-ai#2676).
use super::prepared::accept;
use super::*;

const READY: &str =
    "hgl-ai note send --kind ready --headline Sooner. --to controller --body done --json >ack";
const UNIT: &str = "coordinator";

fn local() -> (&'static str, &'static str) {
    (std::env::consts::OS, std::env::consts::ARCH)
}

/// The agent runs `script` where it would have sent its Ready.
fn agent(script_text: &str) -> Fixture {
    let f = Fixture::new();
    let path = f.root.join("bin/seat-claude");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(READY));
    script(&path, &text.replace(READY, script_text));
    f
}

/// Shell for the agent: it writes the unit's file with these platforms.
fn unit(platforms: &str) -> String {
    format!(
        "mkdir -p work/demo-12/src/units/{UNIT}\n\
         echo 'platforms = [{platforms}]' >work/demo-12/src/units/{UNIT}/unit.toml"
    )
}

fn expected_target(unit: &str, pair: (&str, &str), offer_other: bool) -> Value {
    let mut target = json!({"unit":unit,"platform":pair.0,"arch":pair.1});
    if offer_other {
        let (platform, arch) = match pair {
            ("linux", "x86_64") => ("macos", "aarch64"),
            ("macos", "aarch64") => ("linux", "x86_64"),
            ("windows", "aarch64") => ("windows", "x86_64"),
            _ => panic!("unexpected default {pair:?}"),
        };
        target["ready_alternatives"] = json!([{"platform":platform,"arch":arch}]);
    }
    target
}

#[test]
fn a_ready_build_is_for_a_platform_of_the_pushed_unit() {
    let both = r#""linux-x86_64", "macos-arm64""#;
    let here = match local() {
        ("macos", "aarch64") => ("macos", "aarch64"),
        _ => ("linux", "x86_64"),
    };
    for (platforms, flag, expected) in [
        (r#""linux-x86_64""#, "", ("linux", "x86_64")),
        (r#""linux-x86_64""#, "--platform linux", ("linux", "x86_64")),
        (both, "", here),
        (both, "--platform macos", ("macos", "aarch64")),
        // No host of ours: the first one listed, in its order.
        (
            r#""windows-arm64", "windows-x86_64""#,
            "",
            ("windows", "aarch64"),
        ),
    ] {
        let f = agent(&format!(
            "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} {flag} --body done --json >ack",
            unit(platforms)
        ));
        let home = f.root.join("home");
        fs::create_dir(&home).unwrap();
        let req = assign();
        let output = f.command(&req).env("HOME", &home).output().unwrap();
        let r = f.checked(&req, &["--request", "request", "--json"], output);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        // The commit of the round end has the unit, and the build is of that commit.
        assert_ne!(r["record"]["start_head"], f.head());
        let sent = find(&r, "req.builder.run").unwrap();
        let body = &sent["body"];
        let target = expected_target(UNIT, expected, flag.is_empty() && platforms.contains(','));
        for key in ["unit", "platform", "arch", "ready_alternatives"] {
            assert_eq!(body.get(key), target.get(key), "{platforms} {flag}");
        }
        assert_eq!(
            (&body["head"], &body["issue"], &body["purpose"]),
            (&json!(f.head()), &json!(12), &json!("ready"))
        );
        assert!(sent["about"].get("pr").is_none());
        let ack = read(f.root.join("ack"));
        assert_eq!((&ack["deferred"], &ack["build"]), (&json!(true), &target));
        // The instructions come with the role, not from the seat's home.
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        for part in ["--kind ready", "--kind write-tests", "--kind debug"] {
            assert!(prompt.contains(part), "{part}: {prompt}");
        }
        assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
    }
}

#[test]
fn a_bad_choice_is_refused_in_the_turn_and_can_be_corrected() {
    let refused = [
        ("--platform macos", "no macos platform, only: linux-x86_64"),
        ("--platform mac", "--platform is linux, macos or windows"),
        ("--platform linux --platform linux", "duplicate flag"),
        ("--unit other", "duplicate flag"),
        ("--arch x86_64", "unsupported note option"),
    ];
    let mut text = unit(r#""linux-x86_64""#);
    let ready =
        format!("hgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --body done");
    for (i, (flags, _)) in refused.iter().enumerate() {
        text += &format!("\nif {ready} {flags} >bad-{i} 2>&1; then exit 1; fi");
    }
    text += "\nif hgl-ai note send --kind ready --headline Sooner. --unit absent --body done >absent 2>&1; then exit 1; fi";
    text += "\nif hgl-ai note send --kind done --platform linux --body done >kind 2>&1; then exit 1; fi";
    // Without a headline, or with one that is too long, in the same turn.
    let bare = ready.replace(" --headline Sooner.", "");
    text += &format!("\nif {bare} >no-headline 2>&1; then exit 1; fi");
    let long = "x".repeat(161);
    text += &format!("\nif {bare} --headline {long} >long 2>&1; then exit 1; fi");
    text += &format!("\n{ready} >ack");
    let f = agent(&text);
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
    for (i, (flags, why)) in refused.iter().enumerate() {
        let got = said(&format!("bad-{i}"));
        assert!(got.contains(why), "{flags}: {got}");
    }
    assert!(said("absent").contains("no units/absent/unit.toml"));
    assert!(said("kind").contains("for a Ready alone"));
    for file in ["no-headline", "long"] {
        let why = said(file);
        assert!(
            why.contains("--headline: one line of at most 160 characters"),
            "{why}"
        );
    }
    let ack = said("ack");
    assert!(
        ack.contains("coordinator (linux, x86_64) deferred") && ack.contains("no result"),
        "{ack}"
    );
    let builds = r["messages"].as_array().unwrap().iter();
    let builds = builds.filter(|m| m["kind"] == "req.builder.run");
    assert_eq!(builds.count(), 1);
}

/// The answer in the turn is of the files then. What counts is the commit that was pushed.
#[test]
fn a_unit_that_lost_the_platform_by_the_round_end_gets_no_build() {
    let f = agent(&format!(
        "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --platform macos --body done --json >ack\n{}",
        unit(r#""macos-arm64""#),
        unit(r#""linux-x86_64""#)
    ));
    let r = f.turn(&assign());
    assert_eq!(read(f.root.join("ack"))["build"]["platform"], "macos");
    assert_eq!(r["outcome"], "failed", "{r}");
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(why.contains("no macos platform"), "{why}");
    assert!(find(&r, "req.builder.run").is_none());
    f.pushed(&r);
}

#[test]
fn a_followup_names_the_unit_and_only_the_built_processor_makes_ready() {
    let f = agent(&format!(
        "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --body done --json >ack",
        unit(r#""linux-x86_64""#)
    ));
    let first = f.turn(&assign());
    let prompt = || fs::read_to_string(f.root.join("prompt")).unwrap();
    assert!(!prompt().contains("--unit"), "{}", prompt());
    let build = &find(&first, "req.builder.run").unwrap()["body"];
    let mut pass = f.ready_pass(&first["handoff"], &build["id"]);
    for key in ["platform", "arch"] {
        pass["notes"][0]["matched"][key] = build[key].clone();
        pass["notes"][0]["note"]["body"][key] = build[key].clone();
    }
    for (key, other) in [("platform", "macos"), ("arch", "aarch64")] {
        let mut bad = pass.clone();
        bad["notes"][0]["note"]["body"][key] = json!(other);
        let output = f.command(&bad).output().unwrap();
        assert!(!output.status.success(), "{key}: {output:?}");
    }
    assert!(find(&f.turn(&pass), "evt.roles.ready").is_some());
    assert_eq!(f.run.runs().len(), 1);

    let mut next = assign();
    next["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    next["handoff"] = json!({"revision":1,"record":first["handoff"]});
    f.turn(&next);
    let text = prompt();
    assert!(
        text.contains("Your branch changes the unit `coordinator`")
            && text.contains("--unit coordinator --body-file -")
            && text.contains("The default is linux-x86_64"),
        "{text}"
    );
}

/// hgl-ai#7376: the line of the run that the result is of, in the Ready and for the author.
#[test]
fn a_result_names_the_steps_for_a_platform_that_a_ready_of_the_unit_can_choose() {
    let f = agent(&format!(
        "{}\nprintf '{}' >work/demo-12/src/units/{UNIT}/tests.toml\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --platform linux --body done --json >ack",
        unit(r#""linux-x86_64", "macos-arm64""#),
        STEPS.replace('\n', "\\n")
    ));
    let first = f.turn(&assign());
    let build = find(&first, "req.builder.run").unwrap()["body"].clone();
    let line = "Not run here: notary, macos; registry, windows (this unit does not list it).";
    f.built_as(&build, json!({"unit":UNIT}));
    let pass = f.result_of(&first, &build, "20261219T120000Z-host-a-impl-demo-12-1-3");
    assert!(f.ready_text(&pass).contains(line));
    // Without the record of that build nothing is named.
    f.built_as(&build, json!({"unit":UNIT,"id":"20261219-085000-4c2a20"}));
    assert!(!f.ready_text(&pass).contains("Not run here"));

    // A failed run goes to the author, who can change the head. So it comes last.
    let mut fail = f.result_of(&first, &build, "20261219T110000Z-host-a-impl-demo-12-1-2");
    let body = &mut fail["notes"][0]["note"]["body"];
    body["status"] = json!("fail");
    body["tests"]["failed"] = json!(1);
    body["steps"][0]["status"] = json!("fail");
    f.built_as(&build, json!({"unit":UNIT}));
    f.bound(&fail, accept);
    let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
    assert_eq!(prompt.matches(line).count(), 1, "{prompt}");
}

/// The change of a repository is compared as the builder did it.
#[test]
fn a_result_of_a_repository_names_what_its_plan_has_on_another_platform() {
    let f = Fixture::new();
    let start = f.head();
    f.commit_text("releases/1.md", "one\n", "q12-fix");
    let cut = f.head();
    let steps = "[release]\npaths = ['releases']\nsteps = ['night']\n".to_owned()
        + &[
            ("src", "paths = ['src/**']"),
            ("docs", "paths = ['docs/**']"),
            ("main", "on = ['main']"),
            ("night", "on = ['nightly']"),
        ]
        .map(|(name, more)| {
            format!("[[step]]\nname = '{name}'\nrun = 'a'\nplatforms = ['macos']\n{more}\n")
        })
        .concat();
    f.commit_text("tests.toml", &steps, "q12-fix");
    let tests = f.head();
    f.commit_text("src/a", "a\n", "q12-fix");
    let first = f.turn(&assign());
    let build = find(&first, "req.builder.run").unwrap()["body"].clone();
    let pass = f.result_of(&first, &build, "20261219T110000Z-host-a-impl-demo-12-1-2");
    for (compared, named) in [
        (
            Some(&tests),
            "src, macos; docs, macos (the change does not touch its paths).",
        ),
        // Its own tests.toml: no path leaves out a step.
        (Some(&cut), "src, macos; docs, macos."),
        // A release cut runs as the night does.
        (Some(&start), "src, macos; docs, macos; night, macos."),
        (None, "src, macos; docs, macos; night, macos."),
    ] {
        let mut more = json!({"unit":"repository","test_plan":[]});
        if let Some(compared) = compared {
            more["compared"] = json!(compared);
        }
        f.built_as(&build, more);
        let text = f.ready_text(&pass);
        assert!(
            text.contains(&format!("Not run here: {named}")),
            "{compared:?}: {text}"
        );
    }
}

/// A run that was asked in full has no path filter, and a submodule that Git is told to
/// ignore is a change all the same.
#[test]
fn a_result_of_a_repository_is_compared_with_the_builders_options() {
    let f = Fixture::new();
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let link = |to: &str| {
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{to},dep"),
        ])
    };
    let steps = [
        ("docs", "paths = ['docs/**']"),
        ("night", "on = ['nightly']"),
    ]
    .map(|(name, more)| {
        format!("[[step]]\nname = '{name}'\nrun = 'a'\nplatforms = ['macos']\n{more}\n")
    });
    let tests = "[release]\npaths = ['dep']\nsteps = ['night']\n".to_owned() + &steps.concat();
    f.commit_text("tests.toml", &tests, "q12-fix");
    let modules = "[submodule \"dep\"]\n\tpath = dep\n\turl = ./dep\n\tignore = all\n";
    f.commit_text(".gitmodules", modules, "q12-fix");
    fs::create_dir(f.src.join("dep")).unwrap();
    for to in ["1", "2"] {
        link(&to.repeat(40));
        git(&["commit", "-q", "-m", to]);
    }
    git(&["push", "-q", "origin", "HEAD:q12-fix"]);
    let (moved, before) = (f.head(), git(&["rev-parse", "HEAD~1"]).trim().to_owned());

    let first = f.turn(&assign());
    let build = find(&first, "req.builder.run").unwrap()["body"].clone();
    let pass = f.result_of(&first, &build, "20261219T110000Z-host-a-impl-demo-12-1-2");
    let no = "docs, macos (the change does not touch its paths).";
    let full = json!({"body":{"full":true}});
    for (compared, asked, named) in [
        (&before, json!({}), "docs, macos; night, macos."),
        (&moved, json!({}), no),
        (&moved, json!({"request":full}), "docs, macos."),
        (&moved, json!({"event":full}), "docs, macos."),
    ] {
        let more = json!({"unit":"repository","test_plan":[],"compared":compared,"asked":asked});
        f.built_as(&build, more);
        let text = f.ready_text(&pass);
        assert!(
            text.contains(&format!("Not run here: {named}")),
            "{asked}: {text}"
        );
    }
}

#[test]
fn a_refused_push_sends_no_build() {
    let f = agent(&format!(
        "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --body done --json >ack",
        unit(r#""linux-x86_64""#)
    ));
    script(&f.forge.join("hooks/pre-receive"), "exit 1");
    let r = f.turn(&assign());
    assert_eq!(read(f.root.join("ack"))["deferred"], true);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], false);
    assert!(find(&r, "req.builder.run").is_none());
    assert!(r["failure"].get("ready_refused").is_none(), "{r}");
}

/// hgl-ai#6699: the choice was good when the command took it, and is not at the pushed head.
#[test]
fn a_choice_that_the_pushed_head_does_not_allow_is_stated_as_a_refused_ready() {
    let f = agent(&format!(
        "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --platform linux --body done --json >ack\n{}",
        unit(r#""linux-x86_64""#),
        unit(r#""windows-x86_64""#)
    ));
    let r = f.turn(&assign());
    assert_eq!(read(f.root.join("ack"))["deferred"], true);
    f.pushed(&r);
    refused_ready(&f, &r, "it has no linux platform, only: windows-x86_64");
}

/// Steps for each platform.
const STEPS: &str = r#"[[step]]
name = "unit"
run = "unit"
[[step]]
name = "notary"
run = "notary"
platforms = ["macos"]
[[step]]
name = "registry"
run = "registry"
platforms = ["windows"]
"#;

impl Fixture {
    /// The turn `id` with the pass on Linux of `build`, the Ready of the turn `first`.
    fn result_of(&self, first: &Value, build: &Value, id: &str) -> Value {
        let mut pass = self.ready_pass(&first["handoff"], &build["id"]);
        pass["turn_id"] = json!(id);
        for (key, value) in [("platform", "linux"), ("arch", "x86_64")] {
            pass["notes"][0]["matched"][key] = json!(value);
            pass["notes"][0]["note"]["body"][key] = json!(value);
        }
        pass
    }

    /// The builder's record of `build` with `more`, for a bridge to read.
    pub(super) fn built_as(&self, build: &Value, more: Value) {
        let mut record = json!({"id":build["id"],"repo":"demo","head":self.head()});
        for (key, value) in more.as_object().unwrap() {
            record[key] = value.clone();
        }
        let name = format!("doc.builder.build.{}", build["id"].as_str().unwrap());
        fs::create_dir_all(self.root.join("records")).unwrap();
        fs::write(self.root.join("records").join(name), record.to_string()).unwrap();
    }

    /// The text of the Ready that `pass` makes.
    fn ready_text(&self, pass: &Value) -> String {
        let (r, _) = self.bound(pass, accept);
        let ready = find(&r, "evt.roles.ready").unwrap_or_else(|| panic!("no Ready: {r}"));
        ready["body"]["text"].as_str().unwrap().to_owned()
    }

    /// Commits `file` on the branch and pushes it to `to` as well.
    fn commit(&self, file: &str, to: &str) {
        self.commit_text(file, "platforms = [\"linux-x86_64\"]\n", to);
    }

    fn commit_text(&self, file: &str, text: &str, to: &str) {
        let path = self.src.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        self.git.run(&self.src, ["add", "-A"]).unwrap();
        self.git
            .run(&self.src, ["commit", "-q", "-m", file])
            .unwrap();
        let to = format!("HEAD:{to}");
        self.git
            .run(&self.src, ["push", "-q", "origin", &to])
            .unwrap();
    }
}

#[test]
fn a_repository_without_units_asks_for_repository() {
    let ready = "hgl-ai note send --kind ready --headline Sooner. --body done";
    for (flags, platform) in [
        ("", None),
        ("--unit repository", None),
        ("--platform linux", Some("linux")),
    ] {
        let f = agent(&format!(
            "for name in hgl_std hgl_core hgl-compiler hgraph hgl_jetbrains_plugin; do\n\
             if {ready} --unit $name >>bad 2>&1; then exit 1; fi\ndone\n\
             {ready} {flags} --json >ack"
        ));
        // Sources of that name are no unit.
        f.commit("units/si/lib.hgl", "main");
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        let body = &find(&r, "req.builder.run").unwrap()["body"];
        assert_eq!(body["unit"], "repository");
        assert_eq!(body["head"], json!(f.head()));
        assert_eq!(body.get("platform"), platform.map(|p| json!(p)).as_ref());
        assert!(body.get("arch").is_none(), "{body}");
        let bad = fs::read_to_string(f.root.join("bad")).unwrap();
        assert_eq!(bad.matches("has no units").count(), 5, "{bad}");
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert!(!prompt.contains("--unit"), "{prompt}");
    }
}

#[test]
fn a_change_outside_the_units_is_offered_the_build_of_the_repository() {
    let offer = "--headline \"TEXT\" --unit repository --body-file -`";
    for (files, offered) in [
        (&["integration/tests/a.rs"][..], true),
        (&["integration/tests/a.rs", "kit/src/a.rs"], false),
        (&["integration/tests/a.rs", "contracts/README.md"], false),
        (&["integration/tests/a.rs", "units/coordinator/a.rs"], false),
    ] {
        let f = agent(
            "if hgl-ai note send --kind ready --headline Sooner. --body done >bad 2>&1; then exit 1; fi\n\
             hgl-ai note send --kind ready --headline Sooner. --unit repository --body done --json >ack",
        );
        f.commit("units/coordinator/unit.toml", "main");
        for file in files {
            f.commit(file, "q12-fix");
        }
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], "clean", "{r}");
        let prompt = fs::read_to_string(f.root.join("prompt")).unwrap();
        assert_eq!(prompt.contains(offer), offered, "{files:?}: {prompt}");
        let bad = fs::read_to_string(f.root.join("bad")).unwrap();
        assert!(bad.contains("name the build unit with --unit"), "{bad}");
        let body = &find(&r, "req.builder.run").unwrap()["body"];
        assert_eq!(body["unit"], "repository");
        assert!(body.get("platform").is_none(), "{body}");
    }
}

/// hgl-ai#2690: the kit with the locks that its dependencies refresh, and the contracts.
#[test]
fn a_change_of_the_kit_or_the_contracts_asks_for_that_target() {
    let (here, default) = match local() {
        ("macos", "aarch64") => (("macos", "aarch64"), "macos-arm64"),
        _ => (("linux", "x86_64"), "linux-x86_64"),
    };
    let refresh = [
        "kit/Cargo.lock",
        "units/coordinator/Cargo.lock",
        "units/cap/Cargo.lock",
    ];
    for (area, files, flag, offered, expected) in [
        ("contracts", &["contracts/a.json"][..], "", true, here),
        ("kit", &["kit/src/a.rs"], "", true, here),
        ("kit", &refresh, "", true, here),
        (
            "kit",
            &refresh,
            "--platform macos",
            true,
            ("macos", "aarch64"),
        ),
        // The builder refuses these. Roles offers no target of its own choice.
        ("kit", &["kit/src/a.rs", refresh[1]], "", false, here),
        (
            "contracts",
            &["contracts/a.json", "units/cap/a.rs"],
            "",
            false,
            here,
        ),
    ] {
        let ready = "hgl-ai note send --kind ready --headline Sooner. --body done";
        let other = if area == "kit" { "contracts" } else { "kit" };
        let f = agent(&format!(
            "if {ready} --unit {area} --platform windows >os 2>&1; then exit 1; fi\n\
             if {ready} --unit {other} >other 2>&1; then exit 1; fi\n\
             {ready} --unit {area} {flag} --json >ack"
        ));
        for unit in ["cap", "coordinator"] {
            f.commit(&format!("units/{unit}/unit.toml"), "main");
        }
        // A refresh changes locks that are there.
        for lock in files.iter().filter(|file| file.ends_with(".lock")) {
            f.commit_text(lock, "old\n", "main");
        }
        for file in files {
            f.commit(file, "q12-fix");
        }
        let r = f.turn(&assign());
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
        assert!(
            said("os").contains("only: linux-x86_64, macos-arm64"),
            "{}",
            said("os")
        );
        // Another repository can have no such directory.
        assert!(
            said("other").contains(&format!("there is no {other}/")),
            "{}",
            said("other")
        );
        let offer = format!(
            "Your branch changes `{area}/`. Ask with `hgl-ai note send --kind ready --headline \"TEXT\" --unit {area} --body-file -`, the body on stdin. The default is {default}."
        );
        assert_eq!(said("prompt").contains(&offer), offered, "{files:?}");
        let builds = r["messages"].as_array().unwrap().iter();
        let builds: Vec<_> = builds.filter(|m| m["kind"] == "req.builder.run").collect();
        assert_eq!(builds.len(), 1);
        let body = &builds[0]["body"];
        let target = expected_target(area, expected, flag.is_empty());
        for key in ["unit", "platform", "arch", "ready_alternatives"] {
            assert_eq!(body.get(key), target.get(key), "{files:?} {flag}");
        }
        assert_eq!(
            (&body["head"], &body["purpose"], &body["test"]),
            (&json!(f.head()), &json!("ready"), &json!({"release":true}))
        );
        assert_eq!(read(f.root.join("ack"))["build"], target);
        assert!(find(&r, "evt.roles.ready").is_none());

        // Only the matched pass of that build makes the one Ready.
        let mut pass = f.ready_pass(&r["handoff"], &body["id"]);
        if let Some(pairs) = body.get("ready_alternatives") {
            pass["notes"][0]["matched"]["ready_alternatives"] = pairs.clone();
        }
        for key in ["platform", "arch"] {
            pass["notes"][0]["matched"][key] = body[key].clone();
            pass["notes"][0]["note"]["body"][key] = body[key].clone();
        }
        let mut other_cpu = pass.clone();
        other_cpu["notes"][0]["note"]["body"]["arch"] = json!("arm");
        assert!(!f.command(&other_cpu).output().unwrap().status.success());
        let r = f.turn(&pass);
        let sent = r["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 1, "{r}");
        assert_eq!(sent[0]["kind"], "evt.roles.ready");
        assert!(sent[0]["about"]["head"] == json!(f.head()));
    }
}

/// The builder refuses a unit that the change is not of, which an older pass may not hide
/// (hgl-ai#8336).
#[test]
fn a_ready_for_another_unit_at_a_passed_head_goes_to_the_builder() {
    let f = agent(&format!(
        "{}\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --body done --json >ack",
        unit(r#""linux-x86_64""#)
    ));
    let first = f.turn(&assign());
    let build = &find(&first, "req.builder.run").unwrap()["body"];
    assert_eq!(build["unit"], UNIT);
    let mut pass = f.result_of(&first, build, "20261219T110000Z-host-a-impl-demo-12-1-2");
    pass["notes"][0]["note"]["body"]["unit"] = json!(UNIT);
    assert!(find(&f.turn(&pass), "evt.roles.ready").is_some());
    for (n, unit, builds) in [(3, UNIT, false), (4, "repository", true)] {
        f.model(&format!(
            "hgl-ai note send --kind ready --headline Clearer. --unit {unit} --body Words. >../../../ack"
        ));
        let mut req = super::main_moved::said();
        req["turn_id"] = json!(format!("20261219T120000Z-host-a-impl-demo-12-1-{n}"));
        let r = f.turn(&req);
        assert_eq!(r["round_end"]["head"], first["round_end"]["head"], "{r}");
        assert_eq!(find(&r, "evt.roles.ready").is_none(), builds, "{r}");
        let asked = find(&r, "req.builder.run").map(|m| &m["body"]["unit"]);
        assert_eq!(asked, builds.then_some(&json!(unit)), "{r}");
    }
}

/// What the coordinator waits for in the worker's place (hgl-ai#8336).
#[test]
fn a_blocked_note_goes_out_with_what_it_waits_for() {
    let f = Fixture::new();
    f.model(
        "if hgl-ai note send --kind blocked --waits-for demo#12 --body x >../../../bad 2>&1; then exit 1; fi\n\
         hgl-ai note send --kind blocked --waits-for demo#41 --waits-for 'operator:Sign in.' --body Waits. >../../../ack",
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let blocked = find(&r, "evt.roles.blocked").unwrap_or_else(|| panic!("{r}"));
    let list = json!([{"issue":{"repo":"demo","issue":41}},{"operator":"Sign in."}]);
    assert_eq!(blocked["body"], json!({"text":"Waits.","waits_for":list}));
}

/// No part of the farm starts a helper, so an ask for one is refused in the turn, and
/// nothing goes out that would wait for a report (hgl-ai#4206).
#[test]
fn an_ask_for_a_helper_is_refused_at_once_with_its_reason() {
    let asks = [
        ("debug", "no debugger can be started"),
        ("write-tests", "no test writer can be started"),
    ];
    let mut text = unit(r#""linux-x86_64""#);
    for (kind, _) in asks {
        let send = format!("hgl-ai note send --kind {kind} --build 20261218-170500-9c2e41");
        text += &format!("\nif {send} --body look >no-{kind} 2>&1; then exit 1; fi");
    }
    text += &format!(
        "\nhgl-ai note send --kind ready --headline Sooner. --unit {UNIT} --body done >ack"
    );
    let f = agent(&text);
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    for (kind, why) in asks {
        let said = fs::read_to_string(f.root.join(format!("no-{kind}"))).unwrap();
        assert!(said.contains(why), "{said}");
    }
    assert!(find(&r, "evt.roles.asked").is_none(), "{r}");
}
