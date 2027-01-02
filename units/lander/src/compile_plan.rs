//! Whether the landed build recipe of a target can compile a gate. The kit's
//! `compile_command` classifies and selects the steps (contracts/README.md, "Compile group
//! gates"). Here it only says whether a landing rule can work. Nothing is built by it.
use crate::{
    git::GitWorkspace,
    plan::{self, CONTRACTS, KIT, REPOSITORY},
    redact::redact,
};
use anyhow::Result;
use hgl_ai_kit::{
    compile_command::{self, Kind, Script, Selected},
    kept_gate::trigger_skip,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The one script of the kit's list that is read here.
const PACK: &str = "pack.sh";

/// Targets read in one Git batch. Each file is at most 1 MiB and a batch 8 MiB (git.rs),
/// so seven files fit with their headers without hitting the batch limit.
const GROUP: usize = 7;

/// Why one target cannot be compiled on one platform. `None`: it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Faults {
    /// Ahead of a full gate, whose test programs are kept, with its quick steps.
    pub kept: Option<Fault>,
    /// As the whole proof of a group.
    pub group: Option<Fault>,
}

impl Faults {
    /// Each use without a known fault is unknown.
    pub fn unread(mut self, why: &str) -> Self {
        for fault in [&mut self.kept, &mut self.group] {
            fault.get_or_insert_with(|| Fault::Unread(why.into()));
        }
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Steps were selected, and none makes test programs.
    NoSuites,
    Invalid(String),
    /// It is not known.
    Unread(String),
}

/// The first of these faults, but one that is known before one that is not.
fn first(faults: impl IntoIterator<Item = Option<Fault>>) -> Option<Fault> {
    let faults = faults.into_iter().flatten();
    faults.min_by_key(|fault| matches!(fault, Fault::Unread(_)))
}

/// By target and platform. The platform is empty where the target's are not known.
pub(crate) type Plans = BTreeMap<(String, String), Faults>;

/// A file on `main`. `None`: there is none. An error says why it cannot be read.
type Text = Result<Option<String>, String>;

/// One target on one platform.
#[derive(Clone, Copy)]
struct Target<'a> {
    repo: &'a str,
    unit: &'a str,
    platform: &'a str,
    /// The builder makes the built-in checks itself (`[lander].judge_repository`).
    judge: bool,
    /// The recipe is a reviewed plan under `units/builder/plans/<repo>/<unit>/`.
    reviewed: bool,
}

/// A step that runs here for the trigger.
struct Step<'a> {
    name: &'a str,
    command: &'a str,
    cwd: &'a str,
    mark: Option<Kind>,
    cargo: bool,
    needs: Vec<String>,
}

fn list<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value[key].as_array().into_iter().flatten()
}

/// The kind and the name of a need. A bare name is a step.
fn need(text: &str) -> Option<(&str, &str)> {
    let (kind, name) = text.split_once(':').unwrap_or(("step", text));
    let known = ["sdk", "tool", "step", "source", "git", "resource"].contains(&kind);
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.+-".contains(c);
    let fits = |c: char| plain(c) || (kind == "resource" && c == '/');
    (known && !name.is_empty() && name.chars().all(fits)).then_some((kind, name))
}

