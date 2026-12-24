//! The `units` command: each `unit.toml` names contracts that exist; a version that is
//! consumed and that no unit provides is reported; a lock file takes its third-party
//! packages only at versions that the root `Cargo.lock` names; third-party versions that
//! lag are reported; each unit has a `recipe.toml` and a `tests.toml` of the right form,
//! and its recipe lints its integration tests on each platform of the unit.
//! The platform and release list checks of page 5 come with the release unit.
//!
//! Rules: `unit-toml`, `unknown-contract`, `unprovided`, `recipe`, `tests`, `lock-source`
//! and `lock-lag`. v2 has no code for the first three and the last: they are new and
//! small. `recipe` and `tests` are `crate::recipe`, copied from v2's `Recipe`;
//! `lock-source` is `crate::locks`, moved from v2's `v3-locks`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use hgl_ai_kit::command::{Ctx, Done};

use crate::{
    finding::{Finding, Report},
    locks,
    options::Options,
    recipe::{Arch, Platform, Recipe, StepTrigger},
    source::{Input, Source},
};

pub fn run(ctx: &Ctx) -> Result<Done> {
    let options = Options::parse(ctx, false)?;
    check(&Input::read(ctx, &options, false)?)?.finish()
}

/// `contracts/<dir>/<id>.schema.json`: the id and the directory.
fn contract_id(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("contracts/")?;
    let (dir, file) = rest.split_once('/')?;
    Some((dir, file.strip_suffix(".schema.json")?))
}

/// `^[a-z][a-z0-9_-]*(\.[a-z][a-z0-9_-]*)*\.v[1-9][0-9]*$`: `file.unit.v1`'s id.
fn id_ok(id: &str) -> bool {
    let Some((name, version)) = id.rsplit_once(".v") else {
        return false;
    };
    !version.is_empty()
        && !version.starts_with('0')
        && version.bytes().all(|b| b.is_ascii_digit())
        && name.split('.').all(|part| {
            part.starts_with(|c: char| c.is_ascii_lowercase())
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
        })
}

fn name_ok(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A platform of a `unit.toml`, `linux-arm64`, as a recipe's step names its two parts.
fn platform(p: &str) -> Option<(Platform, Arch)> {
    let (os, arch) = p.split_once('-')?;
    let arch = match arch {
        "x86_64" => Arch::X86_64,
        "arm64" => Arch::Aarch64,
        _ => return None,
    };
    Some((os.parse().ok()?, arch))
}

/// What a `unit.toml` says that the other rules read.
#[derive(Default)]
struct UnitToml {
    platforms: Vec<String>,
    provides: Vec<String>,
    consumes: Vec<String>,
}

/// `unit.toml` read as `file.unit.v1`: its form, by the directory's name.
fn unit_toml(dir: &str, text: &str) -> Result<UnitToml, String> {
    let doc: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| format!("does not parse: {}", e.message()))?;
    let string = |key: &str| doc.get(key).and_then(toml::Value::as_str);
    match string("name") {
        None => return Err("`name` is missing or not text".into()),
        Some(name) if !name_ok(name) => return Err(format!("name {name:?} is not a unit name")),
        Some(name) if name != dir => {
            return Err(format!("name {name:?} is not its directory's, {dir:?}"));
        }
        Some(_) => {}
    }
    if string("job").is_none_or(str::is_empty) {
        return Err("`job` is missing or empty".into());
    }
    let list = |key: &str, required: bool, ok: &dyn Fn(&str) -> bool| match doc.get(key) {
        None if required => Err(format!("`{key}` is missing")),
        None => Ok(Vec::new()),
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_str() {
                Some(s) if ok(s) => Ok(s.to_owned()),
                _ => Err(format!("`{key}` has an entry that is not valid: {item}")),
            })
            .collect(),
        Some(_) => Err(format!("`{key}` is not a list")),
    };
    let platforms = list("platforms", true, &|p| platform(p).is_some())?;
    list("commands", false, &|c| {
        c.starts_with(|ch: char| ch.is_ascii_lowercase())
            && c.chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    })?;
    Ok(UnitToml {
        platforms,
        provides: list("provides", false, &id_ok)?,
        consumes: list("consumes", false, &id_ok)?,
    })
}

/// Whether a manifest has the feature `integration`, which its integration tests are
/// behind. A manifest that does not parse has none here: Cargo refuses it by itself.
fn has_integration(manifest: &str) -> bool {
    manifest.parse::<toml::Table>().is_ok_and(|doc| {
        doc.get("features")
            .and_then(|f| f.get("integration"))
            .is_some()
    })
}

