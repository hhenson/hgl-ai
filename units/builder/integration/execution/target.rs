//! hgl-ai#2688: a gate or Ready build of hgl-ai is of the unit that the change is one of,
//! and a target without a recipe on main has the reviewed plan that main holds.
use super::*;
use crate::lane::Prepared;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};

pub(super) const HOME: &str = "hgl-ai";
const PLANS: &str = "units/builder/plans/hgl-ai";

fn recipe(unit: &str, steps: &str) -> String {
    format!("repo='{HOME}'\nunit='{unit}'\n{steps}")
}

fn step(name: &str) -> String {
    format!("[[step]]\nname='{name}'\nrun='pwd >> $HGL_AI_BUILD_DIR/ran'\n")
}

pub(super) struct Home {
    _place: tempfile::TempDir,
    pub(super) memory: MemoryHub,
    pub(super) clock: ScriptedClock,
    pub(super) site: Site,
    pub(super) origin: std::path::PathBuf,
    /// The gate's commit for each base and head.
    merged: RefCell<HashMap<(String, String), String>>,
    /// How often git merged.
    merges: Cell<usize>,
}

impl Home {
    pub(super) async fn new() -> Self {
        let place = tempfile::tempdir().unwrap();
        let (memory, clock) = fleet();
        let mut site = Site::new(&memory, LINUX).await;
        let root = site.root.path().canonicalize().unwrap();
        // A test can leave the answer of a link's program beside it. A build runs a copy of
        // the installed program, so that one only starts the link.
        let link = root.join("played-checks");
        let played = Path::new("tests/support/checks").canonicalize().unwrap();
        std::os::unix::fs::symlink(played, &link).unwrap();
        let checks = root.join("checks");
        let text = format!("#!/bin/sh\nexec '{}' \"$@\"\n", link.display());
        crate::program::executable(&checks, &text);
        site.set_checks(checks).await;
        // A builder that starts asks tree for its list before a build is asked for.
        site.install_tree();
        let origin = place.path().join(HOME);
        for (path, text) in [
            ("README.md", "a\n"),
            ("kit/Cargo.toml", "a\n"),
            ("kit/Cargo.lock", "a\n"),
            ("kit/src/lib.rs", "a\n"),
            ("contracts/demo/a.json", "{}\n"),
        ] {
            write(&origin, path, text);
        }
        for unit in ["demo", "next"] {
            let dir = format!("units/{unit}");
            for (file, text) in [
                ("recipe.toml", recipe(unit, &step("compile"))),
                ("tests.toml", recipe(unit, &step("test"))),
                ("unit.toml", format!("name='{unit}'\n")),
                ("Cargo.lock", "a\n".into()),
                ("src/lib.rs", format!("{unit}\n")),
            ] {
                write(&origin, &format!("{dir}/{file}"), &text);
            }
        }
        write(&origin, "recipe.toml", &recipe("repository", &step("root")));
        write(&origin, "tests.toml", &recipe("repository", &step("links")));
        for unit in ["kit", "contracts"] {
            let dir = format!("{PLANS}/{unit}");
            write(
                &origin,
                &format!("{dir}/recipe.toml"),
                &recipe(unit, &step("suite")),
            );
            write(
                &origin,
                &format!("{dir}/tests.toml"),
                &recipe(unit, &step("test")),
            );
        }
        git(&origin, &["init", "-b", "main"]);
        commit(&origin, "first");
        Self {
            _place: place,
            memory,
            clock,
            site,
            origin,
            merged: RefCell::default(),
            merges: Cell::default(),
        }
    }

    pub(super) fn main(&self) -> String {
        git(&self.origin, &["rev-parse", "main"])
    }

    /// Main itself moves.
    pub(super) fn land(&self, files: &[(&str, &str)]) -> String {
        for (path, text) in files {
            write(&self.origin, path, text);
        }
        commit(&self.origin, "landed")
    }

    /// A commit on a branch from `at`. No text: the file goes.
    fn change_at(&self, at: &str, files: &[(&str, Option<&str>)]) -> String {
        git(&self.origin, &["switch", "-qC", "topic", at]);
        for (path, text) in files {
            match text {
                Some(text) => write(&self.origin, path, text),
                None => fs::remove_file(self.origin.join(path)).unwrap(),
            }
        }
        git(&self.origin, &["add", "-A"]);
        git(&self.origin, &["commit", "--allow-empty", "-qm", "change"]);
        let head = git(&self.origin, &["rev-parse", "HEAD"]);
        git(&self.origin, &["switch", "-q", "main"]);
        head
    }

    pub(super) fn change(&self, files: &[(&str, Option<&str>)]) -> String {
        self.change_at("main", files)
    }

    /// The merge of `head` into main, which is at `base`. It is made once.
    fn merged(&self, base: &str, head: &str) -> String {
        let key = (base.to_owned(), head.to_owned());
        if let Some(merged) = self.merged.borrow().get(&key) {
            return merged.clone();
        }
        git(&self.origin, &["switch", "-qC", "merged", base]);
        git(
            &self.origin,
            &["merge", "-q", "--no-ff", "-m", "gate", head],
        );
        let merged = git(&self.origin, &["rev-parse", "HEAD"]);
        git(&self.origin, &["switch", "-q", "main"]);
        self.merges.set(self.merges.get() + 1);
        self.merged.borrow_mut().insert(key, merged.clone());
        merged
    }

