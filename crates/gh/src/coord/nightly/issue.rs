//! A red nightly of the farm's repository opens one issue, or adds a comment to the one that is
//! still open (hgl-ai#3362). The number is kept on the hub, so a closed issue is left alone and
//! the next red nightly opens a new one.
//!
//! The issue names the build and each failed step, unit and test, and holds no text of a log
//! (hgl-ai#3464). A test program can print any line, one of the gate's shape too, so a name
//! from the summary is only looked up: a step in the recipe that ran, a unit in the tree of
//! the built commit, a test in that unit's source there. A name found in none is counted.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use chrono::DateTime;
use hgl_ai_build_client::store;
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{StepStatus, Summary};
use regex::Regex;

use crate::exec::{GhCli, GhLaunch};
use crate::forge::{self, Fence, Forge, ForgeWrite as _, NewIssue};
use crate::guard::Guard;
use crate::{Result, Settings, invalid};

/// The source of the tests that a step of v2 runs.
const V2: &str = "crates";

/// A test function: its attribute, any further attributes and comments, then its name.
static TEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"#\[(?:[A-Za-z0-9_]+::)*test(?:\([^\]]*\))?\]\s*(?:(?:#\[[^\]]*\]|//[^\n]*)\s*)*",
        r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)"
    ))
    .unwrap()
});
static MODULE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bmod\s+([A-Za-z_][A-Za-z0-9_]*)\s*[;{]").unwrap());

/// The names an issue may hold.
#[derive(Default)]
struct Listed {
    steps: BTreeSet<String>,
    units: BTreeSet<String>,
    /// The directory of the test's source, and the test.
    tests: BTreeSet<(String, String)>,
}

fn key(repo: &str) -> String {
    format!("nightly.issue.{repo}")
}

/// A failure as the summary has it, not yet looked up: its step, its directory and its test.
type Claim<'a> = (&'a str, &'a str, Option<&'a str>);

/// v3's gate states `<unit>: test <name>`, or `<unit>: <command>`; a step with a test parser
/// gives names.
fn claims(run: &Summary) -> BTreeSet<Claim<'_>> {
    let tests = run.tests.failures.iter();
    let gate = run.errors.iter().filter(|e| e.step.starts_with("v3-"));
    tests
        .map(|t| (t.step.as_str(), V2, Some(t.name.as_str())))
        .chain(gate.map(|e| {
            let (unit, what) = e.message.split_once(": ").unwrap_or((&e.message, ""));
            (e.step.as_str(), unit, what.strip_prefix("test "))
        }))
        .collect()
}

/// The gate's targets with an integration tier: ci/v3-gate.sh takes them from the tree too.
fn units(paths: &[String]) -> BTreeSet<String> {
    paths
        .iter()
        .filter_map(|p| p.strip_suffix("/Cargo.toml"))
        .filter(|dir| match dir.strip_prefix("units/") {
            Some(name) => !name.contains('/'),
            None => ["kit", "integration/landing"].contains(dir),
        })
        .map(str::to_owned)
        .collect()
}

/// Those of `wanted` that are tests in the source under `dir`: the last part of the name is a
/// test function there, and each part before it a module.
async fn tests_in<'a>(
    forge: &impl Forge,
    run: &Summary,
    paths: &[String],
    dir: &str,
    wanted: &BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
    let head = run.head.as_deref().unwrap_or_default();
    let parts: BTreeSet<&str> = wanted.iter().flat_map(|name| name.split("::")).collect();
    let mut files: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| p.strip_prefix(dir).is_some_and(|p| p.starts_with('/')) && p.ends_with(".rs"))
        .collect();
    // A test is most often in the file its modules name: the reads end when all are found.
    files.sort_by_key(|p| {
        let stem = p.trim_end_matches(".rs");
        Reverse(stem.split('/').filter(|part| parts.contains(part)).count())
    });
    let (mut tests, mut modules) = (BTreeSet::new(), BTreeSet::new());
    let mut found = BTreeSet::new();
    for path in files {
        if found.len() == wanted.len() {
            break;
        }
        // Without a file, its tests are not named.
        let text = match forge.file_at(&run.repo, path, head).await {
            Ok(file) => file.map_or_else(Vec::new, |f| f.content),
            Err(e) => {
                tracing::warn!("reading the tests of {path} for the nightly issue: {e}");
                continue;
            }
        };
        let text = String::from_utf8_lossy(&text);
        let names = |of: &Regex| -> Vec<String> {
            of.captures_iter(&text).map(|c| c[1].to_owned()).collect()
        };
        tests.extend(names(&TEST));
        modules.extend(names(&MODULE));
        found = wanted
            .iter()
            .copied()
            .filter(|name| {
                let mut parts = name.rsplit("::");
                parts.next().is_some_and(|test| tests.contains(test))
                    && parts.all(|module| modules.contains(module))
            })
            .collect();
    }
    found
}