/// The lint that a recipe must run, word for word.
const LINT: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";

/// Whether `run`, a script of `sh -c`, runs [`LINT`] and fails where it fails. It reads
/// only plain `cargo` commands joined by `&&` or on lines of their own, comment lines and
/// a first line `set -e`. Any other script is refused, since its status is not known.
/// Only what separates lines and words for the shell does so here.
fn fails_with_the_lint(run: &str) -> bool {
    const BLANK: [char; 2] = [' ', '\t'];
    fn words(command: &str) -> Vec<&str> {
        let words = command.split(BLANK);
        words.filter(|word| !word.is_empty()).collect()
    }
    let mut lines: Vec<&str> = run
        .split('\n')
        .map(|line| line.trim_matches(BLANK))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let stops = lines.first() == Some(&"set -e");
    if stops {
        lines.remove(0);
    }
    let lists: Vec<Vec<Vec<&str>>> = lines
        .iter()
        .map(|line| line.split("&&").map(words).collect())
        .collect();
    let plain = |word: &&str| {
        word.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=./,:+@".contains(c))
    };
    if !lists
        .iter()
        .flatten()
        .all(|command| command.first() == Some(&"cargo") && command.iter().all(plain))
    {
        return false;
    }
    let lint = words(LINT);
    lists.iter().enumerate().any(|(at, list)| {
        if at + 1 == lists.len() {
            // The status of the last line is the script's.
            list.contains(&lint)
        } else {
            // `set -e` does not stop where a command before the last of an `&&` list fails:
            // the lint must be alone, neither skipped nor followed.
            stops && list.len() == 1 && list.contains(&lint)
        }
    })
}

/// Whether a build of a change on this platform fails where the integration tests do not
/// pass the lint.
fn lints_every_feature(recipe: &Recipe, (os, arch): (Platform, Arch)) -> bool {
    // A variable can turn the lint off (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, a wrapper,
    // `PATH`), so none may be set for it.
    if !recipe.env.is_empty() {
        return false;
    }
    recipe.steps.iter().any(|step| {
        step.on
            .as_ref()
            .is_none_or(|on| on.contains(&StepTrigger::PullRequest))
            // The unit's own package, in a step that no `left_out` can name.
            && step.cwd == "."
            && step.env.is_empty()
            && step.target.is_none()
            && step.package.is_none()
            && step.run_on(os, arch).is_some_and(fails_with_the_lint)
    })
}

/// A file of a unit that must be there and of the right form.
fn form(
    out: &mut Report,
    head: &dyn Source,
    unit: &str,
    file: &str,
    rule: &'static str,
    read: impl Fn(&str) -> Result<Recipe, crate::recipe::RecipeError>,
) -> Result<Option<Recipe>> {
    let path = format!("units/{unit}/{file}");
    let Some(text) = head.read(&path)? else {
        out.push(Finding::new(rule, path, format!("{file} is missing")));
        return Ok(None);
    };
    match read(&text) {
        Err(error) => {
            out.push(Finding::new(rule, path, error.to_string()));
            Ok(None)
        }
        Ok(recipe) => {
            if recipe.unit.as_deref().is_some_and(|u| u != unit) {
                out.push(Finding::new(
                    rule,
                    path,
                    format!("`unit` is not its directory's, {unit:?}"),
                ));
            }
            Ok(Some(recipe))
        }
    }
}

