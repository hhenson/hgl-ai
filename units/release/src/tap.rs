//! The tap's pull request (hgl-ai#4356, from `check_tap` and `check_tap_checks` of
//! `tooling/release-run.sh`): which one it is, what it may change, and which checks its head has
//! to have passed. A workflow of the released repository opens it. Nothing here reads or writes.

use anyhow::{Result, bail, ensure};

use crate::{
    formula,
    list::{Entry, How, TapFlow, Target},
    published::archives_at,
    redact::line,
};

/// The app whose check runs count: another one may use the same name.
const ACTIONS: &str = "github-actions";

/// A formula of the tap, by the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formula {
    pub name: String,
    /// The target of the list, which names its check.
    pub target: String,
    /// Its template in the released repository, where it has one.
    pub template: Option<String>,
    /// The archives that it installs from: each of them, and nothing else.
    pub archives: Vec<String>,
    /// The platforms whose bottle it has to have.
    pub bottles: Vec<String>,
}

/// The tap of one release at one version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tap {
    pub repo: String,
    /// The branch of the pull request.
    pub branch: String,
    pub formulae: Vec<Formula>,
    /// The checks that the head has to have passed.
    pub checks: Vec<String>,
    /// Whether the unit merges it.
    pub merges: bool,
}

impl Tap {
    /// `None`: the release has no formula. An error is what the list has to say first. It is one
    /// pull request, so what the list says of it is the same for each of its formulae.
    pub fn of(r: &Entry, version: &str) -> Result<Option<Self>> {
        let How::Sources(release) = &r.how else {
            return Ok(None);
        };
        let targets = release.targets.iter();
        let archives = targets.flat_map(|target| archives_at(target, version));
        let archives: Vec<_> = archives.map(|archive| archive.name).collect();
        let mut found: Option<Self> = None;
        for target in &release.targets {
            let Target::HomebrewTap {
                name,
                repo,
                formula,
                flow,
                template,
                branch,
                checks,
                bottles,
                merge,
                ..
            } = target
            else {
                continue;
            };
            ensure!(
                matches!(flow, TapFlow::WorkflowPr),
                "{name}: this version of the unit serves the flow `workflow-pr` alone"
            );
            let Some(branch) = branch else {
                bail!("{name}: the list does not name the `branch` of the tap's pull request");
            };
            ensure!(
                !checks.is_empty(),
                "{name}: the list names no `checks` that the tap's pull request has to pass"
            );
            let before = format!("{formula}-{version}");
            let is_its = |archive: &&String| {
                let rest = archive.strip_prefix(&before);
                rest.is_some_and(|rest| rest.starts_with(['-', '.']))
            };
            let its: Vec<_> = archives.iter().filter(is_its).cloned().collect();
            ensure!(
                !its.is_empty(),
                "{name}: the list has no archive that the formula {formula} could install from"
            );
            let own = Self {
                repo: repo.clone(),
                branch: branch.replace("{version}", version),
                formulae: vec![Formula {
                    name: formula.clone(),
                    target: name.clone(),
                    template: template.clone(),
                    archives: its,
                    bottles: bottles.clone(),
                }],
                checks: checks.clone(),
                merges: *merge,
            };
            match &mut found {
                None => found = Some(own),
                Some(tap) => {
                    tap.formulae.extend(own.formulae.iter().cloned());
                    let whole = Self {
                        formulae: tap.formulae.clone(),
                        ..own
                    };
                    ensure!(
                        *tap == whole,
                        "{name}: the list has another `repo`, `branch`, `checks` or `merge` for \
                         another formula of the same release"
                    );
                }
            }
        }
        Ok(found)
    }
}

/// A pull request of the tap from the release's branch to `main`, open or merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pull {
    pub number: u64,
    pub head: String,
    pub url: String,
    /// The commit that brought it to `main`. `None`: it is open.
    pub merged: Option<String>,
}

/// The one of the release. `None`: there is none.
pub fn the_one<'a>(tap: &Tap, pulls: &'a [Pull]) -> Result<Option<&'a Pull>> {
    match pulls {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        more => bail!(
            "{} has {} pull requests from {}, open or merged",
            tap.repo,
            more.len(),
            tap.branch
        ),
    }
}

/// A file that the pull request changes, as GitHub lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Changed {
    pub file: String,
    /// `added`, `modified`, `removed`, `renamed` and others.
    pub status: String,
}

