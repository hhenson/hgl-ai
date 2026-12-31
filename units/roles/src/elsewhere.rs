//! The steps that a Ready's test run left out as they are for another OS (hgl-ai#7376). The
//! tester gives no row for them. They are read from the `tests.toml` of the tested head, and
//! which of them a Ready runs follows from the triggers of the builder's plan
//! (`units/builder/src/selection.rs`, `plan_whole`) or, where the build has none, of the
//! tester's (`units/tester/src/driver.rs`). The builder's plan has more inputs for `paths`,
//! such as the recipe as it had landed then, which no record has. So of a step whose own
//! `paths` the change does not touch only that is said.
use crate::{
    Trees,
    job::Item,
    redact::single_line,
    target::{self, Platform},
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;

const SYSTEMS: [&str; 3] = ["linux", "macos", "windows"];

#[derive(Deserialize)]
struct Tests {
    #[serde(default)]
    step: Vec<Step>,
    release: Option<Release>,
}

#[derive(Deserialize)]
struct Release {
    paths: Vec<String>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    /// One command, or a table with one for each OS or `default`.
    run: toml::Value,
    platforms: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    on: Option<Vec<String>>,
    paths: Option<Vec<String>>,
}

impl Step {
    fn applies(&self, os: &str) -> bool {
        let listed = self.platforms.as_ref();
        listed.is_none_or(|all| all.iter().any(|p| p == os))
            && self
                .run
                .as_table()
                .is_none_or(|each| each.contains_key(os) || each.contains_key("default"))
    }

    fn on_arch(&self, arch: &str) -> bool {
        let listed = self.arch.as_ref();
        listed.is_none_or(|all| all.iter().any(|a| a == arch))
    }

    /// Where a Ready can run it on `os`, and whether one from here does. `unit` is the text
    /// of its `unit.toml` and this host. None: a repository, whose Ready can name any OS.
    fn place(&self, os: &str, unit: Option<(&str, &Platform)>) -> Result<(bool, String)> {
        let own = || self.arch.iter().flatten().map(|a| single_line(a, 16));
        let own = || own().collect::<Vec<_>>().join(" or ");
        let Some((unit, local)) = unit else {
            let on = self.arch.as_ref().map(|_| format!(" (on {})", own()));
            return Ok((true, format!("{os}{}", on.unwrap_or_default())));
        };
        let listed = target::processors(unit, os, local)?;
        Ok(match listed.first() {
            None => (false, format!("{os} (this unit does not list it)")),
            Some(first) if self.on_arch(first) => (true, os.to_owned()),
            Some(first) if listed.iter().any(|arch| self.on_arch(arch)) => {
                let why = format!("--platform {os} from this host takes {first}");
                (false, format!("{os} (on {}, but {why})", own()))
            }
            Some(_) => {
                let listed = listed.join(" and ");
                let why = format!("this unit lists it for {listed} alone");
                (false, format!("{os} (on {}, but {why})", own()))
            }
        })
    }
}

/// How the steps of a Ready's test run are chosen.
enum Policy {
    /// The build of a unit has no plan: the tester runs all but the night's and the train's.
    Whole,
    /// The build of a repository, by the triggers.
    Planned {
        pull: bool,
        night: bool,
        /// The steps with `paths` that the change does not touch. The plan can still have
        /// them, as another step needs one or as nothing names a changed path.
        untouched: BTreeSet<usize>,
    },
}

/// Whether the change has a path that one of these globs matches.
type Touches<'a> = &'a dyn Fn(&[String]) -> Result<bool>;

impl Policy {
    /// The triggers of the builder's plan. `touches` is of the commit that it compared with,
    /// if it could. `full`: no path leaves out a step.
    fn planned(tests: &Tests, full: bool, touches: Option<Touches<'_>>) -> Result<Self> {
        let plan = |pull, night, untouched| Self::Planned {
            pull,
            night,
            untouched,
        };
        let mut untouched = BTreeSet::new();
        let Some(touches) = touches else {
            return Ok(plan(true, tests.release.is_some(), untouched));
        };
        if let Some(release) = &tests.release {
            let under = release.paths.iter();
            let under = under.flat_map(|p| [p.clone(), format!("{p}/**")]);
            if touches(&under.collect::<Vec<_>>())? {
                return Ok(plan(false, true, untouched));
            }
        }
        if !full && !touches(&["recipe.toml", "tests.toml"].map(String::from))? {
            for (index, step) in tests.step.iter().enumerate() {
                if let Some(paths) = &step.paths
                    && !touches(paths)?
                {
                    untouched.insert(index);
                }
            }
        }
        Ok(plan(true, false, untouched))
    }

    /// Whether the triggers of a Ready select `step`.
    fn selects(&self, step: &Step) -> bool {
        let Some(on) = &step.on else { return true };
        let has = |name: &str| on.iter().any(|t| t == name);
        match self {
            Self::Whole => {
                has("pull-request") || (!has("train") && on.iter().any(|t| t != "nightly"))
            }
            Self::Planned { pull, night, .. } => {
                *pull && has("pull-request") || *night && has("nightly")
            }
        }
    }

    fn untouched(&self, index: usize) -> bool {
        matches!(self, Self::Planned { untouched, .. } if untouched.contains(&index))
    }
}

/// Whether `item` is the result of the release tests of a Ready.
pub fn is_result(item: &Item) -> bool {
    let matched = item.matched.as_ref();
    item.note["env"]["kind"] == "note.test"
        && item.note["body"]["kind"] == "release"
        && matched.is_some_and(|m| m["kind"] == "build" && m["purpose"] == "ready")
}

/// The line for the Ready result `item`. `build` is the builder's record of the build that it
/// tested. A result is shown without the line where that or a file cannot be read.
pub fn of(trees: &Trees, item: &Item, build: &Value) -> Option<String> {
    let note = &item.note;
    let stated = [&note["body"]["head"], &note["env"]["about"]["head"]];
    let head = stated.into_iter().find_map(Value::as_str)?;
    let os = note["body"]["platform"].as_str()?;
    if !is_result(item) || build["id"] != note["body"]["build"] || build["head"] != head {
        return None;
    }
    read(trees, build, head, os).unwrap_or_else(|e| {
        tracing::warn!("the steps for another platform are not named: {e:#}");
        None
    })
}

fn read(trees: &Trees, build: &Value, head: &str, os: &str) -> Result<Option<String>> {
    let unit = build["unit"].as_str().context("the build names no unit")?;
    let Some(text) = target::tests_at(trees, head, unit)? else {
        return Ok(None);
    };
    let tests: Tests = parse(&text, "tests.toml")?;
    let policy = if build["test_plan"].is_null() {
        Policy::Whole
    } else if let Some(base) = build["compared"].as_str() {
        crate::check_head(base)?;
        let touches = |paths: &[String]| touches(trees, base, head, paths);
        // The build's record keeps what it was asked, by a request or by an event.
        let asked = &build["asked"];
        let mut asked = ["request", "event"]
            .iter()
            .map(|by| &asked[by]["body"]["full"]);
        Policy::planned(&tests, asked.any(|full| full == true), Some(&touches))?
    } else {
        Policy::planned(&tests, false, None)?
    };
    let listed = match unit {
        target::REPOSITORY => None,
        unit => Some(target::in_commit(trees, head, unit)?.context("the unit has no unit.toml")?),
    };
    let local = Platform::local();
    let unit = listed.as_deref().map(|text| (text, &local));
    line(&tests, &policy, os, unit)
}

/// Whether a path that one of `globs` matches differs between the two commits, by the
/// builder's comparison (`diff_status` in `units/builder/src/selection.rs`): a submodule
/// counts whatever its `ignore` says, and what Git warns of is no answer.
fn touches(trees: &Trees, base: &str, head: &str, globs: &[String]) -> Result<bool> {
    let git = "--no-replace-objects --no-literal-pathspecs diff";
    let diff = "--quiet --no-ext-diff --no-renames --no-relative --ignore-submodules=none";
    let options = git.split(' ').chain(diff.split(' '));
    let mut args: Vec<_> = options.map(String::from).collect();
    args.extend([base, head, "--"].map(String::from));
    args.extend(globs.iter().map(|p| format!(":(top,glob){p}")));
    let out = trees.git.output(&trees.checkout, args)?;
    match out.code.filter(|_| out.stderr.is_empty()) {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        code => bail!("the change cannot be compared: git diff ended with {code:?}"),
    }
}

/// The parser quotes the line that it refuses, so its text is not told.
fn parse<T: serde::de::DeserializeOwned>(text: &str, name: &str) -> Result<T> {
    let parsed = toml::from_str(text).ok();
    parsed.with_context(|| format!("unusable {name}"))
}

/// `unit` is as for [`Step::place`].
fn line(
    tests: &Tests,
    policy: &Policy,
    os: &str,
    unit: Option<(&str, &Platform)>,
) -> Result<Option<String>> {
    let mut named = Vec::new();
    for (index, step) in tests.step.iter().enumerate() {
        if step.applies(os) || !policy.selects(step) {
            continue;
        }
        let others = SYSTEMS.into_iter().filter(|other| step.applies(other));
        let mut places = others
            .map(|other| step.place(other, unit))
            .collect::<Result<Vec<_>>>()?;
        if places.iter().any(|(chosen, _)| *chosen) {
            places.retain(|(chosen, _)| *chosen);
        }
        if places.is_empty() {
            continue;
        }
        let places: Vec<_> = places.into_iter().map(|(_, place)| place).collect();
        let mut text = format!("{}, {}", single_line(&step.name, 80), places.join(" or "));
        if policy.untouched(index) {
            text.push_str(" (the change does not touch its paths)");
        }
        named.push(text);
    }
    Ok((!named.is_empty()).then(|| format!("Not run here: {}.", named.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, more: &str) -> String {
        format!("[[step]]\nname = '{name}'\nrun = 'true'\n{more}\n")
    }

    fn tests(steps: &[(&str, &str)]) -> Tests {
        let text: String = steps.iter().map(|(name, more)| step(name, more)).collect();
        parse(&text, "tests.toml").unwrap()
    }

    const MAC: &str = "platforms = ['macos']";

    fn triggers() -> Tests {
        let on = |on: &str| format!("{MAC}\non = [{on}]");
        tests(&[
            ("each", MAC),
            ("main", &on("'main'")),
            ("night", &on("'nightly'")),
            ("train", &on("'train', 'main'")),
            ("pull", &on("'pull-request', 'train'")),
            ("here", ""),
        ])
    }

    #[test]
    fn a_step_is_named_with_the_platforms_that_run_it() {
        let text = step("check-lists-pins", "platforms = ['linux']")
            + "[[step]]\nname = 'shell'\nrun = { linux = 'a', windows = 'b' }\n";
        let tests = parse(&text, "tests.toml").unwrap();
        let line = |os| line(&tests, &Policy::Whole, os, None).unwrap();
        assert_eq!(
            line("macos").unwrap(),
            "Not run here: check-lists-pins, linux; shell, linux or windows."
        );
        assert_eq!(line("linux"), None);
        let why = parse::<Tests>("secret", "tests.toml").err().unwrap();
        assert_eq!(why.to_string(), "unusable tests.toml");
    }

    #[test]
    fn a_step_that_the_triggers_leave_out_everywhere_is_not_named() {
        let mut tests = triggers();
        let named = |tests: &Tests, policy: &Policy| {
            let steps = tests.step.iter().filter(|step| policy.selects(step));
            let names: Vec<_> = steps.map(|step| step.name.as_str()).collect();
            names.join(" ")
        };
        // The tester's own rule runs what is for main, the builder's plan does not.
        assert_eq!(named(&tests, &Policy::Whole), "each main pull here");
        let planned = |tests: &Tests, hit: &str| {
            let touches = |globs: &[String]| Ok(globs.iter().any(|g| g == hit));
            Policy::planned(tests, false, Some(&touches)).unwrap()
        };
        assert_eq!(named(&tests, &planned(&tests, "src")), "each pull here");
        let unknown = Policy::planned(&tests, false, None).unwrap();
        assert_eq!(named(&tests, &unknown), "each pull here");
        // A release cut runs as the night does, and an unknown change as both.
        tests.release = Some(Release {
            paths: vec!["releases".into()],
        });
        let cut = planned(&tests, "releases/**");
        assert_eq!(named(&tests, &cut), "each night here");
        assert_eq!(named(&tests, &planned(&tests, "src")), "each pull here");
        let unknown = Policy::planned(&tests, false, None).unwrap();
        assert_eq!(named(&tests, &unknown), "each night pull here");
    }

    #[test]
    fn a_step_whose_paths_the_change_does_not_touch_is_named_as_that() {
        let path = |more: &str| format!("{MAC}\npaths = ['{more}/**']");
        let tests = tests(&[("docs", &path("docs")), ("unit", &path("src"))]);
        let named = |full, changed: &str| {
            let touches = |globs: &[String]| Ok(globs.iter().any(|g| g == changed));
            let policy = Policy::planned(&tests, full, Some(&touches)).unwrap();
            line(&tests, &policy, "linux", None).unwrap().unwrap()
        };
        let no = "(the change does not touch its paths)";
        assert_eq!(
            named(false, "src/**"),
            format!("Not run here: docs, macos {no}; unit, macos.")
        );
        // Then no path leaves out a step.
        let all = "Not run here: docs, macos; unit, macos.";
        assert_eq!(named(true, "src/**"), all);
        assert_eq!(named(false, "tests.toml"), all);
    }

    #[test]
    fn a_platform_that_a_ready_from_here_does_not_choose_is_named_with_the_reason() {
        let tests = tests(&[
            ("notary", MAC),
            ("intel", &format!("{MAC}\narch = ['x86_64']")),
            ("registry", "platforms = ['windows', 'macos']"),
        ]);
        let line = |unit, local| {
            let local = Platform::parse(local).unwrap();
            let unit = Some((unit, &local));
            line(&tests, &Policy::Whole, "linux", unit)
                .unwrap()
                .unwrap()
        };
        let no = "(this unit does not list it)";
        assert_eq!(
            line("platforms = ['linux-x86_64']", "linux-x86_64"),
            format!(
                "Not run here: notary, macos {no}; intel, macos {no}; registry, macos {no} or windows {no}."
            )
        );
        assert_eq!(
            line(
                "platforms = ['linux-x86_64', 'macos-arm64']",
                "linux-x86_64"
            ),
            "Not run here: notary, macos; intel, macos (on x86_64, but this unit lists it for aarch64 alone); registry, macos."
        );
        // Another host can choose what this one does not.
        let both = "platforms = ['macos-arm64', 'macos-x86_64']";
        assert_eq!(
            line(both, "linux-x86_64"),
            "Not run here: notary, macos; intel, macos (on x86_64, but --platform macos from this host takes aarch64); registry, macos."
        );
        assert_eq!(
            line(both, "macos-x86_64"),
            "Not run here: notary, macos; intel, macos; registry, macos."
        );
        let of_repository = super::line(&tests, &Policy::Whole, "linux", None);
        assert_eq!(
            of_repository.unwrap().unwrap(),
            "Not run here: notary, macos; intel, macos (on x86_64); registry, macos or windows."
        );
    }
}
