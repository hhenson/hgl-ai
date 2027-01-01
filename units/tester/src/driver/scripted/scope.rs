//! What a run's platform, processor and trigger leave out, and what that does
//! to the steps that remain.
use super::*;
use crate::build::NotRunCause;
use serde_json::json;

const OTHER_ARCH: &str = if cfg!(target_arch = "x86_64") {
    "aarch64"
} else {
    "x86_64"
};

/// `base` with one more line, then `dependent`, which needs it, and `other`.
fn scoped(line: &str) -> Build {
    let text = format!(
        "repo = 'fixture'\n[[step]]\nname = 'base'\nrun = 'base'\n{line}\n\
         [[step]]\nname = 'dependent'\nrun = 'dependent'\nneeds = ['base']\n\
         [[step]]\nname = 'other'\nrun = 'other'\n"
    );
    let mut build = Build::from_recipe(Recipe::parse(&text).unwrap());
    build.opts.release = true;
    build.opts.keep_going = true;
    build
}

fn rows(build: &Build) -> (BuildStatus, Vec<(String, StepStatus, Option<String>)>) {
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    let s = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    let rows = s.steps.into_iter().map(|r| (r.name, r.status, r.reason));
    (s.status, rows.collect())
}

#[test]
fn a_prerequisite_outside_the_scope_is_named_and_blocks_its_dependents() {
    let arch = format!("arch = ['{OTHER_ARCH}']");
    for (line, why) in [
        ("platforms = ['macos']", "does not run on this platform"),
        (arch.as_str(), "does not run on this processor"),
        ("on = ['nightly']", "this run's trigger does not select"),
    ] {
        let mut build = scoped(line);
        let blocked = (
            BuildStatus::NotRun,
            vec![
                (
                    "dependent".to_owned(),
                    StepStatus::NotRun,
                    Some(format!("needs step base, which {why}")),
                ),
                ("other".to_owned(), StepStatus::Pass, None),
            ],
        );
        assert_eq!(rows(&build), blocked, "{line}");
        // A blocked step stops no other, whatever the run does on a failure.
        build.opts.keep_going = false;
        assert_eq!(rows(&build), blocked, "{line}");
    }
}

#[test]
fn a_step_left_out_by_name_or_by_omission_still_blocks_nothing() {
    let pass = |name: &str| (name.to_owned(), StepStatus::Pass, None);
    let mut build = scoped("platforms = ['macos']");
    build.opts.release = false;
    build.opts.only = Some(vec!["dependent".into()]);
    assert_eq!(rows(&build), (BuildStatus::Pass, vec![pass("dependent")]));

    let mut build = scoped("platforms = ['macos']");
    build.opts.without = Some("base".into());
    let both = vec![pass("dependent"), pass("other")];
    assert_eq!(rows(&build), (BuildStatus::Pass, both));
}

#[test]
fn an_omitted_step_passes_on_a_prerequisite_outside_the_scope() {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\n[[step]]\nname = 'base'\nrun = 'base'\non = ['nightly']\n\
             [[step]]\nname = 'middle'\nrun = 'middle'\nneeds = ['base']\n\
             [[step]]\nname = 'last'\nrun = 'last'\nneeds = ['middle']\n",
        )
        .unwrap(),
    );
    build.opts.release = true;
    build.opts.without = Some("middle".into());
    let (status, rows) = rows(&build);
    assert_eq!(status, BuildStatus::NotRun);
    assert_eq!(rows[1].1, StepStatus::NotRun);
    assert_eq!(
        rows[1].2.as_deref(),
        Some("needs step base, which this run's trigger does not select")
    );
}

#[test]
fn a_release_and_its_night_share_only_the_steps_of_both() {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\n[[step]]\nname = 'day'\nrun = 'day'\n\
             [[step]]\nname = 'both'\nrun = 'both'\non = ['main', 'nightly']\n\
             [[step]]\nname = 'tag'\nrun = 'tag'\non = ['release']\n\
             [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n",
        )
        .unwrap(),
    );
    build.opts.release = true;
    let mut names = |trigger| {
        build.opts.trigger = trigger;
        let (status, rows) = rows(&build);
        assert_eq!(status, BuildStatus::Pass);
        rows.into_iter().map(|r| r.0).collect::<Vec<_>>()
    };
    assert_eq!(names(Trigger::Full), ["day", "both", "tag"]);
    assert_eq!(names(Trigger::Nightly), ["both", "night"]);
}

