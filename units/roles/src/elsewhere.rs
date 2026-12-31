//! The steps that a Ready's test run left out as they are for another OS (hgl-ai#7376). The
//! tester gives no row for them. They are read from the `tests.toml` of the tested head, and
//! which of them a Ready runs follows the builder's plan (`units/builder/src/selection.rs`,
//! `plan_whole`) or, where the build has none, the tester's (`units/tester/src/driver.rs`).
use crate::{Trees, job::Item, redact::single_line, target};
use anyhow::{Context, Result};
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
    #[serde(default)]
    needs: Vec<String>,
}

/// What `recipe.toml` says of the paths that a change can have.
#[derive(Default, Deserialize)]
struct Recipe {
    inert: Option<Vec<String>>,
    #[serde(default)]
    step: Vec<Filter>,
}

#[derive(Deserialize)]
struct Filter {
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

    fn on_arch(&self, arch: Option<&str>) -> bool {
        let (listed, arch) = (self.arch.as_ref(), arch);
        listed.is_none_or(|all| arch.is_none_or(|arch| all.iter().any(|a| a == arch)))
    }
}

/// How the steps of a Ready's test run are chosen.
enum Policy {
    /// The build of a unit has no plan: the tester runs all but the night's and the train's.
    Whole,
    /// The build of a repository: by the triggers, and by the paths of a pull request.
    Planned {
        pull: bool,
        night: bool,
        /// The steps whose `paths` the change touches. None: no path leaves out a step.
        touched: Option<BTreeSet<usize>>,
    },
}

/// Whether the change has a path that these Git pathspecs match.
type Touches<'a> = &'a dyn Fn(&[String]) -> Result<bool>;

fn globs<'a>(paths: impl IntoIterator<Item = &'a String>, magic: &str) -> Vec<String> {
    let paths = paths.into_iter();
    paths.map(|p| format!(":({magic}top,glob){p}")).collect()
}

impl Policy {
    /// The builder's plan. `change` is of the commit that it compared with, if it could.
    fn planned(tests: &Tests, full: bool, change: Option<(&Recipe, Touches<'_>)>) -> Result<Self> {
        let Some((recipe, touches)) = change else {
            return Ok(Self::Planned {
                pull: true,
                night: tests.release.is_some(),
                touched: None,
            });
        };
        if let Some(release) = &tests.release {
            let under = release
                .paths
                .iter()
                .flat_map(|p| [p.clone(), format!("{p}/**")]);
            if touches(&globs(&under.collect::<Vec<_>>(), ""))? {
                return Ok(Self::Planned {
                    pull: false,
                    night: true,
                    touched: None,
                });
            }
        }
        let recipes = ["recipe.toml", "tests.toml"].map(String::from);
        let mut all = full || touches(&globs(&recipes, ""))?;
        if let (false, Some(inert)) = (all, &recipe.inert) {
            // A changed path that nothing names selects every step.
            let named = recipe.step.iter().filter_map(|s| s.paths.as_ref());
            let named = named.chain(tests.step.iter().filter_map(|s| s.paths.as_ref()));
            let mut specs = vec![":(top)".to_owned()];
            specs.extend(globs(named.flatten().chain(inert), "exclude,"));
            all = touches(&specs)?;
        }
        let mut touched = BTreeSet::new();
        for (index, step) in tests.step.iter().enumerate().filter(|_| !all) {
            if let Some(paths) = &step.paths
                && touches(&globs(paths, ""))?
            {
                touched.insert(index);
            }
        }
        Ok(Self::Planned {
            pull: true,
            night: false,
            touched: (!all).then_some(touched),
        })
    }

    /// The steps that a Ready's run on `os` has.
    fn runs<'a>(&self, tests: &'a Tests, os: &str, arch: Option<&str>) -> BTreeSet<&'a str> {
        let mut runs = BTreeSet::new();
        let mut needed = BTreeSet::new();
        for (index, step) in tests.step.iter().enumerate().rev() {
            if !step.applies(os) || !step.on_arch(arch) {
                continue;
            }
            let on = |name: &str| {
                let on = step.on.as_ref();
                on.is_none_or(|on| on.iter().any(|t| t == name))
            };
            let run = match self {
                Self::Whole => {
                    let other = |on: &Vec<String>| on.iter().any(|t| t != "nightly");
                    on("pull-request") || (!on("train") && step.on.as_ref().is_none_or(other))
                }
                Self::Planned {
                    pull,
                    night,
                    touched,
                } => {
                    let by_path = step.paths.is_none()
                        || touched.as_ref().is_none_or(|t| t.contains(&index))
                        || needed.contains(step.name.as_str());
                    (*pull && on("pull-request") || *night && on("nightly")) && by_path
                }
            };
            if run {
                runs.insert(step.name.as_str());
                let needs = step.needs.iter();
                needed.extend(needs.map(|n| n.strip_prefix("step:").unwrap_or(n)));
            }
        }
        runs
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
        // Where the change has a recipe of its own, no path counts.
        let recipe = target::blob_at(trees, base, "recipe.toml")?;
        let recipe = recipe.map(|text| parse(&text, "recipe.toml")).transpose()?;
        let touches = |specs: &[String]| {
            let args = [
                "--no-replace-objects",
                "--no-literal-pathspecs",
                "diff",
                "--name-only",
                "-z",
                "--no-ext-diff",
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
                base,
                head,
                "--",
            ];
            let args = args.into_iter().chain(specs.iter().map(String::as_str));
            Ok(!trees.git.run(&trees.checkout, args)?.is_empty())
        };
        let change = (&recipe.unwrap_or_default(), &touches as Touches<'_>);
        Policy::planned(&tests, build["full"] == true, Some(change))?
    } else {
        Policy::planned(&tests, false, None)?
    };
    let listed = match unit {
        target::REPOSITORY => None,
        unit => Some(target::in_commit(trees, head, unit)?.context("the unit has no unit.toml")?),
    };
    Ok(line(&tests, &policy, os, listed.as_deref()))
}

