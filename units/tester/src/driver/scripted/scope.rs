//! What a run's platform, processor and trigger leave out, and what that does
//! to the steps that remain.
use super::*;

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