/// `unit` and `night`, both named, with `line` in `night`.
fn named(line: &str, trigger: Trigger) -> Summary {
    let mut build = Build::from_recipe(
        Recipe::parse(&format!(
            "repo = 'fixture'\n[[step]]\nname = 'unit'\nrun = 'unit'\n\
             [[step]]\nname = 'night'\nrun = 'night'\n{line}\n"
        ))
        .unwrap(),
    );
    build.opts.only = Some(vec!["unit".into(), "night".into()]);
    build.opts.trigger = trigger;
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    build.run::<2>(&exec, &Cancel::default(), |_| {}).summary
}

#[test]
fn a_named_step_that_the_trigger_leaves_out_has_a_row() {
    let night = "on = ['nightly']";
    let s = named(night, Trigger::Manual);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::Pass]);

    let s = named(night, Trigger::Full);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(s.total_steps, Some(2));
    assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::Skipped]);
    let row = &s.steps[1];
    assert_eq!(row.name, "night");
    assert_eq!(
        row.trigger_skip,
        Some(crate::build::TriggerSkip::TriggerMismatch)
    );
}

#[test]
fn a_named_step_for_another_processor_or_platform_is_refused() {
    let arch = format!("arch = ['{OTHER_ARCH}']");
    let this = std::env::consts::ARCH;
    for (line, places) in [
        (arch.as_str(), format!("not on {this} but on {OTHER_ARCH}")),
        (
            "platforms = ['macos', 'windows']",
            "not on linux but on macos or windows".into(),
        ),
    ] {
        let s = named(line, Trigger::Full);
        assert_eq!(s.status, BuildStatus::NotRun);
        assert!(s.steps.is_empty());
        assert_eq!(s.not_run_cause, Some(NotRunCause::InvalidRequest));
        // `unit` is right, so only the list has it.
        let want = format!(
            "asking again with the same names cannot succeed: {places}: night; \
             steps on linux {this}: unit"
        );
        assert_eq!(s.reason.unwrap(), want);
    }
}

/// hgl-ai#7431: `unit`, `night` by its trigger, `mac` elsewhere, and `names` asked for.
fn asked(names: &[&str]) -> Summary {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\n[[step]]\nname = 'unit'\nrun = 'unit'\n\
             [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n\
             [[step]]\nname = 'mac'\nrun = 'mac'\nplatforms = ['macos']\n",
        )
        .unwrap(),
    );
    build.opts.only = Some(names.iter().map(|n| (*n).to_owned()).collect());
    run(&build)
}

#[test]
fn a_run_refuses_wrong_names_by_name_and_for_good() {
    let here = format!(
        "steps on linux {}: unit; only on nightly: night",
        std::env::consts::ARCH
    );
    for (names, wrong) in [
        (&["unti"][..], "no step unti"),
        (&["mac"], "not on linux but on macos: mac"),
        (&["unit", "unti"], "no step unti"),
        (
            &["unti", "unit", "mac", "nihgt"],
            "no step unti, nihgt; not on linux but on macos: mac",
        ),
        (
            &["night", "unti"],
            "no step unti; left out by this run's trigger: night",
        ),
        (&["night"], "left out by this run's trigger: night"),
    ] {
        let s = asked(names);
        assert_eq!(s.status, BuildStatus::NotRun, "{names:?}");
        assert!(s.steps.is_empty(), "{names:?}");
        assert_eq!(s.not_run_cause, Some(NotRunCause::InvalidRequest));
        let want = format!("asking again with the same names cannot succeed: {wrong}; {here}");
        assert_eq!(s.reason.unwrap(), want);
    }
    for names in [&["unit"][..], &["unit", "night"]] {
        let s = asked(names);
        assert_eq!((s.status, s.not_run_cause), (BuildStatus::Pass, None));
    }
}