    pub(super) fn asked(&self, purpose: &str, unit: &str, id: &str, head: &str) -> Value {
        let base = self.main();
        let at = if purpose == "gate" {
            self.merged(&base, head)
        } else {
            head.to_owned()
        };
        let key = format!("{LINUX}={HOME}=12");
        self.site.give(&self.origin, HOME, &key, &at);
        if purpose == "gate" {
            let mut ask = gate(HOME, id, head, &base);
            ask.body["unit"] = unit.into();
            return json!({"request":ask.to_json()});
        }
        let mut b = super::super::ask(HOME, id, head);
        b["unit"] = unit.into();
        b["purpose"] = purpose.into();
        json!({"request":{"body":b}})
    }

    /// What a build of it would run, without the run.
    pub(super) fn prepare(
        &self,
        purpose: &str,
        unit: &str,
        head: &str,
    ) -> anyhow::Result<Prepared> {
        self.prepare_with(purpose, unit, head, |_| {})
    }

    pub(super) fn prepare_with_programs(
        &self,
        purpose: &str,
        unit: &str,
        head: &str,
        programs: &[crate::lane::Landed],
    ) -> anyhow::Result<Prepared> {
        let asked = self.asked(purpose, unit, FIRST, head);
        let worker = &self.site.worker;
        let row = worker.initial(self.site.h.as_ref(), FIRST, asked);
        let job = worker.lane.prepare(&row, programs, &Default::default());
        assert!(worker.lane.free_owned(FIRST).unwrap());
        job
    }

    fn prepare_with(
        &self,
        purpose: &str,
        unit: &str,
        head: &str,
        edit: impl FnOnce(&mut Value),
    ) -> anyhow::Result<Prepared> {
        let mut asked = self.asked(purpose, unit, FIRST, head);
        edit(&mut asked["request"]["body"]);
        let worker = &self.site.worker;
        let row = worker.initial(self.site.h.as_ref(), FIRST, asked);
        let job = worker.lane.prepare(&row, &[], &Default::default());
        assert!(worker.lane.free_owned(FIRST).unwrap());
        job
    }

    fn refused(&self, purpose: &str, unit: &str, head: &str) -> String {
        match self.prepare(purpose, unit, head) {
            Ok(_) => panic!("{purpose} of {unit} is taken"),
            Err(error) => format!("{error:#}"),
        }
    }

    pub(super) async fn build(&self, purpose: &str, unit: &str, id: &str, head: &str) -> Value {
        self.site.build(self.asked(purpose, unit, id, head)).await
    }

    fn answer(&self, exit: i32, text: &str) {
        let root = self.site.root.path();
        fs::write(root.join("change-answer.json"), text).unwrap();
        fs::write(root.join("change-answer.exit"), exit.to_string()).unwrap();
    }
}

impl Site {
    pub(super) async fn set_checks(&mut self, checks: std::path::PathBuf) {
        let mut cfg = self.worker.lane.cfg.clone();
        cfg.checks = checks;
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.exec = self.worker.lane.exec.clone();
        lane.arch = self.worker.lane.arch.clone();
        self.worker = Worker::new(lane);
    }
}

const TARGETS: [&str; 6] = ["demo", "next", "kit", "contracts", "repository", "fresh"];

/// Each change with the units that a Ready build and a gate may be of.
type Case = (
    &'static [(&'static str, Option<&'static str>)],
    &'static [&'static str],
    &'static [&'static str],
);
const CASES: [Case; 11] = [
    (
        &[("units/demo/src/lib.rs", Some("b"))],
        &["demo"],
        &["demo"],
    ),
    (
        &[(
            "units/demo/tests.toml",
            Some("repo='hgl-ai'\nunit='demo'\n"),
        )],
        &["demo"],
        &["demo"],
    ),
    // Every unit builds against the kit.
    (
        &[("kit/src/lib.rs", Some("b"))],
        &["kit"],
        &["demo", "next", "kit"],
    ),
    (
        &[
            ("kit/Cargo.toml", Some("b")),
            ("kit/Cargo.lock", Some("b")),
            ("units/demo/Cargo.lock", Some("b")),
        ],
        &["kit"],
        &["demo", "next", "kit"],
    ),
    (
        &[("contracts/demo/a.json", Some("[]"))],
        &["contracts"],
        &["contracts"],
    ),
    (
        &[("README.md", Some("b"))],
        &["repository"],
        &["repository"],
    ),
    // The candidate's own plans are a change of the builder, and of nothing else.
    (
        &[("units/builder/plans/hgl-ai/kit/tests.toml", Some("b"))],
        &[],
        &[],
    ),
    (
        &[
            ("kit/src/lib.rs", Some("b")),
            ("units/builder/plans/hgl-ai/kit/tests.toml", Some("b")),
        ],
        &[],
        &[],
    ),
    // A file that moves is a change of both places.
    (
        &[
            ("units/demo/src/lib.rs", None),
            ("units/next/src/more.rs", Some("demo\n")),
        ],
        &[],
        &[],
    ),
    (
        &[
            ("kit/src/lib.rs", Some("b")),
            ("units/demo/src/lib.rs", Some("b")),
        ],
        &[],
        &[],
    ),
    (&[], &[], &[]),
];