/// What the builder and forge ask of a whole recipe before selecting from it, whatever the
/// platform of a step: owner, omissions, reviewed-plan filters, known roles, and needs that
/// are declared or stand before it.
fn validate(recipe: &Value, target: Target<'_>) -> Result<(), String> {
    if recipe["repo"].as_str() != Some(target.repo) {
        return Err("the recipe names another repository".into());
    }
    if recipe["unit"].as_str() != Some(target.unit) {
        return Err("the recipe names another unit".into());
    }
    if recipe
        .get("left_out")
        .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
    {
        return Err("the recipe has an unproved omission".into());
    }
    if target.unit != REPOSITORY && recipe.get("release").is_some() {
        return Err("the recipe has an unexpected release rule".into());
    }
    let declared = |key: &str, name: &str| list(recipe, key).any(|row| row["name"] == name);
    let mut seen = BTreeSet::new();
    for step in recipe["step"].as_array().ok_or("the recipe has no steps")? {
        let name = step["name"].as_str().ok_or("a step has no name")?;
        if target.reviewed && (step.get("on").is_some() || step.get("paths").is_some()) {
            return Err(format!(
                "reviewed plan step {name} filters by trigger or path"
            ));
        }
        let mark = step.get("compile");
        if mark.is_some_and(|mark| mark.as_str().and_then(Kind::parse).is_none()) {
            return Err(format!("step {name} has an unknown compile role"));
        }
        if step.get("needs").is_some_and(|needs| !needs.is_array()) {
            return Err(format!("step {name} has unreadable needs"));
        }
        let mut resources = BTreeSet::new();
        for text in list(step, "needs") {
            let (kind, of) = text
                .as_str()
                .and_then(need)
                .ok_or_else(|| format!("step {name} has an invalid need {text}"))?;
            let why = match kind {
                "step" if !seen.contains(of) => "which is not before it",
                "source" | "git" if !declared(kind, of) => "which is not declared",
                "resource" => {
                    let (of, mode) = of.split_once('/').unwrap_or((of, "plain"));
                    let known = |row: &Value| row["name"] == of && row["mode"] == mode;
                    if list(recipe, "resource").any(known) && resources.insert(of) {
                        continue;
                    }
                    "which is not declared or repeated"
                }
                _ => continue,
            };
            return Err(format!("step {name} needs {kind} {of}, {why}"));
        }
        if !seen.insert(name) {
            return Err(format!("two steps have the name {name}"));
        }
    }
    Ok(())
}

/// The steps of a recipe that run here for the trigger, in its order.
fn running<'a>(
    recipe: &'a Value,
    target: Target<'_>,
    trigger: &str,
) -> Result<Vec<Step<'a>>, String> {
    let (os, cpu) = plan::host(target.platform).map_err(|e| e.to_string())?;
    if list(recipe, "resource").any(|row| list(row, "platforms").any(|name| name == os)) {
        return Err("a resource command is not reviewed".into());
    }
    let mut steps = Vec::new();
    for value in list(recipe, "step") {
        let name = value["name"].as_str().unwrap_or_default();
        let Some(command) = plan::command(value, os, cpu) else {
            continue;
        };
        if target.judge && name.starts_with("checks-") {
            return Err(format!("step {name} uses a reserved check name"));
        }
        let on = value.get("on").cloned().map(serde_json::from_value);
        let on: Option<Vec<String>> = on
            .transpose()
            .map_err(|_| format!("step {name} has unreadable triggers"))?;
        if trigger_skip(on.as_deref(), trigger).is_some() {
            continue;
        }
        let needs = list(value, "needs").filter_map(Value::as_str);
        steps.push(Step {
            name,
            command,
            cwd: value["cwd"].as_str().unwrap_or("."),
            mark: value["compile"].as_str().and_then(Kind::parse),
            cargo: value["parser"] == "cargo",
            needs: needs.map(String::from).collect(),
        });
    }
    Ok(steps)
}