#[test]
fn a_run_without_names_that_has_no_step_here_blames_no_request() {
    let mut build = scoped("platforms = ['macos']");
    build.recipe.steps.truncate(1);
    let s = run(&build);
    assert_eq!((s.status, s.not_run_cause), (BuildStatus::NotRun, None));
    assert_eq!(
        s.reason.as_deref(),
        Some("no matching test plan for this platform")
    );

    // An explicit empty plan is complete, with a known count of zero.
    build.opts.plan = Some(Vec::new());
    let s = run(&build);
    assert_eq!((s.status, s.total_steps), (BuildStatus::Pass, Some(0)));
    assert!(s.steps.is_empty());
}

#[test]
fn a_run_whose_named_steps_are_all_left_out_is_not_run() {
    let mut build = scoped("on = ['nightly']");
    build.opts.release = false;
    build.opts.only = Some(vec!["base".into()]);
    let (status, rows) = rows(&build);
    assert_eq!((status, rows.len()), (BuildStatus::NotRun, 0));
}

/// As for a prerequisite that no one named: the dependent cannot be shown.
#[test]
fn a_named_step_left_out_blocks_the_named_step_that_needs_it() {
    let mut build = scoped("on = ['nightly']");
    build.opts.release = false;
    build.opts.only = Some(["base", "dependent", "other"].map(String::from).to_vec());
    let (status, rows) = rows(&build);
    assert_eq!(status, BuildStatus::NotRun);
    let of = |n: usize| (rows[n].0.as_str(), rows[n].1);
    assert_eq!(of(0), ("base", StepStatus::Skipped));
    assert_eq!(of(1), ("dependent", StepStatus::NotRun));
    assert_eq!(
        rows[1].2.as_deref(),
        Some("needs step base, which this run's trigger does not select")
    );
    assert_eq!(of(2), ("other", StepStatus::Pass));
}

/// `day`, `night` for the night alone, and `last`, which needs `day`, with the
/// build's plan of them.
fn planned(rows: serde_json::Value) -> Build {
    let mut build = Build::from_recipe(
        Recipe::parse(&format!(
            "repo = 'fixture'\n[[step]]\nname = 'day'\nrun = 'day'\n\
             [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n\
             [[step]]\nname = 'last'\nrun = 'last'\nneeds = ['day']\n\
             [[step]]\nname = 'mac'\nrun = 'mac'\nplatforms = ['macos']\n\
             [[step]]\nname = 'other'\nrun = 'other'\narch = ['{OTHER_ARCH}']\n"
        ))
        .unwrap(),
    );
    build.opts.release = true;
    build.opts.keep_going = true;
    build.opts.trigger = Trigger::Full;
    build.opts.plan = Some(serde_json::from_value(rows).unwrap());
    build
}

fn run(build: &Build) -> Summary {
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| pass());
    build.run::<2>(&exec, &Cancel::default(), |_| {}).summary
}

#[test]
fn kept_repository_executes_only_the_admitted_rows() {
    use crate::examples::{Examples, example};
    let examples = Examples::new();
    let player = hgl_ai_kit::testing::player::Player::new(&examples.roots()).unwrap();
    let b = example(&player, "doc.builder.build.v4", "kept-repository.json");
    let r = example(&player, "doc.tester.run.v2", "kept-repository.json");
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo='demo-whole'\nunit='repository'\n[[step]]\nname='unit'\nrun='unit'\n\
        [[step]]\nname='night'\nrun='night'\non=['nightly']\n",
        )
        .unwrap(),
    );
    build.opts.train = true;
    build.opts.release = true;
    build.opts.plan =
        Some(serde_json::from_value(crate::plan::test_plan(&r, &b).unwrap().clone()).unwrap());
    crate::plan::check_pack(&r, &b, &build.recipe, 7, &build.opts).unwrap();
    let s = run(&build);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::Skipped]);
    assert_eq!(
        json!(s.steps[1].trigger_skip),
        r["steps"][1]["trigger_skip"]
    );
}