/// Check that it changes the listed formulae and nothing else.
pub fn changes_formulae_alone(tap: &Tap, files: &[Changed]) -> Result<()> {
    let is_its = |file: &str| {
        let mut own = tap.formulae.iter();
        own.any(|formula| formula::file(&formula.name) == file)
    };
    let may = |c: &Changed| matches!(&*c.status, "added" | "modified") && is_its(&c.file);
    let others = files.iter().filter(|c| !may(c));
    let others: Vec<_> = others
        // As JSON, so that a line end in a name shows.
        .map(|c| line(&format!("{} ({})", serde_json::json!(c.file), c.status)))
        .collect();
    ensure!(
        others.is_empty(),
        "it changes more than the formulae of this release: {}",
        others.join(", ")
    );
    Ok(())
}

/// One run of a check at a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    /// A later one has a higher number.
    pub id: u64,
    pub name: String,
    pub head: String,
    /// The app that made it.
    pub app: String,
    pub is_over: bool,
    pub conclusion: Option<String>,
}

/// How the checks of a head stand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checks {
    Passed,
    /// `is_shown`: GitHub shows a run of the one that is named.
    Wait {
        why: String,
        is_shown: bool,
    },
    Failed(String),
}

/// By the newest run of each check of the list at this head. One that failed is named before one
/// that is waited for.
pub fn stand(tap: &Tap, head: &str, runs: &[Checked]) -> Checks {
    let mut wait = None;
    for name in &tap.checks {
        let its = |run: &&Checked| run.name == *name && run.head == head && run.app == ACTIONS;
        let Some(newest) = runs.iter().filter(its).max_by_key(|run| run.id) else {
            let why = format!("GitHub shows no check {name} of it yet");
            let is_shown = false;
            wait = Some(Checks::Wait { why, is_shown });
            continue;
        };
        if !newest.is_over {
            let why = format!("its check {name} is not over");
            let is_shown = true;
            wait.get_or_insert(Checks::Wait { why, is_shown });
            continue;
        }
        let ending = newest.conclusion.as_deref().unwrap_or("no conclusion");
        if ending != "success" {
            return Checks::Failed(format!("its check {name} ended with {}", line(ending)));
        }
    }
    wait.unwrap_or(Checks::Passed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::List;

    fn tap() -> Tap {
        let list = List::own().unwrap();
        let tap = Tap::of(list.release("hgl-compiler").unwrap(), "2026.12.11");
        tap.unwrap().unwrap()
    }

    fn changed(file: &str, status: &str) -> Changed {
        Changed {
            file: file.into(),
            status: status.into(),
        }
    }

    /// The two rows of the compiler are one pull request, and each row of the list says what has
    /// to have passed at its head (hgl-ai#4438).
    #[test]
    fn the_list_says_which_pull_request_and_which_checks() {
        let tap = tap();
        let names: Vec<_> = tap.formulae.iter().map(|f| &*f.name).collect();
        assert_eq!(names, ["hgl", "hgl-debug"]);
        // The name of the one begins that of the other.
        let its = ["macos-arm64", "linux-x86_64"].map(|on| format!("hgl-2026.12.11-{on}.tar.gz"));
        assert_eq!(tap.formulae[0].archives, its);
        assert_eq!(tap.formulae[0].bottles, ["arm64_tahoe"]);
        assert_eq!(tap.formulae[1].archives.len(), 2);
        assert!(tap.formulae[1].bottles.is_empty());
        assert_eq!(tap.checks, ["linux-formula"]);
        assert!(tap.branch.ends_with("/hgl-2026.12.11") && tap.merges);
        let list = List::own().unwrap();
        let of = |repo: &str| Tap::of(list.release(repo).unwrap(), "1").unwrap();
        let own = of("hgl-ai").unwrap();
        assert_eq!(own.checks, ["linux-formula"]);
        assert!(own.formulae[0].template.is_some());
        assert_eq!(own.formulae[0].archives.len(), 3);
        assert_eq!(of("hgraph"), None);
        assert_eq!(of("hgl_jetbrains_plugin"), None);
    }

    fn listed(rows: &str) -> Result<Option<Tap>> {
        let text = format!(
            "[[sync]]\nrepo = \"tap\"\nfrom = \"github\"\n[[release]]\nrepo = \"demo\"\n\
             [release.version]\nscheme = \"semver\"\ntag = \"{{version}}\"\nnext = \"tag\"\n\
             sources = []\n[release.trigger]\nkind = \"none\"\ntimeout = \"1m\"\n\
             [[release.target]]\nname = \"assets\"\nkind = \"github-release\"\n\
             assets = [\"x-{{version}}.zip\", \"y-{{version}}.zip\"]\nchecksums = \"sha256\"\n{rows}"
        );
        let list = List::parse(&text, "holder").unwrap();
        Tap::of(list.release("demo").unwrap(), "1.2.3")
    }

    fn row(formula: &str, more: &str) -> String {
        format!(
            "[[release.target]]\nname = \"tap-{formula}\"\nkind = \"homebrew-tap\"\nrepo = \"tap\"\n\
             formula = \"{formula}\"\nflow = \"workflow-pr\"\n{more}"
        )
    }

    #[test]
    fn a_list_that_does_not_say_what_has_to_pass_merges_nothing() {
        let whole = "branch = \"r-{version}\"\nchecks = [\"a\"]\nmerge = true\n";
        assert_eq!(listed(&row("x", whole)).unwrap().unwrap().branch, "r-1.2.3");
        for (more, why) in [
            ("checks = [\"a\"]\nmerge = true\n", "`branch`"),
            ("branch = \"r-{version}\"\nmerge = true\n", "`checks`"),
        ] {
            let error = listed(&row("x", more)).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
        let error = listed(&row("z", whole)).unwrap_err().to_string();
        assert!(error.contains("no archive"), "{error}");
        let two = |other: &str| listed(&(row("x", whole) + &row("y", other)));
        assert_eq!(two(whole).unwrap().unwrap().formulae.len(), 2);
        for other in [
            "branch = \"s-{version}\"\nchecks = [\"a\"]\nmerge = true\n",
            "branch = \"r-{version}\"\nchecks = [\"b\"]\nmerge = true\n",
            "branch = \"r-{version}\"\nchecks = [\"a\"]\n",
        ] {
            assert!(two(other).is_err(), "{other}");
        }
    }

    #[test]
    fn a_change_of_another_file_is_named() {
        let of = |files: &[Changed]| changes_formulae_alone(&tap(), files);
        let good = [
            changed("Formula/hgl.rb", "modified"),
            changed("Formula/hgl-debug.rb", "added"),
        ];
        of(&good).unwrap();
        for bad in [
            changed("Formula/other.rb", "modified"),
            changed("Formula/hgl.rb", "removed"),
            changed("Formula/hgl.rb", "renamed"),
            changed("Formula/hgl.rb\nFormula/hgl-debug.rb", "modified"),
            changed("formula/hgl.rb", "modified"),
            changed("README.md", "added"),
        ] {
            let why = of(&[good[0].clone(), bad.clone()]).unwrap_err().to_string();
            let name = serde_json::json!(bad.file).to_string();
            assert!(why.contains(&format!("{name} ({})", bad.status)), "{why}");
        }
    }

    #[test]
    fn the_newest_run_of_each_check_at_the_head_counts() {
        let head = "a".repeat(40);
        let run = |id: u64, conclusion: Option<&str>| Checked {
            id,
            name: "linux-formula".into(),
            head: head.clone(),
            app: ACTIONS.into(),
            is_over: conclusion.is_some(),
            conclusion: conclusion.map(str::to_owned),
        };
        let of = |runs: &[Checked]| stand(&tap(), &head, runs);
        let good = run(5, Some("success"));
        assert_eq!(of(std::slice::from_ref(&good)), Checks::Passed);
        let shown = |checks: Checks| match checks {
            Checks::Wait { is_shown, .. } => Some(is_shown),
            _ => None,
        };
        // It was started again after it had passed.
        assert_eq!(shown(of(&[run(6, None), good.clone()])), Some(true));
        for ending in ["failure", "cancelled", "skipped", "neutral"] {
            let runs = [good.clone(), run(6, Some(ending))];
            assert!(matches!(of(&runs), Checks::Failed(_)), "{ending}");
        }
        assert_eq!(of(&[run(4, Some("failure")), good.clone()]), Checks::Passed);
        // Of another name, commit or app it is none.
        let mut others = [good.clone(), good.clone(), good];
        others[0].name = "other".into();
        others[1].head = "b".repeat(40);
        others[2].app = "another".into();
        assert_eq!(shown(of(&others)), Some(false));
    }

    #[test]
    fn two_pull_requests_are_one_too_many() {
        let pull = |number| Pull {
            number,
            head: "a".repeat(40),
            url: String::new(),
            merged: None,
        };
        let (one, two) = (pull(1), pull(2));
        assert_eq!(the_one(&tap(), &[]).unwrap(), None);
        let alone = std::slice::from_ref(&one);
        assert_eq!(the_one(&tap(), alone).unwrap(), Some(&one));
        assert!(the_one(&tap(), &[one.clone(), two]).is_err());
    }
}