/// The steps of a compilation by the kit. `quick`: also the quick steps of a kept
/// compilation, with all they need.
fn select(steps: &[Step<'_>], quick: bool, unit: &str) -> Result<Vec<Selected>, Fault> {
    let given = steps.iter().map(|step| compile_command::Step {
        unit,
        name: step.name,
        run: step.command,
        cwd: step.cwd,
        mark: step.mark,
        cargo_parser: step.cargo,
        needs: &step.needs,
    });
    let mut given: Vec<_> = given.collect();
    // The train asks for each of these beside the programs (`RecipePlan::read`). The kit
    // selects what a producer needs, so one more that needs them all brings them in.
    let asked = steps.iter().map(|step| step.name);
    let asked = asked.filter(|name| !matches!(*name, "compile" | "pack"));
    let asked: Vec<_> = asked.map(|name| format!("step:{name}")).collect();
    if quick {
        given.push(compile_command::Step {
            unit,
            name: "",
            run: "cargo build",
            cwd: ".",
            mark: None,
            cargo_parser: false,
            needs: &asked,
        });
    }
    let mut selected =
        compile_command::select(&given).map_err(|why| Fault::Invalid(why.to_string()))?;
    selected.retain(|one| one.index < steps.len());
    Ok(selected)
}

/// The `pack.sh` step that a selection needs, if any.
fn need_script(
    steps: &[Step<'_>],
    selected: &[Selected],
) -> Result<Option<(String, Script)>, Fault> {
    let mut scripts = selected
        .iter()
        .filter_map(|one| Some((&steps[one.index], one.command.script.as_ref()?)));
    let Some((step, script)) = scripts.next() else {
        return Ok(None);
    };
    if scripts.next().is_some() {
        return Err(Fault::Invalid("two steps run a reviewed script".into()));
    }
    if script.path() != PACK {
        let why = format!("{} is not read by this lander", script.path());
        return Err(Fault::Unread(why));
    }
    Ok(Some((step.name.to_owned(), script.clone())))
}

/// What is wrong with the `pack.sh` bytes for one selected step.
fn verify_pack(step: &str, script: &Script, pack: &Text) -> Result<(), Fault> {
    let text = match pack {
        Ok(Some(text)) => text,
        Ok(None) => return Err(Fault::Invalid("pack.sh is missing".into())),
        Err(why) => return Err(Fault::Unread(format!("pack.sh: {why}"))),
    };
    script
        .check(text.as_bytes())
        .map_err(|why| Fault::Invalid(why.to_string()))?;
    check_archive(step, text).map_err(|why| Fault::Invalid(why.into()))
}

/// The release takes the archive of a `pack.sh` from the directory of the step `compile`.
fn check_archive(step: &str, pack: &str) -> Result<(), &'static str> {
    if pack.contains("-tests.tar") && step != "compile" {
        return Err("the step of an archiving pack.sh is not named compile");
    }
    Ok(())
}

/// A plan before reading `pack.sh`, which is fetched only where a selection runs it.
#[derive(Default)]
struct Draft {
    faults: Faults,
    kept_packs: Vec<(String, Script)>,
    group_packs: Vec<(String, Script)>,
    release_unread: Option<&'static str>,
}

impl Draft {
    fn needs_pack(&self) -> bool {
        !self.kept_packs.is_empty() || !self.group_packs.is_empty()
    }

    fn finish(mut self, pack: Option<&Text>) -> Faults {
        if let Some(pack) = pack {
            let check = |packs: &[(String, Script)]| {
                first(
                    packs
                        .iter()
                        .map(|(step, script)| verify_pack(step, script, pack).err()),
                )
            };
            self.faults.kept = first([check(&self.kept_packs), self.faults.kept]);
            self.faults.group = first([check(&self.group_packs), self.faults.group]);
        }
        match self.release_unread {
            Some(why) => self.faults.unread(why),
            None => self.faults,
        }
    }
}

fn draft(recipe: &Text, release: Result<bool, &'static str>, target: Target<'_>) -> Draft {
    let both = |why: &str| Draft {
        faults: Faults {
            kept: Some(Fault::Invalid(why.into())),
            group: Some(Fault::Invalid(why.into())),
        },
        ..Draft::default()
    };
    let recipe = match recipe {
        Ok(Some(recipe)) => recipe,
        Ok(None) => return both("recipe.toml is missing"),
        Err(why) => {
            return Draft {
                faults: Faults::default().unread(&format!("recipe.toml: {why}")),
                ..Draft::default()
            };
        }
    };
    let Ok(recipe) = toml::from_str::<Value>(recipe) else {
        return both("recipe.toml cannot be read");
    };
    if let Err(why) = validate(&recipe, target) {
        return both(&why);
    }
    let triggers: &[&str] = match release {
        Ok(true) => &["pull-request", "nightly"],
        _ => &["pull-request"],
    };
    let mut out = Draft {
        release_unread: release.err(),
        ..Draft::default()
    };
    for trigger in triggers {
        let steps = match running(&recipe, target, trigger) {
            Ok(steps) => steps,
            Err(why) => return both(&why),
        };
        // The builder takes an unmarked command's programs from Cargo's messages alone.
        let programs = |one: &Selected| {
            let step = &steps[one.index];
            one.command.kind == Kind::Suites && (step.mark.is_some() || step.cargo)
        };
        let kept = match select(&steps, true, target.unit) {
            Err(why) => Some(why),
            Ok(selected) => {
                let script = match need_script(&steps, &selected) {
                    Ok(pack) => {
                        out.kept_packs.extend(pack);
                        None
                    }
                    Err(why) => Some(why),
                };
                let suites = selected.iter().any(programs);
                first([script, (!suites).then_some(Fault::NoSuites)])
            }
        };
        let group = match select(&steps, false, target.unit) {
            Err(why) => Some(why),
            Ok(selected) => match need_script(&steps, &selected) {
                Ok(pack) => {
                    out.group_packs.extend(pack);
                    None
                }
                Err(why) => Some(why),
            },
        };
        out.faults.kept = first([out.faults.kept, kept]);
        out.faults.group = first([out.faults.group, group]);
    }
    out
}

/// Where the builder takes a target's `pack.sh` from, also where its recipe is a reviewed
/// one. The kit's package is that of the contracts.
#[cfg(test)]
fn pack_path(unit: &str) -> String {
    pack_path_in("demo", unit, plan::OwnDir::Unit)
}

fn pack_path_in(repo: &str, unit: &str, own: plan::OwnDir) -> String {
    match unit {
        REPOSITORY => PACK.into(),
        KIT | CONTRACTS => format!("{KIT}/{PACK}"),
        unit => match own {
            plan::OwnDir::Lib => format!("libs/{unit}/{PACK}"),
            plan::OwnDir::Unit => format!("units/{unit}/{PACK}"),
            plan::OwnDir::Reviewed => format!("units/builder/plans/{repo}/{unit}/{PACK}"),
        },
    }
}

fn plan_target(
    repo: &str,
    unit: &str,
    platforms: &[String],
    recipe: &Text,
    release: Result<bool, &'static str>,
    judge: bool,
    reviewed: bool,
) -> Vec<(String, Draft)> {
    platforms
        .iter()
        .map(|platform| {
            let target = Target {
                repo,
                unit,
                platform,
                judge,
                reviewed,
            };
            (platform.clone(), draft(recipe, release, target))
        })
        .collect()
}

async fn read_one(ws: &GitWorkspace, name: &String) -> Text {
    let text = ws.texts(std::slice::from_ref(name)).await;
    text.map(|mut text| text.pop().flatten())
        .map_err(|e| redact(&format!("{e:#}")))
}

async fn release_plan(ws: &GitWorkspace, main: &str, unit: &str) -> Result<bool, &'static str> {
    if unit != REPOSITORY {
        return Ok(false);
    }
    let name = format!("{main}:tests.toml");
    match read_one(ws, &name).await {
        Ok(text) => has_release(text.as_deref()),
        Err(_) => Err("tests.toml cannot be read"),
    }
}