#[test]
fn a_plan_decides_in_place_of_the_scope() {
    use crate::build::{StepSelection, TriggerSkip};
    use StepStatus::{Pass, Skipped};
    // The scope alone leaves out `night` and shows no row for it.
    let s = run(&planned(
        json!([{"name":"day"},{"name":"night"},{"name":"last"}]),
    ));
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [Pass, Pass, Pass]);

    let s = run(&planned(json!([
        {"name":"last","selection":"unrelated"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
        {"name":"day"},
    ])));
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(s.total_steps, Some(3));
    let rows: Vec<_> = s
        .steps
        .iter()
        .map(|r| (r.name.as_str(), r.status, r.selection, r.trigger_skip))
        .collect();
    assert_eq!(
        rows,
        [
            ("day", Pass, None, None),
            ("night", Skipped, None, Some(TriggerSkip::TriggerMismatch)),
            ("last", Skipped, Some(StepSelection::Unrelated), None),
        ]
    );
}

#[test]
fn a_plan_that_leaves_out_every_step_passes() {
    let build = planned(json!([
        {"name":"day","selection":"unrelated"},
        {"name":"night","trigger_skip":"trigger-mismatch"},
        {"name":"last","selection":"unrelated"},
    ]));
    let exec = Script(|_: &StepSpec, _: &Path, _: &Cancel| panic!("no step runs"));
    let s = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [StepStatus::Skipped; 3]);

    // Also where only its `on` leaves out each, which fails a run by scope.
    let mut build = planned(json!([{"name":"night","trigger_skip":"trigger-mismatch"}]));
    build.recipe.steps.retain(|s| s.name == "night");
    let s = run(&build);
    assert_eq!(s.status, BuildStatus::Pass);
    assert_eq!(statuses(&s), [StepStatus::Skipped]);
}

#[test]
fn a_plan_cannot_leave_out_a_step_without_triggers_by_its_trigger() {
    let mut build = planned(json!([{"name":"day","trigger_skip":"main-only"}]));
    build.recipe.steps.retain(|s| s.name == "day");
    let s = run(&build);
    assert_eq!(s.status, BuildStatus::NotRun);
    assert!(s.steps.is_empty());
    let reason = s.reason.unwrap();
    assert!(
        reason.contains("leaves out step day by its trigger"),
        "{reason}"
    );
}

#[test]
fn a_plan_cannot_leave_out_a_step_that_matches_both_triggers() {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\n[[step]]\nname = 'check'\nrun = 'check'\n\
             on = ['pull-request', 'nightly']\n",
        )
        .unwrap(),
    );
    build.opts.release = true;
    build.opts.plan = Some(
        serde_json::from_value(json!([{"name":"check","trigger_skip":"trigger-mismatch"}]))
            .unwrap(),
    );
    let s = run(&build);
    assert_eq!(s.status, BuildStatus::NotRun);
    assert!(s.steps.is_empty());
    let reason = s.reason.unwrap();
    assert_eq!(
        reason,
        "the build's test plan leaves out step check by its trigger, but tests.toml selects it for both pull-request and nightly"
    );
}

#[test]
fn a_step_that_needs_one_the_plan_left_out_is_not_run() {
    for (word, on) in [
        (json!({"name":"day","selection":"unrelated"}), None),
        (
            json!({"name":"day","trigger_skip":"main-only"}),
            Some(vec![crate::recipe::StepTrigger::Main]),
        ),
    ] {
        let mut build = planned(json!([word, {"name":"night"}, {"name":"last"}]));
        build.recipe.steps[0].on = on;
        let s = run(&build);
        assert_eq!(s.status, BuildStatus::NotRun);
        assert_eq!(
            statuses(&s),
            [StepStatus::Skipped, StepStatus::Pass, StepStatus::NotRun]
        );
        assert_eq!(
            s.steps[2].reason.as_deref(),
            Some("needs step day, which the build's test plan leaves out")
        );
    }
}