async fn listed(forge: &impl Forge, steps: BTreeSet<String>, run: &Summary) -> Result<Listed> {
    let mut out = Listed {
        steps,
        ..Listed::default()
    };
    let claims = claims(run);
    if claims.is_empty() {
        return Ok(out);
    }
    let head = run.head.as_deref().unwrap_or_default();
    let paths = forge.paths_at(&run.repo, head).await?;
    out.units = units(&paths);
    let mut wanted: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (step, dir, test) in claims {
        // No test has another character in its name: such a claim is worth no read.
        let path = |c: char| c.is_ascii_alphanumeric() || "_:".contains(c);
        if let Some(test) = test
            && test.chars().all(path)
            && out.steps.contains(step)
            && (dir == V2 || out.units.contains(dir))
        {
            wanted.entry(dir).or_default().insert(test);
        }
    }
    for (dir, wanted) in wanted {
        let found = tests_in(forge, run, &paths, dir, &wanted).await;
        out.tests
            .extend(found.into_iter().map(|t| (dir.to_owned(), t.to_owned())));
    }
    Ok(out)
}

fn text(run: &Summary, listed: &Listed) -> String {
    let mut out = format!(
        "Nightly build `{}` on {} failed at `{}`.\n\n",
        run.id,
        run.platform,
        run.head.as_deref().unwrap_or("unknown"),
    );
    // What is not named here: not listed, or beyond the first ones that the hub's copy keeps.
    let mut unnamed = run.errors_total.saturating_sub(run.errors.len() as u64)
        + run
            .tests
            .failed
            .saturating_sub(run.tests.failures.len() as u64);
    for step in run.steps.iter().filter(|s| s.status == StepStatus::Fail) {
        if !listed.steps.contains(&step.name) {
            unnamed += 1;
            continue;
        }
        let limit = match step.limit.as_deref() {
            Some("time") => " (time limit)",
            Some("memory") => " (memory limit)",
            _ => "",
        };
        out += &format!("- step `{}`{limit}\n", step.name);
    }
    let mut failed = BTreeSet::new();
    for (step, dir, test) in claims(run) {
        let test = test.map(|t| (dir.to_owned(), t.to_owned()));
        let known = listed.steps.contains(step)
            && (dir == V2 || listed.units.contains(dir))
            && test.as_ref().is_none_or(|t| listed.tests.contains(t));
        match test {
            _ if !known => unnamed += 1,
            Some((_, test)) if dir == V2 => _ = failed.insert(format!("- `{step}`: `{test}`\n")),
            Some((_, test)) => _ = failed.insert(format!("- `{step}`: `{dir}: test {test}`\n")),
            None => _ = failed.insert(format!("- `{step}`: `{dir}`\n")),
        }
    }
    if !failed.is_empty() || unnamed > 0 {
        out += "\nFailed:\n";
    }
    out.extend(failed);
    if unnamed > 0 {
        out += &format!("- and {unnamed} more in the logs\n");
    }
    out + "\nThe step logs have the rest: `hgl-ai build status` with the build's id.\n"
}

/// The steps of the recipe that `run` ran.
async fn steps(bus: &Bus, run: &Summary) -> Result<BTreeSet<String>> {
    let Some(rev) = run.recipe_rev else {
        return Ok(BTreeSet::new());
    };
    let stored = store::recipe_get(bus, &run.repo, Some(rev))
        .await
        .map_err(|_| invalid("cannot read the nightly's recipe"))?;
    let steps = stored.into_iter().flat_map(|r| r.recipe.steps);
    Ok(steps.map(|s| s.name).collect())
}