/// `foreign`: of how many units that no build may be of, for each change.
fn only_the_targets_of_a_change_are_taken(home: &Home, foreign: usize) {
    for (files, ready, gate) in CASES {
        let head = home.change(files);
        let merges = home.merges.get();
        let other = TARGETS.iter().filter(|unit| !gate.contains(unit));
        for &unit in gate.iter().chain(other.take(foreign)) {
            for (purpose, taken) in [("ready", ready), ("gate", gate)] {
                let job = home.prepare(purpose, unit, &head);
                let why = job.as_ref().err().map(|e| format!("{e:#}"));
                assert_eq!(
                    job.is_ok(),
                    taken.contains(&unit),
                    "{files:?} {purpose} {unit} {why:?}"
                );
                // No recipe was read before the target was refused.
                let wrong = |e: &anyhow::Error| e.is::<crate::lane::WrongTarget>();
                assert!(
                    job.as_ref().err().is_none_or(wrong),
                    "{files:?} {purpose} {unit} {why:?}"
                );
            }
        }
        assert_eq!(home.merges.get() - merges, 1, "{files:?} is merged once");
    }
}

#[tokio::test]
async fn a_proof_is_only_of_a_target_of_the_change() {
    let home = Home::new().await;
    only_the_targets_of_a_change_are_taken(&home, TARGETS.len());
    let head = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    let why = home.refused("gate", "next", &head);
    assert_eq!(why, "the change is one of demo, not of next");
    // A role's other builds stay its own choice.
    let job = home.prepare("iterate", "next", &head).unwrap();
    assert!(job.reviewed.is_none());
}

/// The same table with the program of `units/checks`, which the others play.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_checks_choose_the_same_targets() {
    let mut home = Home::new().await;
    let checks = crate::integration::real_program("checks", "hgl-ai-checks");
    home.site.set_checks(checks.into()).await;
    only_the_targets_of_a_change_are_taken(&home, 1);
}