#[test]
fn a_plan_that_is_not_the_steps_of_this_host_one_for_one_is_not_run() {
    let all = json!([{"name":"day"},{"name":"night"},{"name":"last"}]);
    let with = |row: serde_json::Value| {
        let mut rows = all.clone();
        rows.as_array_mut().unwrap().push(row);
        rows
    };
    for (rows, why) in [
        (json!([]), "has no row for step day"),
        (
            json!([{"name":"day"},{"name":"last"}]),
            "has no row for step night",
        ),
        (with(json!({"name":"gone"})), "names step gone, which"),
        (with(json!({"name":"mac"})), "names step mac, which"),
        (with(json!({"name":"other"})), "names step other, which"),
        (with(json!({"name":"day"})), "names step day twice"),
        (
            with(json!({"name":"day","selection":"unrelated"})),
            "names step day twice",
        ),
    ] {
        let s = run(&planned(rows));
        assert_eq!(s.status, BuildStatus::NotRun);
        assert!(s.steps.is_empty());
        let reason = s.reason.unwrap();
        assert!(reason.contains(why), "{reason}");
    }
}

/// hgl-ai#3206: the state that a step gets follows the dependencies of the run, not those
/// of the recipe. Without `b` nothing makes `c` wait for `a`.
#[test]
fn a_step_builds_on_the_steps_that_the_run_makes_it_wait_for() {
    let after = |needs: &[&str], only: Option<&[&str]>, without: Option<&str>| {
        let mut build = Build::new(&[("a", &[]), ("b", &["step:a"]), ("c", needs)]);
        build.opts.only = only.map(|o| o.iter().map(|s| (*s).to_owned()).collect());
        build.opts.without = without.map(Into::into);
        let seen = std::sync::Mutex::new(None);
        let exec = Script(|step: &StepSpec, _: &Path, _: &Cancel| {
            if step.name == "c" {
                *seen.lock().unwrap() = Some(step.after.clone());
            }
            pass()
        });
        let s = build.run::<1>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass, "{s:?}");
        seen.into_inner().unwrap().expect("c ran")
    };
    let through = &["step:b"][..];
    assert_eq!(after(through, None, None), ["a", "b"]);
    assert!(after(through, Some(&["a", "c"]), None).is_empty());
    assert_eq!(after(through, Some(&["b", "c"]), None), ["b"]);
    // An omitted step passes its prerequisites on, and `c` waits for them.
    assert_eq!(after(through, None, Some("b")), ["a"]);
    let both = &["step:a", "step:b"][..];
    assert_eq!(after(both, Some(&["a", "c"]), None), ["a"]);
}

#[test]
fn ready_records_train_work_and_gate_reports_its_failure() {
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\nunit = 'repository'\n\
             [[step]]\nname = 'check'\nrun = 'check'\non = ['pull-request']\npaths = ['src/**']\n\
             [[step]]\nname = 'slow'\nrun = 'slow'\non = ['train']\npaths = ['src/**']\n",
        )
        .unwrap(),
    );
    build.opts.release = true;
    build.opts.ready = true;
    build.opts.trigger = Trigger::Full;
    build.opts.keep_going = true;
    let ready = json!([
        {"name":"check"},
        {"name":"slow","trigger_skip":"trigger-mismatch","left_for":"train"},
    ]);
    let gate = json!([{"name":"check"},{"name":"slow"}]);
    let exec = Script(
        |step: &StepSpec, _: &Path, _: &Cancel| match step.name.as_str() {
            "check" => pass(),
            "slow" => StepRun {
                exit: Some(1),
                ..Default::default()
            },
            name => panic!("unexpected step {name}"),
        },
    );
    for plan in [None, Some(ready.clone())] {
        build.opts.plan = plan.map(|rows| serde_json::from_value(rows).unwrap());
        let s = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Pass);
        assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::Skipped]);
        let row = serde_json::to_value(&s.steps[1]).unwrap();
        assert_eq!(row["name"], "slow");
        assert_eq!(row["trigger_skip"], "trigger-mismatch");
        assert_eq!(row["left_for"], "train");
    }

    build.opts.ready = false;
    build.opts.train = true;
    for plan in [None, Some(gate)] {
        build.opts.plan = plan.map(|rows| serde_json::from_value(rows).unwrap());
        let s = build.run::<2>(&exec, &Cancel::default(), |_| {}).summary;
        assert_eq!(s.status, BuildStatus::Fail);
        assert_eq!(statuses(&s), [StepStatus::Pass, StepStatus::Fail]);
        assert!(s.steps.iter().all(|step| step.left_for.is_none()));
    }

    let mut unmarked = ready.clone();
    unmarked[1].as_object_mut().unwrap().remove("left_for");
    for (rows, reason) in [
        (ready, "invalid left_for"),
        (unmarked, "leaves out required train step slow"),
    ] {
        build.opts.plan = Some(serde_json::from_value(rows).unwrap());
        let s = run(&build);
        assert_eq!(s.status, BuildStatus::NotRun);
        assert!(s.reason.unwrap().contains(reason));
    }
}