/// What stands in the way of each target on each of its platforms, by the recipes of
/// `main`. An error says that they could not be read, and nothing of what they hold.
/// Targets are read in bounded groups so texts are dropped as each group finishes, and
/// `pack.sh` is read only for targets whose selection runs it.
pub(crate) async fn read(
    ws: &GitWorkspace,
    main: &str,
    repo: &str,
    targets: &[(String, Vec<String>)],
    judge: bool,
) -> Result<Plans> {
    let units = ws.unit_manifests(main, "units/ on main", &[]).await?;
    let libs = ws.lib_manifests(main, "libs/ on main", &[]).await?;
    let mut found = Plans::new();
    for group in targets.chunks(GROUP) {
        let owns: Vec<_> = group
            .iter()
            .map(|(unit, _)| {
                plan::own_dir(
                    unit,
                    units.contains_key(unit),
                    libs.contains_key(unit),
                    judge,
                )
            })
            .collect();
        let names: Vec<_> = group
            .iter()
            .zip(&owns)
            .map(|((unit, _), &own)| {
                let dir = plan::recipe_dir_in(repo, unit, own);
                format!("{main}:{dir}recipe.toml")
            })
            .collect();
        let mut pending = Vec::with_capacity(group.len());
        match ws.texts(&names).await {
            Ok(recipes) => {
                for (((unit, platforms), &own), recipe) in group.iter().zip(&owns).zip(recipes) {
                    let release = release_plan(ws, main, unit).await;
                    let reviewed = unit != REPOSITORY && own == plan::OwnDir::Reviewed;
                    let drafts =
                        plan_target(repo, unit, platforms, &Ok(recipe), release, judge, reviewed);
                    pending.push((unit, own, drafts));
                }
            }
            Err(_) => {
                for (((unit, platforms), &own), name) in group.iter().zip(&owns).zip(&names) {
                    let recipe = read_one(ws, name).await;
                    let release = release_plan(ws, main, unit).await;
                    let reviewed = unit != REPOSITORY && own == plan::OwnDir::Reviewed;
                    let drafts =
                        plan_target(repo, unit, platforms, &recipe, release, judge, reviewed);
                    pending.push((unit, own, drafts));
                }
            }
        }
        let mut need_pack = Vec::new();
        for (unit, own, drafts) in pending {
            if drafts.iter().any(|(_, draft)| draft.needs_pack()) {
                let path = pack_path_in(repo, unit, own);
                need_pack.push((unit, format!("{main}:{path}"), drafts));
            } else {
                for (platform, draft) in drafts {
                    found.insert((unit.clone(), platform), draft.finish(None));
                }
            }
        }
        if need_pack.is_empty() {
            continue;
        }
        let pack_names: Vec<_> = need_pack.iter().map(|(_, name, _)| name.clone()).collect();
        match ws.texts(&pack_names).await {
            Ok(packs) => {
                for ((unit, _, drafts), pack) in need_pack.into_iter().zip(packs) {
                    let pack = Ok(pack);
                    for (platform, draft) in drafts {
                        found.insert((unit.clone(), platform), draft.finish(Some(&pack)));
                    }
                }
            }
            Err(_) => {
                for (unit, name, drafts) in need_pack {
                    let pack = read_one(ws, &name).await;
                    for (platform, draft) in drafts {
                        found.insert((unit.clone(), platform), draft.finish(Some(&pack)));
                    }
                }
            }
        }
    }
    Ok(found)
}