#[tokio::test]
async fn the_change_is_the_merged_tree_on_its_base_and_ready_starts_where_it_left_main() {
    let home = Home::new().await;
    let left = home.main();
    // Main moves in another unit after the branch left it.
    home.land(&[("units/next/src/lib.rs", "landed")]);
    let head = home.change_at(
        &left,
        &[
            ("units/demo/src/lib.rs", None),
            ("units/demo/src/new \"é\".rs", Some("demo\n")),
        ],
    );
    let expected = json!({
        "base":{"units/demo/src/lib.rs":"before"},
        "tree":{"units/demo/src/new \"é\".rs":"after"}});
    let mut contracts = Contracts::built().unwrap();
    for purpose in ["gate", "ready"] {
        let sent = home.site.root.path().join("change-request.json");
        let _ = fs::remove_file(&sent);
        home.prepare(purpose, "demo", &head).unwrap();
        let sent: Value = serde_json::from_slice(&fs::read(&sent).unwrap()).unwrap();
        assert_eq!(sent, expected, "{purpose}");
        let run = json!({"args":["change"],"request":sent,"exit":0,
            "result":{"areas":["units/demo"]}});
        let errors = contracts.check_value("cmd.checks.change.v1", &run);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test]
async fn an_answer_that_judges_nothing_or_refuses_is_no_proof() {
    let home = Home::new().await;
    let head = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    let good = r#"{"areas":["units/demo"],"findings":[]}"#;
    home.answer(0, good);
    home.prepare("gate", "demo", &head).unwrap();
    for (exit, text) in [
        (1, good),
        (3, good),
        (10, good),
        (0, ""),
        (0, "{}"),
        (0, r#"{"areas":[]}"#),
        (0, r#"{"areas":["units/demo","units/next"]}"#),
        (1, r#"{"error":"unreadable"}"#),
    ] {
        home.answer(exit, text);
        for purpose in ["gate", "ready"] {
            home.refused(purpose, "demo", &head);
        }
    }
}

#[tokio::test]
async fn the_kit_and_the_contracts_have_the_plan_of_the_pinned_main() {
    let home = Home::new().await;
    for (unit, file) in [
        ("kit", "kit/src/lib.rs"),
        ("contracts", "contracts/demo/a.json"),
    ] {
        let head = home.change(&[(file, Some("b"))]);
        let main = home.main();
        for purpose in ["ready", "gate"] {
            let job = home.prepare(purpose, unit, &head).unwrap();
            assert_eq!(job.checked_base, main);
            let names: Vec<_> = job.recipe.steps.iter().map(|s| s.name.as_str()).collect();
            let checks = [
                "checks-change",
                "checks-contracts",
                "checks-units",
                "checks-literals",
            ];
            assert_eq!(names, [&checks[..], &["suite"]].concat());
            // Both suites are in the kit's package.
            assert_eq!(job.recipe.steps[4].cwd, "kit/.");
            assert_eq!(job.reviewed.unwrap().tests, recipe(unit, &step("test")));
            assert_eq!(job.ready_key.is_some(), purpose == "ready");
            // No narrower proof, and no artifact.
            let narrow = home.prepare_with(purpose, unit, &head, |b| b["steps"] = json!(["suite"]));
            let why = narrow.err().unwrap().to_string();
            assert_eq!(
                why,
                format!("a gate or Ready build of {unit} runs every step")
            );
        }
    }
    // The candidate cannot bring a recipe of its own.
    let own = recipe("kit", "[[step]]\nname='mine'\nrun='true'\n");
    let head = home.change(&[
        ("kit/recipe.toml", Some(&own)),
        ("kit/tests.toml", Some(&own)),
    ]);
    let job = home.prepare("ready", "kit", &head).unwrap();
    assert_eq!(job.recipe.steps[4].name, "suite");
    // A step of the plan cannot lead back to a file of the candidate.
    home.land(&[(
        &format!("{PLANS}/kit/recipe.toml"),
        &recipe("kit", "[[step]]\nname='suite'\nrun='sh gate.sh'\n"),
    )]);
    let head = home.change(&[("kit/gate.sh", Some("true"))]);
    let why = home.refused("gate", "kit", &head);
    assert_eq!(
        why,
        "step suite names gate.sh, which is not in its reviewed plan"
    );
    // Nor is a pin the candidate's (hgl-ai#4140).
    let pinned = |rev: char| {
        let rev = rev.to_string().repeat(40);
        let pin = format!("[[git]]\nname='compiler'\nrepo='hgl-compiler'\nrev='{rev}'\n");
        recipe("kit", &(pin + &step("suite")))
    };
    home.land(&[(&format!("{PLANS}/kit/recipe.toml"), &pinned('a'))]);
    let head = home.change(&[("kit/recipe.toml", Some(&pinned('b')))]);
    for purpose in ["ready", "gate"] {
        let job = home.prepare(purpose, "kit", &head).unwrap();
        assert_eq!(job.recipe.git_dependencies[0].rev, "a".repeat(40));
    }
}

/// A Ready branch from before the plan changed is built by the new plan. The work of a
/// tree follows each file of the plan, and nothing else of main.
#[tokio::test]
async fn the_work_follows_the_plan_of_main_and_not_the_branch() {
    let home = Home::new().await;
    let head = home.change(&[("kit/src/lib.rs", Some("b"))]);
    let keys = || {
        let job = home.prepare("ready", "kit", &head).unwrap();
        (
            job.work_key,
            home.prepare("ready", "kit", &head).unwrap().identity.key(),
        )
    };
    let first = keys();
    assert_eq!(keys(), first);
    home.land(&[("units/next/src/lib.rs", "landed")]);
    // The installed checks name main, so only the work stays the same.
    assert_eq!(keys().0, first.0);
    let tests = format!("{PLANS}/kit/tests.toml");
    home.land(&[(&tests, &recipe("kit", &(step("test") + &step("more"))))]);
    let second = keys();
    assert!(second.0 != first.0 && second.1 != first.1);
    let job = home.prepare("ready", "kit", &head).unwrap();
    assert!(job.reviewed.unwrap().tests.contains("more"));
    let build = format!("{PLANS}/kit/recipe.toml");
    home.land(&[(&build, &recipe("kit", &step("other")))]);
    let third = keys();
    assert!(third.0 != second.0 && third.1 != second.1);
    let job = home.prepare("ready", "kit", &head).unwrap();
    assert_eq!(job.recipe.steps[4].name, "other");
    // An older revision of the plan than main's cannot be asked for.
    let stale = home.prepare_with("ready", "kit", &head, |b| b["recipe_rev"] = 1.into());
    assert_eq!(stale.err().unwrap().to_string(), "stale recipe");
}

/// Its files as they were reviewed, and one of the unit's own.
fn first_unit() -> Vec<(String, String)> {
    let run = "[[step]]\nname='compile'\nrun='sh scripts/pack.sh >> $HGL_AI_BUILD_DIR/ran'\n";
    [
        (
            "unit.toml",
            "name='fresh'\nplatforms=['linux-x86_64']\n".into(),
        ),
        ("recipe.toml", recipe("fresh", run)),
        ("tests.toml", recipe("fresh", &step("test"))),
        ("scripts/pack.sh", "echo packed\n".into()),
        ("src/lib.rs", "fresh\n".into()),
    ]
    .map(|(path, text): (&str, String)| (path.to_owned(), text))
    .into()
}

impl Home {
    /// Land the reviewed plan of `fresh`.
    fn approve(&self) {
        for (path, text) in first_unit().iter().filter(|(p, _)| !p.starts_with("src")) {
            write(&self.origin, &format!("{PLANS}/fresh/{path}"), text);
        }
        commit(&self.origin, "plan");
    }

    /// The change that adds `fresh`, with `edits` over its files.
    fn fresh(&self, edits: &[(&str, Option<&str>)]) -> String {
        let mut files = first_unit();
        for (path, text) in edits {
            files.retain(|(p, _)| p != path);
            files.extend(text.map(|text| ((*path).into(), text.into())));
        }
        let files: Vec<_> = files
            .iter()
            .map(|(path, text)| (format!("units/fresh/{path}"), text))
            .collect();
        let files: Vec<_> = files
            .iter()
            .map(|(path, text)| (path.as_str(), Some(text.as_str())))
            .collect();
        self.change(&files)
    }
}

#[tokio::test]
async fn a_first_unit_builds_by_the_plan_that_landed_before_it() {
    let home = Home::new().await;
    let head = home.fresh(&[]);
    let none = format!("main has no recipe of fresh and no reviewed plan in {PLANS}/fresh");
    for purpose in ["ready", "gate"] {
        assert_eq!(home.refused(purpose, "fresh", &head), none);
    }
    // A plan that comes with the unit is the candidate's own.
    let mut both: Vec<(String, String)> = Vec::new();
    for (path, text) in first_unit() {
        both.push((format!("units/fresh/{path}"), text.clone()));
        both.push((format!("{PLANS}/fresh/{path}"), text));
    }
    let both: Vec<_> = both
        .iter()
        .map(|(p, t)| (p.as_str(), Some(t.as_str())))
        .collect();
    let why = home.refused("gate", "fresh", &home.change(&both));
    assert!(why.starts_with("checks change refuses the change"), "{why}");

    home.approve();
    let head = home.fresh(&[]);
    let ready = home.build("ready", "fresh", FIRST, &head).await;
    assert_eq!(ready["status"], "pass", "{ready}");
    let ran = home
        .site
        .root
        .path()
        .join(format!("{HOME}-place/build/ran"));
    assert_eq!(fs::read_to_string(&ran).unwrap(), "packed\n");
    let packed = home.site.packed(&ready);
    for file in ["tests.toml", "scripts/pack.sh"] {
        assert!(
            packed.contains(&format!("artifacts/pack/{file}")),
            "{packed:?}"
        );
    }
    // Ready on top of main answers its gate.
    let gate = home.build("gate", "fresh", SECOND, &head).await;
    assert_eq!(gate["reused"]["from"], FIRST, "{gate}");

    // Once it has landed it has its own recipe, whatever the plan still says.
    git(&home.origin, &["merge", "-q", "--ff-only", &head]);
    let own = recipe("fresh", &step("own"));
    home.land(&[("units/fresh/recipe.toml", &own)]);
    let head = home.change(&[("units/fresh/src/lib.rs", Some("b"))]);
    let job = home.prepare("gate", "fresh", &head).unwrap();
    assert!(job.reviewed.is_none());
    assert_eq!(job.recipe.steps[4].name, "own");
    // A recipe that is gone, or that nobody can read, makes it no first unit again.
    home.land(&[("units/fresh/recipe.toml", "broken")]);
    let head = home.fresh(&[]);
    home.refused("gate", "fresh", &head);
    git(&home.origin, &["rm", "-q", "units/fresh/recipe.toml"]);
    git(&home.origin, &["commit", "-qm", "gone"]);
    let head = home.fresh(&[]);
    let why = home.refused("gate", "fresh", &head);
    assert!(why.starts_with("cannot verify checkout"), "{why}");
}

#[tokio::test]
async fn a_first_unit_that_differs_from_its_plan_is_refused() {
    let home = Home::new().await;
    home.approve();
    let easy = recipe("fresh", "[[step]]\nname='compile'\nrun='true'\n");
    let not_reviewed = |path: &str| format!("units/fresh/{path} is not the reviewed one");
    for (path, text, why) in [
        (
            "recipe.toml",
            Some(easy.as_str()),
            not_reviewed("recipe.toml"),
        ),
        (
            "tests.toml",
            Some(easy.as_str()),
            not_reviewed("tests.toml"),
        ),
        (
            "unit.toml",
            Some("name='fresh'\n"),
            not_reviewed("unit.toml"),
        ),
        (
            "scripts/pack.sh",
            Some("true\n"),
            not_reviewed("scripts/pack.sh"),
        ),
        ("tests.toml", None, not_reviewed("tests.toml")),
        (
            "scripts/more.sh",
            Some("true\n"),
            "units/fresh/scripts/more.sh is not in its reviewed plan".into(),
        ),
        (
            "rehearsal.toml",
            Some("a=1\n"),
            "units/fresh/rehearsal.toml is not in its reviewed plan".into(),
        ),
    ] {
        let head = home.fresh(&[(path, text)]);
        for purpose in ["ready", "gate"] {
            assert_eq!(home.refused(purpose, "fresh", &head), why);
        }
    }
    // Another first unit does not get this one's plan.
    let head = home.change(&[("units/other/unit.toml", Some("name='other'\n"))]);
    let why = home.refused("gate", "other", &head);
    assert!(why.contains("no reviewed plan in"), "{why}");
}

#[tokio::test]
async fn a_plan_that_does_not_prove_the_whole_unit_is_refused() {
    let home = Home::new().await;
    home.approve();
    let good: BTreeMap<String, String> = first_unit().into_iter().collect();
    let omits = "[[left_out]]\nwhat='package'\npackage='a'\nby='a'\non='2026-12-23'\nwhy='a'\n";
    let with = |file: &str, more: &str| good[file].clone() + more;
    for (file, text, why) in [
        (
            "recipe.toml",
            with("recipe.toml", omits),
            "leaves out a step",
        ),
        (
            "recipe.toml",
            with("recipe.toml", "on=['nightly']\n"),
            "leaves out a step",
        ),
        (
            "tests.toml",
            with("tests.toml", "paths=['src/**']\n"),
            "leaves out a step",
        ),
        (
            "tests.toml",
            with("tests.toml", "platforms=['macos']\n"),
            "has no step for linux-x86_64",
        ),
        (
            "recipe.toml",
            with("recipe.toml", "arch=['aarch64']\n"),
            "has no step for linux-x86_64",
        ),
        ("tests.toml", recipe("fresh", ""), "tests.toml"),
        (
            "recipe.toml",
            recipe("demo", &step("a")),
            "names another unit or repository",
        ),
        (
            "unit.toml",
            "name='fresh'\nplatforms=['macos-arm64']\n".into(),
            "does not list linux-x86_64",
        ),
        (
            "unit.toml",
            "name='demo'\nplatforms=['linux-x86_64']\n".into(),
            "names another unit",
        ),
    ] {
        home.land(&[(&format!("{PLANS}/fresh/{file}"), &text)]);
        let head = home.fresh(&[(file, Some(&text))]);
        let found = home.refused("gate", "fresh", &head);
        assert!(found.contains(why), "{file}: {found}");
        home.land(&[(&format!("{PLANS}/fresh/{file}"), &good[file])]);
    }
    home.prepare("gate", "fresh", &home.fresh(&[])).unwrap();
    // One without its tests, and one with a link.
    let plan = home.origin.join(PLANS).join("fresh");
    fs::remove_file(plan.join("tests.toml")).unwrap();
    commit(&home.origin, "no tests");
    let found = home.refused("gate", "fresh", &home.fresh(&[]));
    assert_eq!(found, format!("no {PLANS}/fresh/tests.toml"));
    std::os::unix::fs::symlink("recipe.toml", plan.join("tests.toml")).unwrap();
    commit(&home.origin, "link");
    let found = home.refused("gate", "fresh", &home.fresh(&[]));
    assert_eq!(found, format!("{PLANS}/fresh holds a link or a submodule"));
}

#[tokio::test]
async fn a_refused_target_ends_as_not_run_and_gives_its_tree_back() {
    let home = Home::new().await;
    let kit = home.change(&[("kit/src/lib.rs", Some("b"))]);
    let demo = home.change(&[("units/demo/src/lib.rs", Some("b"))]);
    for (purpose, unit, id, head, why) in [
        (
            "ready",
            "next",
            FIRST,
            &demo,
            "the change is one of demo, not of next",
        ),
        (
            "gate",
            "contracts",
            SECOND,
            &kit,
            "the change is one of kit, not of contracts",
        ),
    ] {
        let row = home.build(purpose, unit, id, head).await;
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["reason"], why);
        assert_eq!(row["not_run_cause"], "invalid-request");
        assert!(row["taking_tree"].is_null());
        assert!(!home.site.worker.lane.holds(id));
    }
    // A unit builds on the tree of a kit change.
    let row = home.build("gate", "next", THIRD, &kit).await;
    assert_eq!(row["status"], "pass", "{row}");
}

#[tokio::test]
async fn an_activation_installs_the_plan_until_the_unit_has_a_recipe() {
    let home = Home::new().await;
    home.approve();
    let lane = &home.site.worker.lane;
    let installed = |unit: &str| fs::read_to_string(lane.cfg.installed_recipes(HOME).join(unit));
    let activate = |unit: &str| {
        let main = home.main();
        home.site
            .give(&home.origin, HOME, &format!("{LINUX}={HOME}"), &main);
        lane.refresh_recipe(HOME, unit)
    };
    activate("kit").unwrap();
    assert_eq!(
        installed("kit").unwrap(),
        recipe("kit", &step("suite")).trim_end()
    );
    activate("fresh").unwrap();
    assert!(installed("fresh").unwrap().contains("scripts/pack.sh"));
    let why = activate("unknown").unwrap_err().to_string();
    assert!(why.contains("no reviewed plan in"), "{why}");
    git(
        &home.origin,
        &["merge", "-q", "--ff-only", &home.fresh(&[])],
    );
    home.land(&[("units/fresh/recipe.toml", &recipe("fresh", &step("own")))]);
    activate("fresh").unwrap();
    assert!(installed("fresh").unwrap().contains("own"));

    // Placement finds the plan at the base of a gate too.
    let mut cfg = lane.cfg.clone();
    let source = home.origin.to_str().unwrap().to_owned();
    cfg.placement_sources.insert(HOME.into(), source);
    let mut other = Lane::for_shell(cfg).await.unwrap();
    other.exec = lane.exec.clone();
    let worker = Worker::new(other);
    fs::remove_dir_all(lane.cfg.root.join("placement")).unwrap();
    let base = home.main();
    for (unit, step) in [("kit", "suite"), ("fresh", "own"), ("demo", "compile")] {
        let mut ask = gate(HOME, FIRST, &base, &base);
        ask.body["unit"] = unit.into();
        let data = worker.placement_data(home.site.h.as_ref(), &ask.body).await;
        assert_eq!(data.unwrap().recipe.unwrap().steps[0].name, step);
    }
}

/// hgl-ai#5668: `activate` installs a first unit's plan on every builder host so another
/// host can route a Ready request on, while a build on an unlisted platform stays refused.
#[tokio::test]
async fn an_activation_of_a_linux_first_unit_passes_on_mac_and_routes_ready_to_linux() {
    let home = Home::new().await;
    home.approve();
    let mac = Site::new(&home.memory, MAC).await;
    let main = home.main();
    for (site, host) in [(&home.site, LINUX), (&mac, MAC)] {
        let lane = &site.worker.lane;
        site.give(&home.origin, HOME, &format!("{host}={HOME}"), &main);
        lane.refresh_recipe(HOME, "fresh").unwrap();
        let installed = lane.cfg.installed_recipes(HOME).join("fresh");
        let text = fs::read_to_string(installed).unwrap();
        assert!(text.contains("scripts/pack.sh"));
    }

    // A Ready that the Mac takes from the shared consumer goes to Linux.
    let head = home.fresh(&[]);
    home.site
        .give(&home.origin, HOME, &format!("{LINUX}={HOME}=12"), &head);
    let mut draft = ready(FIRST);
    draft.body["repo"] = HOME.into();
    draft.body["unit"] = "fresh".into();
    draft.body["head"] = head.clone().into();
    let about = draft.about.as_mut().unwrap();
    about.repo = Some(HOME.into());
    about.head = Some(head.clone());
    let bridge = home.memory.connect("bridge.host-b");
    let mut passer = mac.serve().await;
    let until = bridge.clock().now() + chrono::Duration::minutes(1);
    let ask = bridge.request(draft, until);
    tokio::pin!(ask);
    tokio::select! {
        status = passer.wait(|s| !s.settled.is_empty()) => {
            assert!(
                !status.passed.is_empty(),
                "mac did not pass ready: {status:?}"
            );
        }
        answer = &mut ask => {
            panic!("ready finished before mac passed it: {answer:?}");
        }
    }
    let linux = home.site.serve().await;
    let answer = reply(ask.await);
    assert_eq!(answer.env.sender, format!("builder.{LINUX}"));
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    home.site.worker.drained().await;
    let saved = get(home.site.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(saved["host"], LINUX);
    assert_eq!(saved["status"], "pass", "{saved}");
    assert!(mac.worker.active.lock().unwrap().is_empty());
    passer.stop().await.unwrap();
    linux.stop().await.unwrap();

    // A gate or Ready build on the Mac itself is still refused.
    let mac_prepare = |purpose: &str, id: &str, head: &str| {
        let base = home.main();
        let at = if purpose == "gate" {
            git(&home.origin, &["switch", "-qC", "merged", "main"]);
            git(
                &home.origin,
                &["merge", "-q", "--no-ff", "-m", "gate", head],
            );
            let merged = git(&home.origin, &["rev-parse", "HEAD"]);
            git(&home.origin, &["switch", "-q", "main"]);
            merged
        } else {
            head.to_owned()
        };
        mac.give(&home.origin, HOME, &format!("{MAC}={HOME}=12"), &at);
        let asked = if purpose == "gate" {
            let mut ask = gate(HOME, id, head, &base);
            ask.body["unit"] = "fresh".into();
            ask.body["platform"] = "macos".into();
            ask.body["arch"] = "aarch64".into();
            json!({"request": ask.to_json()})
        } else {
            let mut b = super::super::ask(HOME, id, head);
            b["unit"] = "fresh".into();
            b["purpose"] = purpose.into();
            b["platform"] = "macos".into();
            b["arch"] = "aarch64".into();
            json!({"request": {"body": b}})
        };
        let lane = &mac.worker.lane;
        let row = mac.worker.initial(mac.h.as_ref(), id, asked);
        let prepared = lane.prepare(&row, &[], &Default::default());
        let err = prepared.err().unwrap();
        assert!(lane.free_owned(id).unwrap());
        format!("{err:#}")
    };
    for (purpose, id) in [("ready", SECOND), ("gate", THIRD)] {
        let why = mac_prepare(purpose, id, &head);
        assert!(
            why.contains("does not list macos-arm64"),
            "{purpose}: {why}"
        );
    }

    // Activate also passes on Mac when the plan's steps name Linux alone, still refuses
    // an empty platform list, and a build on Mac still refuses a plan with no macOS step.
    let mac_lane = &mac.worker.lane;
    let linux_only = recipe(
        "fresh",
        "[[step]]\nname='compile'\nplatforms=['linux']\nrun='sh scripts/pack.sh'\n",
    );
    home.land(&[(&format!("{PLANS}/fresh/recipe.toml"), &linux_only)]);
    let main = home.main();
    mac.give(&home.origin, HOME, &format!("{MAC}={HOME}"), &main);
    mac_lane.refresh_recipe(HOME, "fresh").unwrap();
    let empty = "name='fresh'\nplatforms=[]\n";
    home.land(&[(&format!("{PLANS}/fresh/unit.toml"), empty)]);
    let main = home.main();
    mac.give(&home.origin, HOME, &format!("{MAC}={HOME}"), &main);
    let why = mac_lane.refresh_recipe(HOME, "fresh").unwrap_err();
    assert!(why.to_string().contains("lists no platforms"), "{why}");
    let both = "name='fresh'\nplatforms=['linux-x86_64','macos-arm64']\n";
    home.land(&[(&format!("{PLANS}/fresh/unit.toml"), both)]);
    let head = home.fresh(&[
        ("recipe.toml", Some(&linux_only)),
        ("unit.toml", Some(both)),
    ]);
    let why = mac_prepare("ready", SECOND, &head);
    assert!(why.contains("has no step for macos-arm64"), "{why}");
}

impl Home {
    /// A staged train on main: each member changes its files, and is merged as the next
    /// one. The last one is the pull request that the gate names.
    fn train(&self, members: &[&[(&str, &str)]]) -> Vec<String> {
        let base = self.main();
        let mut tip = base.clone();
        let mut tips = Vec::new();
        let routed = placement::gate().body["issue"].take();
        for (i, files) in members.iter().enumerate() {
            let files: Vec<_> = files
                .iter()
                .map(|(path, text)| (*path, Some(*text)))
                .collect();
            let head = self.change_at(&base, &files);
            let pr = if i + 1 == members.len() {
                routed.clone()
            } else {
                json!(1000 + i)
            };
            git(&self.origin, &["switch", "-qC", "train", &tip]);
            let subject = format!("Batch: merge #{pr} at {head}");
            git(
                &self.origin,
                &["merge", "-q", "--no-ff", "-m", &subject, &head],
            );
            tip = git(&self.origin, &["rev-parse", "HEAD"]);
            git(&self.origin, &["switch", "-q", "main"]);
            tips.push(tip.clone());
        }
        self.stage(&tip);
        tips
    }

    /// Its gate has the tip itself.
    fn stage(&self, tip: &str) {
        let key = (self.main(), tip.to_owned());
        self.merged.borrow_mut().insert(key, tip.to_owned());
    }
}

/// hgl-ai#8061: one command answers for all members, by what Git really prints.
#[tokio::test]
async fn a_train_is_of_the_units_of_its_members() {
    let home = Home::new().await;
    let log = "units/demo/src/log";
    home.land(&[(log, "a\n")]);
    let tips = home.train(&[
        &[("units/demo/src/lib.rs", "b\n")],
        &[
            ("units/next/src/lib.rs", "b\n"),
            ("units/next/src/\"é\".rs", "b\n"),
        ],
        &[(log, "a\nb\n")],
        // Only with these attributes is the next one clean.
        &[(".gitattributes", "units/demo/src/log merge=union\n")],
        &[(log, "a\nc\n")],
        &[("units/next/Cargo.lock", "b\n")],
    ]);
    let tip = tips.last().unwrap();
    for unit in ["demo", "next", "repository"] {
        home.prepare("gate", unit, tip).unwrap();
    }
    let why = home.refused("gate", "kit", tip);
    assert_eq!(
        why,
        "the change is one of demo, next, repository, not of kit"
    );

    // Another tree than that of the merge, first in the last member and then in an earlier one.
    let forge = |parent: &str, at: &str, tree: &str| {
        let head = git(&home.origin, &["rev-parse", &format!("{at}^2")]);
        let subject = git(&home.origin, &["show", "-s", "--format=%s", at]);
        let args = [
            "commit-tree",
            tree,
            "-p",
            parent,
            "-p",
            &head,
            "-m",
            &subject,
        ];
        git(&home.origin, &args)
    };
    let tree = |at: &str| git(&home.origin, &["rev-parse", &format!("{at}^{{tree}}")]);
    let [.., before, last] = &tips[..] else {
        unreachable!()
    };
    let other = home.change_at(last, &[("units/next/src/more.rs", Some("b\n"))]);
    let wrong_last = forge(before, last, &tree(&other));
    let other = home.change_at(before, &[("units/demo/src/more.rs", Some("b\n"))]);
    let wrong_before = forge(&format!("{before}^"), before, &tree(&other));
    let merged = [
        "merge-tree",
        "--write-tree",
        &wrong_before,
        &format!("{last}^2"),
    ];
    let after = forge(&wrong_before, last, &git(&home.origin, &merged));
    for (i, tip) in [wrong_last, after].into_iter().enumerate() {
        git(&home.origin, &["branch", &format!("wrong-{i}"), &tip]);
        home.stage(&tip);
        for unit in ["demo", "next"] {
            assert_eq!(home.refused("gate", unit, &tip), "unproved train merge");
        }
    }
}

impl Home {
    /// Its lane works over SSH, with the commands of the stand-in counted.
    pub(super) async fn over_ssh(&mut self) {
        use crate::exec::ssh::{Conn, Dialect, Ssh};
        let root = self.site.root.path().canonicalize().unwrap();
        let support = Path::new("tests/support").canonicalize().unwrap();
        let ssh = support.join("fake-ssh");
        let at = root.to_str().unwrap();
        let conn = Conn::direct("host-a", at, ssh.clone(), &root, Dialect::Posix).unwrap();
        assert!(conn.check());
        let platform = crate::build::Platform::Linux;
        let exec = Ssh::new(platform, Dialect::Posix, at, Default::default(), conn);
        let mut lane = Lane::for_shell(self.site.worker.lane.cfg.clone())
            .await
            .unwrap();
        let remote = json!({"alias":at,"root":at,"platform":"linux","arch":"x86_64",
            "dialect":"sh","ssh":ssh,"tree":root.join("tree"),"checks":lane.cfg.checks,
            "cap":support.join("cap")});
        lane.cfg.remote = Some(serde_json::from_value(remote).unwrap());
        lane.arch = self.site.worker.lane.arch.clone();
        let exec = Arc::new(exec);
        lane.exec = exec.clone();
        self.site.worker = Worker::new(lane.proxy_of(exec));
    }

    /// The remote commands of a gate's preparation.
    fn commands(&self, tip: &str) -> usize {
        let log = self.site.root.path().join("commands");
        fs::write(&log, "").unwrap();
        self.prepare("gate", "demo", tip).unwrap();
        fs::read_to_string(log).unwrap().lines().count()
    }
}

/// hgl-ai#8061. Each member changes attributes, and its path is as long as a real one can be:
/// together they have no room in a command line.
#[tokio::test]
async fn the_remote_commands_of_a_gate_do_not_grow_with_its_group() {
    let mut home = Home::new().await;
    home.over_ssh().await;
    let lost = home.site.root.path().join("checks-exit-lost");
    let counts = [12, 40].map(|members| {
        let paths: Vec<_> = (0..members)
            .map(|i| format!("units/demo/{i:0200}/.gitattributes"))
            .collect();
        let files: Vec<_> = paths.iter().map(|p| [(p.as_str(), "* text\n")]).collect();
        let files: Vec<_> = files.iter().map(|files| &files[..]).collect();
        let tip = home.train(&files).pop().unwrap();
        // All answers arrive, and then the command fails. Nothing of it is kept.
        fs::write(&lost, "").unwrap();
        let why = home.refused("gate", "demo", &tip);
        assert_eq!(why, "checks change did not end well");
        fs::remove_file(&lost).unwrap();
        [home.commands(&tip), home.commands(&tip)]
    });
    // The first gate also reads the unit's recipe.
    // Each asks once for the versions of the checks program on main, which has none here,
    // and copies the installed one before reading its health (hgl-ai#8350, hgl-ai#8601).
    assert_eq!(counts, [[34, 28], [33, 28]]);
}

/// A member may not change another unit, whatever the other members are of.
#[tokio::test]
async fn a_train_with_a_member_of_two_units_is_refused() {
    let home = Home::new().await;
    let two = [
        ("units/demo/src/lib.rs", "b\n"),
        ("units/next/src/lib.rs", "b\n"),
    ];
    let tips = home.train(&[&two, &[("units/demo/Cargo.lock", "b\n")]]);
    let why = home.refused("gate", "demo", tips.last().unwrap());
    assert!(why.starts_with("checks change refuses the change"), "{why}");
}