/// State the failed nightly `run` on the open issue, or open one. A second call for one build
/// writes nothing: its id is in the text, and in the key of an issue it opened.
pub(super) async fn report(bus: &Bus, s: &Settings, run: &Summary, due: i64) -> Result<()> {
    let repo = run.repo.as_str();
    let (known, revision) = match bus.build_get(&key(repo)).await? {
        Some(entry) => (
            serde_json::from_slice::<u64>(&entry.value)
                .map_err(|_| invalid("invalid nightly issue"))?,
            entry.revision,
        ),
        None => (0, 0),
    };
    let gh = GhCli::for_repo(s, repo, GhLaunch::Unattended)?;
    let provider = forge::for_repo(&gh, s, repo)?;
    let guard = Guard::new(Some(bus), None);
    let forge = forge::Guarded::new(&provider, guard);
    let open = match known {
        0 => None,
        n => forge.issue(repo, n).await?.filter(|i| i.state == "open"),
    };
    if let Some(open) = open {
        let stated = |body: &str| body.contains(&run.id);
        let comments = forge.issue_comments(repo, known).await?;
        if open.body.as_deref().is_some_and(stated) || comments.iter().any(|c| stated(&c.body)) {
            return Ok(());
        }
        let body = text(run, &listed(&forge, steps(bus, run).await?, run).await?);
        return forge.post_comment(repo, known, &body).await;
    }
    let first_attempt =
        DateTime::from_timestamp(due, 0).ok_or_else(|| invalid("invalid nightly slot"))?;
    let body = text(run, &listed(&forge, steps(bus, run).await?, run).await?);
    let made = forge
        .create_issue(
            repo,
            &NewIssue {
                key: format!("nightly-red/{}", run.id),
                first_attempt,
                title: "Nightly red: tests fail on main".into(),
                body,
                labels: Vec::new(),
            },
            &Fence::new(guard),
        )
        .await?;
    let bytes = serde_json::to_vec(&made.number).expect("a number encodes");
    bus.build_update_revision(&key(repo), &bytes, revision)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::forgejo::Fixture;
    use hgl_ai_proto::build::StepSummary;
    use serde_json::json;

    #[tokio::test]
    async fn only_names_of_the_recipe_and_the_built_tree_are_stated() {
        const HEAD: &str = "1111111111111111111111111111111111111111";
        // Made-up values in every place that a program under test can write to.
        const SECRETS: [&str; 7] = [
            "synthetic-a",
            "synthetic_b",
            "synthetic_c",
            "synthetic_d",
            "synthetic_e",
            "synthetic_f",
            "synthetic_g",
        ];
        let error = |step: &str, message: &str| {
            serde_json::from_value(json!({"step": step, "message": message, "start": 0, "end": 1}))
                .unwrap()
        };
        let test = |name: &str| {
            serde_json::from_value(json!({"step": "test", "name": name,
                "message": "synthetic-a", "start": 0, "end": 1}))
            .unwrap()
        };
        let mut run: Summary = serde_json::from_value(json!({
            "v": 1, "id": "b1", "repo": "hgl-ai", "head": HEAD, "host": "linux",
            "platform": "linux", "executor": "local", "status": "fail",
            "started_at": "20261222T000000Z", "log_dir": "", "steps": [],
        }))
        .unwrap();
        let mut limited = StepSummary::new("v3-integration", StepStatus::Fail);
        limited.limit = Some("time".into());
        let mut odd = StepSummary::new("test", StepStatus::Fail);
        odd.limit = Some("synthetic-a".into());
        run.steps = vec![
            StepSummary::new("fmt", StepStatus::Pass),
            limited,
            odd,
            StepSummary::new("synthetic_b", StepStatus::Fail),
        ];
        run.errors = vec![
            error("v3-integration", "units/cap: test a::one"),
            error(
                "v3-integration",
                "units/cap: cargo test --locked synthetic-a",
            ),
            error("v3-integration", "kit: test deep"),
            error("v3-integration", "password=synthetic-a"),
            error("v3-integration", "units/synthetic_c: test a::one"),
            error("v3-integration", "units/cap: test synthetic_d"),
            error("v3-integration", "units/cap: test synthetic_e::one"),
            error("v3-integration", "units/cap: test a::helper"),
            error(
                "v3-integration",
                "units/cap: test a::one password=synthetic-a",
            ),
            error("v3-synthetic_f", "units/cap: test a::one"),
            // An error line of another step may be any text of its log.
            error("test", "synthetic-a"),
        ];
        run.errors_total = 13;
        run.tests.failures = vec![test("b::two"), test("synthetic_g")];
        run.tests.failed = 2;

        let fx = Fixture::new(&["hgl-ai"]);
        fx.api.set(|r| {
            r.main = HEAD.into();
            for (path, text) in [
                ("units/cap/Cargo.toml", ""),
                ("units/cap/src/lib.rs", "mod a;"),
                (
                    "units/cap/src/a.rs",
                    "fn helper() {}\n#[tokio::test(start_paused = true)]\n// Why.\nasync fn one() {}\n",
                ),
                ("kit/Cargo.toml", ""),
                ("kit/tests/kit.rs", "#[test]\n#[ignore]\nfn deep() {}"),
                ("crates/x/src/lib.rs", "mod b {\n    #[test]\n    fn two() {}\n}"),
            ] {
                r.file(HEAD, path, text);
            }
        });
        let steps = ["fmt", "test", "v3-integration"].map(String::from).into();
        let listed = fx
            .run(async {
                let forge = forge::for_repo(&fx.gh, &fx.s, "hgl-ai").unwrap();
                listed(&forge, steps, &run).await.unwrap()
            })
            .await;
        let text = text(&run, &listed);
        assert_eq!(
            text,
            format!(
                "Nightly build `b1` on linux failed at `{HEAD}`.\n\n\
                 - step `v3-integration` (time limit)\n\
                 - step `test`\n\n\
                 Failed:\n\
                 - `test`: `b::two`\n\
                 - `v3-integration`: `kit: test deep`\n\
                 - `v3-integration`: `units/cap: test a::one`\n\
                 - `v3-integration`: `units/cap`\n\
                 - and 11 more in the logs\n\n\
                 The step logs have the rest: `hgl-ai build status` with the build's id.\n"
            )
        );
        assert!(SECRETS.iter().all(|s| !text.contains(s)), "{text}");
    }
}