/// Whether the root `tests.toml` plans release cuts.
fn has_release(tests: Option<&str>) -> Result<bool, &'static str> {
    let Some(tests) = tests else {
        return Ok(false);
    };
    let tests: Value = toml::from_str(tests).map_err(|_| "tests.toml cannot be read")?;
    Ok(tests.get("release").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINUX: &str = "linux-x86_64";
    const DEMO: &str = "demo";

    fn target(unit: &str) -> Target<'_> {
        Target {
            repo: DEMO,
            unit,
            platform: LINUX,
            judge: false,
            reviewed: false,
        }
    }

    fn owned(unit: &str, body: &str) -> String {
        format!("repo='{DEMO}'\nunit='{unit}'\n{body}")
    }

    fn text(text: &str) -> Text {
        Ok(Some(text.into()))
    }

    fn faults(
        recipe: &Text,
        pack: &Text,
        release: Result<bool, &'static str>,
        target: Target<'_>,
    ) -> Faults {
        let plan = draft(recipe, release, target);
        let pack = plan.needs_pack().then_some(pack);
        plan.finish(pack)
    }

    fn with(recipe: &str, pack: &Text, unit: &str) -> Faults {
        faults(&text(&owned(unit, recipe)), pack, Ok(false), target(unit))
    }

    fn of(recipe: &str) -> Faults {
        with(recipe, &Ok(None), REPOSITORY)
    }

    fn invalid(why: &str) -> Option<Fault> {
        Some(Fault::Invalid(why.into()))
    }

    #[test]
    fn only_a_kept_compile_needs_test_programs() {
        let build = "[[step]]\nname='generate'\nrun='sh generate.sh'\ncompile='build'\n\
                     [[step]]\nname='build'\nrun='sh build.sh'\ncompile='build'\nneeds=['generate']\n";
        let found = of(build);
        assert_eq!(found.kept, Some(Fault::NoSuites));
        assert_eq!(found.group, None);
        let suites = build.replacen("compile='build'\nneeds", "compile='suites'\nneeds", 1);
        assert_eq!(of(&suites), Faults::default());
        let plain = "[[step]]\nname='x'\nrun='cargo test --no-run --message-format=json'\n";
        assert_eq!(of(plain).kept, Some(Fault::NoSuites));
        assert_eq!(of(&format!("{plain}parser='cargo'\n")), Faults::default());
    }

    #[test]
    fn a_recipe_that_the_builder_refuses_serves_neither() {
        let good = "[[step]]\nname='build'\nrun='cargo build'\n";
        for (recipe, why) in [
            ("[", "recipe.toml cannot be read"),
            (
                "repo='demo'\nunit='repository'\n",
                "the recipe has no steps",
            ),
            (
                &format!("repo='other'\nunit='repository'\n{good}"),
                "the recipe names another repository",
            ),
            (
                &format!("unit='repository'\n{good}"),
                "the recipe names another repository",
            ),
            (
                &format!("repo='demo'\nunit='other'\n{good}"),
                "the recipe names another unit",
            ),
            (
                &format!("repo='demo'\n{good}"),
                "the recipe names another unit",
            ),
            (
                &owned(
                    REPOSITORY,
                    &format!("[[left_out]]\nwhat='package'\npackage='a'\n{good}"),
                ),
                "the recipe has an unproved omission",
            ),
        ] {
            let found = faults(&text(recipe), &Ok(None), Ok(false), target(REPOSITORY));
            assert_eq!(found.kept, invalid(why), "{recipe}");
            assert_eq!(found.group, invalid(why), "{recipe}");
        }
        // Non-repository recipes cannot declare a release rule.
        let bad_release = with(
            &format!("[release]\npaths=['a']\nsteps=['build']\n{good}"),
            &Ok(None),
            "demo",
        );
        let why = invalid("the recipe has an unexpected release rule");
        assert_eq!((bad_release.kept, bad_release.group), (why.clone(), why));
        // Reviewed plans cannot filter steps by `on` or `paths`.
        for filter in ["on=['pull-request']\n", "paths=['src/**']\n"] {
            let recipe = owned("web", &format!("{good}{filter}"));
            let reviewed = Target {
                reviewed: true,
                ..target("web")
            };
            let found = faults(&text(&recipe), &Ok(None), Ok(false), reviewed);
            let why = invalid("reviewed plan step build filters by trigger or path");
            assert_eq!((found.kept, found.group), (why.clone(), why), "{filter}");
        }
        for (recipe, why) in [
            (
                "[[step]]\nname='build'\nrun='sh build.sh'\n",
                "unknown compile step build: recipe step lacks compile",
            ),
            (
                "[[step]]\nname='suite'\nrun='cargo test'\nparser='cargo'\n",
                "compile step suite runs tests",
            ),
            (
                &format!("{good}needs=['step:make']\n"),
                "step build needs step make, which is not before it",
            ),
            (
                &format!("[[step]]\nname='make'\nrun='sh make.sh'\n{good}needs=['make']\n"),
                "unknown compile step make: recipe step lacks compile",
            ),
            (
                &format!(
                    "[[step]]\nname='make'\nrun='make'\nplatforms=['macos']\n{good}needs=['make']\n"
                ),
                "compile step build needs make, which is no earlier step of this gate",
            ),
            (
                &format!("{good}needs=['build']\n"),
                "step build needs step build, which is not before it",
            ),
            (
                &format!("{good}needs=['source:zlib']\n"),
                "step build needs source zlib, which is not declared",
            ),
            (
                &format!("{good}needs=['git:kit']\n[[source]]\nname='kit'\n"),
                "step build needs git kit, which is not declared",
            ),
            (
                &format!("{good}needs=['resource:sdk/fast']\n"),
                "step build needs resource sdk/fast, which is not declared or repeated",
            ),
            (
                &format!("{good}needs=['lib:zlib']\n"),
                "step build has an invalid need \"lib:zlib\"",
            ),
            (&format!("{good}{good}"), "two steps have the name build"),
            (
                &format!("{good}compile='later'\n"),
                "step build has an unknown compile role",
            ),
            (
                &format!("{good}[[resource]]\nplatforms=['linux']\n"),
                "a resource command is not reviewed",
            ),
        ] {
            let found = of(recipe);
            assert_eq!(found.kept, invalid(why), "{recipe}");
            assert_eq!(found.group, invalid(why), "{recipe}");
        }
        let none = of("[[step]]\nname='fmt'\nrun='cargo fmt --check'\n");
        assert_eq!(none.group, invalid("no compile producer"));
        assert_eq!(none.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn steps_of_other_platforms_and_triggers_do_not_count() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        for (more, runs) in [
            ("on=['pull-request']\n", true),
            ("on=['train']\n", true),
            ("on=['main']\n", false),
            ("platforms=['macos']\n", false),
            ("arch=['aarch64']\n", false),
        ] {
            let found = of(&format!("{suites}{more}"));
            assert_eq!(found == Faults::default(), runs, "{more}");
        }
        // A release cut goes by the nightly's steps, so those have to do as well.
        let recipe = text(&owned(
            REPOSITORY,
            &format!("{suites}on=['pull-request']\n"),
        ));
        let found = faults(&recipe, &Ok(None), Ok(true), target(REPOSITORY));
        assert_eq!(found.kept, Some(Fault::NoSuites));
    }

    #[test]
    fn a_step_that_runs_tests_serves_neither_whatever_its_role() {
        let tests = "[[step]]\nname='all'\nrun='cargo test'\n";
        let why = invalid("compile step all runs tests");
        for recipe in [
            format!("{tests}compile='build'\n"),
            format!("{tests}compile='suites'\n"),
            format!(
                "{tests}compile='check'\n\
                 [[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\nneeds=['all']\n"
            ),
        ] {
            let found = of(&recipe);
            assert_eq!((&found.kept, &found.group), (&why, &why), "{recipe}");
        }
    }

    #[test]
    fn quick_steps_count_only_where_the_programs_are_kept() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        let lint = format!("{suites}[[step]]\nname='lint'\nrun='sh lint.sh'\n");
        let found = of(&lint);
        assert_eq!(
            found.kept,
            invalid("unknown compile step lint: recipe step lacks compile")
        );
        assert_eq!(found.group, None);
        assert_eq!(of(&format!("{lint}compile='check'\n")), Faults::default());
        assert_eq!(of(&format!("{lint}on=['nightly']\n")), Faults::default());
        let needs = format!(
            "[[step]]\nname='set-up'\nrun='sh a.sh'\non=['nightly']\n\
             {lint}compile='check'\nneeds=['set-up']\n"
        );
        let why = invalid("compile step lint needs set-up, which is no earlier step of this gate");
        assert_eq!(of(&needs).kept, why);
    }

    #[test]
    fn a_marked_guard_is_a_quick_step() {
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        let guard = "[[step]]\nname='layers'\nrun='\"$HGL_AI_CHECKS\" layers --root .'\n";
        let marked = of(&format!("{suites}{guard}compile='check'\n"));
        assert_eq!(marked, Faults::default());
        let why = invalid("unknown compile step layers: recipe step lacks compile");
        assert_eq!(of(&format!("{suites}{guard}")).kept, why);
    }

    #[test]
    fn an_unreadable_release_plan_hides_no_fault_of_the_recipe() {
        assert_eq!(has_release(None), Ok(false));
        assert_eq!(has_release(Some("[release]\n")), Ok(true));
        let recipe = text(&owned(
            REPOSITORY,
            "[[step]]\nname='build'\nrun='cargo build'\n",
        ));
        let found = faults(
            &recipe,
            &Ok(None),
            has_release(Some("[")),
            target(REPOSITORY),
        );
        assert_eq!(found.kept, Some(Fault::NoSuites));
        let why = Fault::Unread("tests.toml cannot be read".into());
        assert_eq!(found.group, Some(why));
    }

    #[test]
    fn a_pack_script_counts_only_as_it_was_reviewed() {
        let recipe = "[[step]]\nname='compile'\nrun='sh pack.sh'\nparser='cargo'\n";
        let of = |recipe: &str, pack: Option<&str>, unit| {
            with(recipe, &Ok(pack.map(String::from)), unit).group
        };
        let script = include_str!("../pack.sh");
        let own = Some(script);
        assert_eq!(of(recipe, own, "lander"), None);
        assert_eq!(of(&format!("{recipe}cwd='.'\n"), own, "lander"), None);
        let why = invalid("compile step compile runs its script outside the unit's directory");
        assert_eq!(of(&format!("{recipe}cwd='sub'\n"), own, "lander"), why);
        let why = invalid("unreviewed compile script pack.sh of lander");
        assert_eq!(of(recipe, Some("cargo test"), "lander"), why);
        let why = invalid("pack.sh is missing");
        assert_eq!(of(recipe, None, "lander"), why);
        // An archive goes where the release looks for it only from this step.
        let archive = "tar -cf \"$out/demo-tests.tar\"";
        assert!(check_archive("compile", archive).is_ok());
        assert!(check_archive("build", archive).is_err());
        assert!(check_archive("build", script).is_ok());
        for (unit, path) in [
            (REPOSITORY, "pack.sh"),
            (KIT, "kit/pack.sh"),
            (CONTRACTS, "kit/pack.sh"),
            ("slack", "units/slack/pack.sh"),
        ] {
            assert_eq!(pack_path(unit), path);
        }
        assert_eq!(
            pack_path_in("demo", "web", plan::OwnDir::Reviewed),
            "units/builder/plans/demo/web/pack.sh"
        );
        assert_eq!(
            pack_path_in("demo", "recipe", plan::OwnDir::Lib),
            "libs/recipe/pack.sh"
        );
    }

    #[test]
    fn the_landed_recipe_of_this_unit_can_compile_ahead() {
        let recipe = include_str!("../recipe.toml");
        let pack = text(include_str!("../pack.sh"));
        let lander = Target {
            repo: "hgl-ai",
            unit: "lander",
            platform: LINUX,
            judge: true,
            reviewed: false,
        };
        assert_eq!(
            faults(&text(recipe), &pack, Ok(false), lander),
            Faults::default()
        );
    }

    #[test]
    fn an_unreadable_file_hides_no_fault_that_does_not_need_it() {
        let unread = |why: &str| Some(Fault::Unread(why.into()));
        let away: Text = Err("too large".into());
        let found = faults(&away, &away, Ok(false), target("demo"));
        let why = unread("recipe.toml: too large");
        assert_eq!((&found.kept, &found.group), (&why, &why));
        // Nothing runs the script here, so `pack.sh` is not even needed.
        let suites = "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n";
        assert!(!draft(&text(&owned("demo", suites)), Ok(false), target("demo")).needs_pack());
        assert_eq!(with(suites, &away, "demo"), Faults::default());
        let pack = "[[step]]\nname='compile'\nrun='sh pack.sh'\n";
        let why = unread("pack.sh: too large");
        let found = with(&format!("{pack}parser='cargo'\n"), &away, "demo");
        assert_eq!((&found.kept, &found.group), (&why, &why));
        let found = with(&format!("{pack}compile='build'\n"), &away, "demo");
        assert_eq!((found.kept, found.group), (Some(Fault::NoSuites), why));
    }

    #[test]
    fn reserved_check_step_names_are_refused_on_the_judge_repository() {
        let mut recipe = owned(
            REPOSITORY,
            "[[step]]\nname='x'\nrun='sh x.sh'\ncompile='suites'\n",
        );
        for name in plan::BUILT_IN_CHECKS {
            recipe += &format!("[[step]]\nname='{name}'\nrun='sh {name}.sh'\ncompile='check'\n");
        }
        // Outside judge_repository, checks-* steps in the recipe are ordinary quick steps
        // (while `checks = true` itself is refused in check_rules).
        assert_eq!(
            faults(&text(&recipe), &Ok(None), Ok(false), target(REPOSITORY)),
            Faults::default()
        );
        // On judge_repository, checks-* step names collide with Builder's generated checks.
        let judged = Target {
            judge: true,
            ..target(REPOSITORY)
        };
        let why = invalid("step checks-change uses a reserved check name");
        let found = faults(&text(&recipe), &Ok(None), Ok(false), judged);
        assert_eq!((found.kept, found.group), (why.clone(), why));
    }
}