pub fn check(input: &Input) -> Result<Report> {
    let head = input.head.as_ref();
    let paths = head.paths()?;
    let mut out = Report::new("units");
    let tracked: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
    let units: BTreeSet<&str> = paths
        .iter()
        .filter_map(|p| p.strip_prefix("units/")?.split_once('/').map(|(u, _)| u))
        .collect();
    // Every contract by id, and the ids that every unit shares (`contracts/common/`).
    let mut ids = BTreeSet::new();
    let mut common = BTreeSet::new();
    for (dir, id) in paths.iter().filter_map(|p| contract_id(p)) {
        ids.insert(id);
        if dir == "common" {
            common.insert(id);
        }
    }
    let mut parsed: BTreeMap<&str, UnitToml> = BTreeMap::new();
    for &unit in &units {
        let path = format!("units/{unit}/unit.toml");
        match head.read(&path)? {
            None => out.push(Finding::new("unit-toml", path, "unit.toml is missing")),
            Some(text) => match unit_toml(unit, &text) {
                Ok(toml) => {
                    parsed.insert(unit, toml);
                }
                Err(message) => out.push(Finding::new("unit-toml", path, message)),
            },
        }
    }
    // A unit.toml that cannot be read may provide what another consumes: not judged then.
    let judge_provided = parsed.len() == units.len();
    let provided: BTreeSet<&str> = parsed
        .values()
        .flat_map(|u| u.provides.iter().map(String::as_str))
        .collect();
    for (unit, toml) in &parsed {
        let path = format!("units/{unit}/unit.toml");
        for (verb, list) in [("provides", &toml.provides), ("consumes", &toml.consumes)] {
            for id in list {
                if !ids.contains(id.as_str()) {
                    out.push(Finding::new(
                        "unknown-contract",
                        &path,
                        format!("{verb} {id}, which no contract has"),
                    ));
                }
            }
        }
        for id in &toml.consumes {
            if judge_provided
                && ids.contains(id.as_str())
                && !common.contains(id.as_str())
                && !provided.contains(id.as_str())
            {
                out.push(
                    Finding::new(
                        "unprovided",
                        &path,
                        format!("consumes {id}, which no unit provides"),
                    )
                    .advisory(),
                );
            }
        }
    }
    for &unit in &units {
        let recipe = form(&mut out, head, unit, "recipe.toml", "recipe", |t| {
            Recipe::parse(t)
        })?;
        // Without it, a lint error in these tests lands and v2's gate then fails on main
        // (hgl-ai#4320). A unit.toml that cannot be read has a finding of its own.
        if let (Some(recipe), Some(toml)) = (recipe, parsed.get(unit))
            && head
                .read(&format!("units/{unit}/Cargo.toml"))?
                .is_some_and(|manifest| has_integration(&manifest))
        {
            if toml.platforms.is_empty() {
                out.push(Finding::new(
                    "unit-toml",
                    format!("units/{unit}/unit.toml"),
                    "`platforms` is empty: no build lints the integration tests",
                ));
            }
            let without: Vec<&str> = toml
                .platforms
                .iter()
                .map(String::as_str)
                .filter(|p| platform(p).is_some_and(|p| !lints_every_feature(&recipe, p)))
                .collect();
            if !without.is_empty() {
                out.push(Finding::new(
                    "recipe",
                    format!("units/{unit}/recipe.toml"),
                    format!(
                        "no step lints the integration tests and fails with the lint on {}: \
                         run `{LINT}` in a step of its own, with no `env` in the step or the recipe",
                        without.join(", ")
                    ),
                ));
            }
        }
        form(&mut out, head, unit, "tests.toml", "tests", |t| {
            Recipe::parse_tests(t)
        })?;
    }
    // Rule 3: the locks of the kit and of each unit that has a manifest.
    let mut locks_of: Vec<String> = Vec::new();
    if tracked.contains("kit/Cargo.toml") {
        locks_of.push("kit/Cargo.lock".into());
    }
    for &unit in &units {
        if tracked.contains(format!("units/{unit}/Cargo.toml").as_str()) {
            locks_of.push(format!("units/{unit}/Cargo.lock"));
        }
    }
    if !locks_of.is_empty() {
        let known = match head.read("Cargo.lock")? {
            None => {
                out.push(Finding::new(
                    "lock-source",
                    "Cargo.lock",
                    "the root lock is missing",
                ));
                None
            }
            Some(text) => match locks::sourced(&text) {
                Ok(known) => Some(known),
                Err(message) => {
                    out.push(Finding::new("lock-source", "Cargo.lock", message));
                    None
                }
            },
        };
        let mut read = Vec::new();
        for lock in locks_of {
            match head.read(&lock)? {
                None => out.push(Finding::new(
                    "lock-source",
                    &lock,
                    "missing; a v3 package keeps its own lock file",
                )),
                Some(text) => {
                    if let Some(known) = &known {
                        out.extend(locks::lock_errors(&lock, &text, known));
                    }
                    read.push((lock, text));
                }
            }
        }
        if let Some(known) = &known {
            out.extend(locks::lagging(&read, known));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    const REG: &str = "registry+https://github.com/rust-lang/crates.io-index";

    fn lock(packages: &[(&str, &str)]) -> String {
        let mut text = String::from("version = 4\n");
        for (name, version) in packages {
            text += &format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"{REG}\"\n"
            );
        }
        text
    }

    fn unit(name: &str, provides: &str, consumes: &str) -> Vec<(String, String)> {
        let f = |file: &str, text: String| (format!("units/{name}/{file}"), text);
        vec![
            f(
                "unit.toml",
                format!(
                    "name = \"{name}\"\njob = \"x\"\nplatforms = [\"linux-x86_64\"]\n\
                     provides = [{provides}]\nconsumes = [{consumes}]\n"
                ),
            ),
            f(
                "recipe.toml",
                format!(
                    "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"fmt\"\nrun = \"cargo fmt\"\n"
                ),
            ),
            f(
                "tests.toml",
                format!(
                    "repo = \"r\"\nunit = \"{name}\"\n[[step]]\nname = \"unit\"\nrun = \"tests/unit\"\n"
                ),
            ),
            f("Cargo.toml", "[package]\n".into()),
            f("Cargo.lock", lock(&[("serde", "1.0.200")])),
        ]
    }

    fn tree() -> Mem {
        let mut files = vec![
            ("Cargo.lock".to_owned(), lock(&[("serde", "1.0.200")])),
            (
                "contracts/tree/evt.tree.changed.v1.schema.json".into(),
                "{}".into(),
            ),
            ("contracts/common/health.v1.schema.json".into(), "{}".into()),
        ];
        files.extend(unit("tree", "\"evt.tree.changed.v1\"", ""));
        files.extend(unit("cap", "", "\"evt.tree.changed.v1\", \"health.v1\""));
        Mem::new(files)
    }

    fn judged(tree: Mem) -> Vec<(&'static str, String)> {
        let input = Input {
            head: Box::new(tree),
            base: None,
            git: None,
        };
        check(&input)
            .unwrap()
            .findings()
            .iter()
            .map(|f| (f.rule, f.file.clone()))
            .collect()
    }

    fn with(path: &str, text: Option<&str>) -> Mem {
        let mut mem = tree();
        match text {
            Some(text) => mem.0.insert(path.into(), text.into()),
            None => mem.0.remove(path),
        };
        mem
    }

    #[test]
    fn a_clean_tree_passes_and_shared_shapes_need_no_provider() {
        assert_eq!(judged(tree()), []);
    }

    #[test]
    fn each_unit_has_a_unit_toml_of_its_own_name_and_form() {
        let at = "units/tree/unit.toml";
        let rule = ("unit-toml", at.to_owned());
        let toml_only = |mem: Mem| {
            judged(mem)
                .into_iter()
                .filter(|(rule, _)| *rule == "unit-toml")
                .collect::<Vec<_>>()
        };
        assert_eq!(toml_only(with(at, None)), std::slice::from_ref(&rule));
        for bad in [
            "name = \"trees\"\njob = \"x\"\nplatforms = []\n",
            "name = \"tree\"\nplatforms = []\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = [\"linux\"]\n",
            "name = \"tree\"\njob = \"x\"\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\nprovides = [\"Bad.v1\"]\n",
            "name = \"tree\"\njob = \"x\"\nplatforms = []\ncommands = [\"A\"]\n",
            "name = [",
        ] {
            let found: Vec<_> = judged(with(at, Some(bad)))
                .into_iter()
                .filter(|(rule, _)| *rule == "unit-toml")
                .collect();
            assert_eq!(found, std::slice::from_ref(&rule), "{bad}");
        }
        let ok = "name = \"tree\"\njob = \"x\"\nplatforms = []\nprovides = [\"evt.tree.changed.v1\"]\nmore = 1\n";
        assert_eq!(judged(with(at, Some(ok))), []);
    }

    #[test]
    fn a_named_contract_must_exist_and_a_consumed_one_have_a_provider() {
        let cap = "units/cap/unit.toml";
        let with_cap = |consumes: &str| {
            with(
                cap,
                Some(&format!(
                    "name = \"cap\"\njob = \"x\"\nplatforms = []\nconsumes = [{consumes}]\n"
                )),
            )
        };
        assert_eq!(
            judged(with_cap("\"evt.nothing.v1\"")),
            [("unknown-contract", cap.to_owned())]
        );
        let mut orphan = with_cap("\"evt.tree.changed.v1\"");
        orphan.0.insert(
            "units/tree/unit.toml".into(),
            "name = \"tree\"\njob = \"x\"\nplatforms = []\n".into(),
        );
        assert_eq!(judged(orphan), [("unprovided", cap.to_owned())]);
    }

    #[test]
    fn each_unit_has_a_recipe_and_a_tests_file_of_the_right_form() {
        for (file, rule) in [("recipe.toml", "recipe"), ("tests.toml", "tests")] {
            let at = format!("units/tree/{file}");
            let found = (rule, at.clone());
            assert_eq!(judged(with(&at, None)), std::slice::from_ref(&found));
            for bad in [
                "repo = \"r\"\n",
                "repo = \"r\"\n[[step]]\nname = \"a\"\n",
                "repo = \"r\"\nunit = \"cap\"\n[[step]]\nname = \"a\"\nrun = \"x\"\n",
                "not toml [",
            ] {
                assert_eq!(
                    judged(with(&at, Some(bad))),
                    std::slice::from_ref(&found),
                    "{bad}"
                );
            }
        }
        // A tests file names nothing that a build reads.
        let tests = "repo = \"r\"\ninert = []\n[[step]]\nname = \"a\"\nrun = \"x\"\n";
        assert_eq!(
            judged(with("units/tree/tests.toml", Some(tests))),
            [("tests", "units/tree/tests.toml".to_owned())]
        );
    }

    /// A recipe that does not lint the tests behind the feature `integration` is refused.
    #[test]
    fn a_recipe_lints_the_integration_tests_of_its_unit() {
        const PLAIN: &str = "cargo clippy --all-targets --locked -- -D warnings";
        const FULL: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";
        let judge = |manifest: &str, step: &str| {
            let recipe = format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\n{step}\n");
            let mut tree = with("units/tree/recipe.toml", Some(&recipe));
            tree.0
                .insert("units/tree/Cargo.toml".into(), manifest.into());
            judged(tree)
        };
        let tier = "[package]\n[features]\nintegration = []\n";
        for step in [
            format!("run = \"{FULL}\""),
            format!("run = \"{PLAIN} && {FULL}\""),
            format!("run = \"\"\"\nset -e\n{PLAIN}\n{FULL}\n\"\"\""),
            format!("run = \"{FULL}\"\non = [\"pull-request\"]"),
            format!("run = {{ linux = \"{FULL}\", default = \"{FULL}\" }}"),
            format!("run = {{ linux = \"{FULL}\", default = \"{PLAIN}\" }}"),
            format!("run = \"{FULL} && {PLAIN}\""),
            format!("run = \"\"\"\n# Both forms.\n{PLAIN}\n{FULL}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{FULL}\n{PLAIN}\n\"\"\""),
        ] {
            assert_eq!(judge(tier, &step), [], "{step}");
        }
        let found = [("recipe", "units/tree/recipe.toml".to_owned())];
        for step in [
            format!("run = \"{PLAIN}\""),
            format!("run = \"{FULL} || true\""),
            format!("run = \"echo {FULL}\""),
            format!("run = \"{FULL}\"\non = [\"nightly\"]"),
            format!("run = {{ linux = \"{PLAIN}\", default = \"{FULL}\" }}"),
            format!("run = {{ macos = \"{FULL}\" }}"),
            // The script passes where the lint fails, or never runs it.
            format!("run = \"{FULL}; true\""),
            format!("run = \"{FULL} &\""),
            format!("run = \"{FULL} | cat\""),
            format!("run = \"! {FULL}\""),
            format!("run = \"{PLAIN} # && {FULL}\""),
            format!("run = \"true || {PLAIN} && {FULL}\""),
            format!("run = \"\"\"\n{FULL}\n{PLAIN}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{FULL} && {PLAIN}\n{PLAIN}\n\"\"\""),
            format!("run = \"\"\"\nset -e\n{PLAIN} && {FULL}\ncargo --version\n\"\"\""),
            format!("run = \"\"\"\nexit 0\n{FULL}\n\"\"\""),
            // No blank for the shell: `set` is not the command, and `-e` is not set.
            format!("run = \"\\u00A0set -e\\n{FULL}\\ncargo --version\""),
            format!("run = \"set -e\\r\\n{FULL}\\ncargo --version\""),
            // A variable can turn the lint off, from the step or from the recipe.
            format!("run = \"{FULL}\"\nenv = {{ RUSTFLAGS = \"--cap-lints=allow\" }}"),
            format!("run = \"{FULL}\"\n[env]\nRUSTFLAGS = \"--cap-lints=allow\""),
            format!("run = \"\"\"\nif false; then\n{FULL}\nfi\n\"\"\""),
            // Not the lint: the lock may move, or another package is read.
            "run = \"cargo clippy --all-targets --all-features -- -D warnings\"".into(),
            format!("run = \"{FULL}\"\ncwd = \"fuzz\""),
            // A step that `left_out` can name.
            format!("run = \"{FULL}\"\ntarget = \"x86_64-unknown-linux-gnu\""),
        ] {
            assert_eq!(judge(tier, &step), found, "{step}");
        }
        // A unit without that tier has nothing more to lint.
        assert_eq!(judge("[package]\n", &format!("run = \"{PLAIN}\"")), []);
    }

    /// The lint runs on each platform that the unit has, in one step or in several.
    #[test]
    fn a_recipe_lints_the_integration_tests_on_each_platform_of_its_unit() {
        const PLAIN: &str = "cargo clippy --all-targets --locked -- -D warnings";
        const FULL: &str = "cargo clippy --all-targets --all-features --locked -- -D warnings";
        // The messages of the findings, where each step after the first has the lint.
        let judge = |platforms: &str, steps: &[&str]| {
            let mut recipe =
                format!("repo = \"r\"\n[[step]]\nname = \"clippy\"\nrun = \"{PLAIN}\"\n");
            for (n, only) in steps.iter().enumerate() {
                recipe += &format!("[[step]]\nname = \"full-{n}\"\nrun = \"{FULL}\"\n{only}\n");
            }
            let mut tree = with("units/tree/recipe.toml", Some(&recipe));
            tree.0.insert(
                "units/tree/Cargo.toml".into(),
                "[package]\n[features]\nintegration = []\n".into(),
            );
            tree.0.insert(
                "units/tree/unit.toml".into(),
                format!(
                    "name = \"tree\"\njob = \"x\"\nplatforms = [{platforms}]\n\
                     provides = [\"evt.tree.changed.v1\"]\n"
                ),
            );
            let input = Input {
                head: Box::new(tree),
                base: None,
                git: None,
            };
            let report = check(&input).unwrap();
            let messages = report.findings().iter().map(|f| f.message.clone());
            messages.collect::<Vec<String>>()
        };
        let linux = "\"linux-x86_64\", \"linux-arm64\"";
        let all = "\"linux-x86_64\", \"linux-arm64\", \"macos-arm64\"";
        let clean = |platforms: &str, steps: &[&str]| {
            let found = judge(platforms, steps);
            assert!(found.is_empty(), "{steps:?}: {found:?}");
        };
        clean(all, &[""]);
        clean(linux, &["platforms = [\"linux\"]"]);
        clean(linux, &["arch = [\"x86_64\"]", "arch = [\"aarch64\"]"]);
        clean(all, &["platforms = [\"linux\"]", "platforms = [\"macos\"]"]);
        for (platforms, only, without) in [
            (
                linux,
                "platforms = [\"windows\"]",
                " on linux-x86_64, linux-arm64: ",
            ),
            (linux, "arch = [\"x86_64\"]", " on linux-arm64: "),
            (all, "platforms = [\"linux\"]", " on macos-arm64: "),
        ] {
            let found = judge(platforms, &[only]);
            assert_eq!(found.len(), 1, "{only}: {found:?}");
            assert!(found[0].contains(without), "{only}: {found:?}");
        }
        // With no platform, no build lints anything.
        let found = judge("", &[""]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("`platforms` is empty"), "{found:?}");
    }

    #[test]
    fn a_lock_takes_the_root_locks_packages_and_does_not_lag() {
        let at = "units/tree/Cargo.lock";
        let found = ("lock-source", at.to_owned());
        assert_eq!(
            judged(with(at, Some(&lock(&[("serde", "1.0.201")])))),
            std::slice::from_ref(&found)
        );
        assert_eq!(judged(with(at, None)), [found]);
        let mut lag = with(at, Some(&lock(&[("serde", "1.0.199")])));
        lag.0.insert(
            "Cargo.lock".into(),
            lock(&[("serde", "1.0.199"), ("serde", "1.0.200")]),
        );
        assert_eq!(judged(lag), [("lock-lag", at.to_owned())]);
        // The kit's lock is read where there is a kit.
        let mut kit = tree();
        kit.0.insert("kit/Cargo.toml".into(), "[package]\n".into());
        assert_eq!(
            judged(kit.clone()),
            [("lock-source", "kit/Cargo.lock".to_owned())]
        );
        kit.0
            .insert("kit/Cargo.lock".into(), lock(&[("serde", "1.0.200")]));
        assert_eq!(judged(kit), []);
        // With no root lock, no lock can be judged.
        assert_eq!(
            judged(with("Cargo.lock", None)),
            [("lock-source", "Cargo.lock".to_owned())]
        );
    }
}