/// The parser quotes the line that it refuses, so its text is not told.
fn parse<T: serde::de::DeserializeOwned>(text: &str, name: &str) -> Result<T> {
    let parsed = toml::from_str(text).ok();
    parsed.with_context(|| format!("unusable {name}"))
}

/// `unit` is the text of its `unit.toml`. None: a repository, whose Ready can name any OS.
fn line(tests: &Tests, policy: &Policy, os: &str, unit: Option<&str>) -> Option<String> {
    // Each other OS, with whether a Ready can choose it, and what then runs.
    let mut others = Vec::new();
    for other in SYSTEMS.into_iter().filter(|other| *other != os) {
        let arch = unit.map(|unit| target::arch_on(unit, other));
        if let None | Some(Some(_)) = &arch {
            let arch = arch.flatten();
            others.push((other, true, policy.runs(tests, other, arch.as_deref())));
        }
        others.push((other, false, policy.runs(tests, other, None)));
    }
    let mut named = Vec::new();
    for step in tests.step.iter().filter(|step| !step.applies(os)) {
        let on = |chosen: bool| {
            let others = others
                .iter()
                .filter(|(_, can, runs)| *can == chosen && runs.contains(step.name.as_str()));
            others.map(|(os, ..)| *os).collect::<Vec<_>>().join(" or ")
        };
        let name = single_line(&step.name, 80);
        match (on(true), on(false)) {
            (can, _) if !can.is_empty() => named.push(format!("{name}, {can}")),
            (_, not) if !not.is_empty() => {
                named.push(format!(
                    "{name}, {not} (no Ready of this unit can choose it)"
                ));
            }
            _ => {}
        }
    }
    (!named.is_empty()).then(|| format!("Not run here: {}.", named.join("; ")))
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
        let line = |os| line(&tests, &Policy::Whole, os, None);
        assert_eq!(
            line("macos").unwrap(),
            "Not run here: check-lists-pins, linux; shell, linux or windows."
        );
        assert_eq!(line("linux"), None);
        let why = parse::<Tests>("secret", "tests.toml").err().unwrap();
        assert_eq!(why.to_string(), "unusable tests.toml");
    }

    #[test]
    fn a_step_that_the_scope_leaves_out_everywhere_is_not_named() {
        let mut tests = triggers();
        let named = |tests: &Tests, policy: &Policy| {
            let runs = policy.runs(tests, "macos", None);
            runs.into_iter().collect::<Vec<_>>().join(" ")
        };
        // The tester's own rule runs what is for main, the builder's plan does not.
        assert_eq!(named(&tests, &Policy::Whole), "each here main pull");
        let planned = |tests: &Tests, hit: &'static str| {
            let touches = move |specs: &[String]| Ok(specs.iter().any(|s| s.ends_with(hit)));
            Policy::planned(tests, false, Some((&Recipe::default(), &touches))).unwrap()
        };
        assert_eq!(named(&tests, &planned(&tests, "src")), "each here pull");
        let unknown = Policy::planned(&tests, false, None).unwrap();
        assert_eq!(named(&tests, &unknown), "each here pull");
        // A release cut runs as the night does, and an unknown change as both.
        tests.release = Some(Release {
            paths: vec!["releases".into()],
        });
        assert_eq!(
            named(&tests, &planned(&tests, "releases/**")),
            "each here night"
        );
        assert_eq!(named(&tests, &planned(&tests, "src")), "each here pull");
        let unknown = Policy::planned(&tests, false, None).unwrap();
        assert_eq!(named(&tests, &unknown), "each here night pull");
    }

    #[test]
    fn a_step_that_the_change_does_not_touch_is_not_named_unless_another_needs_it() {
        let path = |more: &str| format!("{MAC}\n{more}");
        let tests = tests(&[
            ("base", &path("paths = ['base/**']")),
            ("docs", &path("paths = ['docs/**']")),
            ("unit", &path("paths = ['src/**']\nneeds = ['step:base']")),
        ]);
        let runs = |recipe: &str, full, changed: &'static str| {
            let recipe = parse(recipe, "recipe.toml").unwrap();
            // Only the whole tree less what is named is asked for with an exclusion.
            let touches = move |specs: &[String]| {
                let named = |s: &String| s.ends_with(&format!("glob){changed}"));
                Ok(specs.iter().any(named) != (specs[0] == ":(top)"))
            };
            let policy = Policy::planned(&tests, full, Some((&recipe, &touches))).unwrap();
            line(&tests, &policy, "linux", None)
        };
        let some = Some("Not run here: base, macos; unit, macos.".to_owned());
        let all = Some("Not run here: base, macos; docs, macos; unit, macos.".to_owned());
        assert_eq!(runs("", false, "src/**"), some);
        assert_eq!(runs("", false, "other"), None);
        assert_eq!(runs("", true, "other"), all);
        assert_eq!(runs("", false, "tests.toml"), all);
        assert_eq!(runs("inert = []", false, "src/**"), some);
        assert_eq!(runs("inert = []", false, "other"), all);
        assert_eq!(runs("inert = ['other']", false, "other"), None);
    }

    #[test]
    fn a_platform_that_no_ready_of_the_unit_can_choose_is_stated_as_that() {
        let tests = tests(&[
            ("notary", MAC),
            ("intel", &format!("{MAC}\narch = ['x86_64']")),
            ("registry", "platforms = ['windows', 'macos']"),
        ]);
        let line = |unit| line(&tests, &Policy::Whole, "linux", Some(unit)).unwrap();
        let no = "(no Ready of this unit can choose it)";
        assert_eq!(
            line("platforms = ['linux-x86_64']"),
            format!(
                "Not run here: notary, macos {no}; intel, macos {no}; registry, macos or windows {no}."
            )
        );
        assert_eq!(
            line("platforms = ['linux-x86_64', 'macos-arm64']"),
            format!("Not run here: notary, macos; intel, macos {no}; registry, macos.")
        );
    }
}