#[test]
fn a_fixed_main_has_a_row_for_each_step_and_counts_only_cases_that_it_saw() {
    use StepStatus::{Fail, Pass, Skipped};
    let mut build = Build::from_recipe(
        Recipe::parse(
            "repo = 'fixture'\n\
             [[step]]\nname = 'crash'\nrun = 'crash'\nparser = 'cargo'\n\
             [[step]]\nname = 'night'\nrun = 'night'\non = ['nightly']\n\
             [[step]]\nname = 'mac'\nrun = 'mac'\nplatforms = ['macos']\n\
             [[step]]\nname = 'cases'\nrun = 'cases'\nparser = 'cargo'\non = ['main']\n\
             [[step]]\nname = 'quiet'\nrun = 'quiet'\n",
        )
        .unwrap(),
    );
    build.opts.release = true;
    build.opts.keep_going = true;
    build.opts.main = serde_json::from_value(json!([
        {"name":"crash","status":"planned"},
        {"name":"night","status":"skipped","reason":"for the night"},
        {"name":"mac","status":"skipped","reason":"for a Mac"},
        {"name":"cases","status":"planned"},
        {"name":"quiet","status":"planned"},
    ]))
    .unwrap();
    let exec = Script(|step: &StepSpec, log: &Path, _: &Cancel| {
        let text = match step.name.as_str() {
            "cases" => "test a ... ok\ntest b ... ignored\n",
            _ => "no case here\n",
        };
        std::fs::write(log, text).unwrap();
        let mut run = pass();
        if step.name == "crash" {
            run.exit = Some(1);
        }
        run
    });
    let mut shown = Vec::new();
    let s = build
        .run::<2>(&exec, &Cancel::default(), |s| shown.push(s.tests.failed))
        .summary;
    assert_eq!(s.status, BuildStatus::Fail);
    assert_eq!(statuses(&s), [Fail, Skipped, Skipped, Pass, Pass]);
    // Progress has the totals of the verdict.
    assert!(shown.iter().all(|failed| *failed == 0), "{shown:?}");
    assert_eq!((s.tests.passed, s.tests.failed, s.tests.skipped), (1, 0, 1));
    assert_eq!(s.steps[1].reason.as_deref(), Some("for the night"));
    assert_eq!(s.steps[2].reason.as_deref(), Some("for a Mac"));
    let counts: Vec<_> = s.steps.iter().map(|st| json!(st.tests)).collect();
    let cases = json!({"passed":1,"failed":0,"skipped":1});
    let none = || serde_json::Value::Null;
    assert_eq!(counts, [none(), none(), none(), cases, none()]);
    assert_eq!(s.tests.failures[0].name, "crash");

    // A plan that the recipe does not bear out runs nothing.
    build.opts.main.as_mut().unwrap().swap(0, 3);
    let s = run(&build);
    assert_eq!(s.status, BuildStatus::NotRun);
    assert!(s.steps.is_empty());
}
