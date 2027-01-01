//! The unit and the platform that a Ready build is for (hgl-ai#2676). The platforms come
//! from the unit's `unit.toml`, read as data: nothing of a recipe runs here. The unit
//! `repository` is a repository without units, or what no unit of it holds (hgl-ai#3535).
//! `kit` and `contracts` are targets beside the units, with a plan at the builder
//! (hgl-ai#2690). The builder works the target out from the change and refuses another.
use crate::{Trees, job::matches};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{io::Read, path::Path};

/// A `unit.toml` is a page of text.
const MAX: u64 = 1 << 16;

/// Reserved: no directory under `units/` has this name, and its build needs no `unit.toml`.
pub(crate) const REPOSITORY: &str = "repository";

/// Reserved too: the directory of this name at the root, which has no `unit.toml`.
const AREAS: [&str; 2] = ["kit", "contracts"];

/// Where the builder's plans for them run, by the decision of hgl-ai#2656.
const AREA_PLATFORMS: [&str; 2] = ["linux-x86_64", "macos-arm64"];

fn is_area(name: &str) -> bool {
    AREAS.contains(&name)
}

fn is_unit(name: &str) -> bool {
    matches(name, r"^[a-z][a-z0-9-]{0,31}$")
}

/// What the worker chose. The platform waits for the head that the round end pushed.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Choice {
    unit: Option<String>,
    os: Option<String>,
}

/// One entry of `platforms`, such as `linux-x86_64`.
#[derive(Clone, Debug, PartialEq)]
pub struct Platform {
    os: String,
    cpu: String,
}

impl Platform {
    /// This host's. The role runs on the host of its binding.
    pub fn local() -> Self {
        Self {
            os: std::env::consts::OS.into(),
            cpu: match std::env::consts::ARCH {
                "aarch64" => "arm64",
                arch => arch,
            }
            .into(),
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        ensure!(
            matches(text, r"^(linux|macos|windows)-(x86_64|arm64)$"),
            "its unit.toml lists an unknown platform"
        );
        let (os, cpu) = text.split_once('-').unwrap();
        Ok(Self {
            os: os.into(),
            cpu: cpu.into(),
        })
    }

    /// The processor as `req.builder.run` names it.
    fn arch(&self) -> &str {
        match self.cpu.as_str() {
            "arm64" => "aarch64",
            cpu => cpu,
        }
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.os, self.cpu)
    }
}

/// The `platforms` of a `unit.toml`.
fn listed(text: &str) -> Result<Vec<String>> {
    #[derive(serde::Deserialize)]
    struct Unit {
        platforms: Vec<String>,
    }
    // The parser's own error quotes the file.
    let unit: Unit = toml::from_str(text)
        .ok()
        .context("its unit.toml lists no platforms")?;
    Ok(unit.platforms)
}

fn select(text: &str, os: Option<&str>, local: &Platform) -> Result<(Platform, Vec<Platform>)> {
    let listed = listed(text)?;
    let listed: Vec<_> = listed.iter().map(String::as_str).collect();
    choose(&listed, os, local)
}

/// The local platform where it is listed, else the first one that is. An OS that was
/// asked for limits both.
fn choose(
    listed: &[&str],
    os: Option<&str>,
    local: &Platform,
) -> Result<(Platform, Vec<Platform>)> {
    let listed = listed
        .iter()
        .map(|p| Platform::parse(p))
        .collect::<Result<Vec<_>>>()?;
    let mut fit = listed
        .iter()
        .filter(|p| os.is_none_or(|os| p.os == os))
        .peekable();
    let Some(first) = fit.peek().copied() else {
        let all: Vec<_> = listed.iter().map(ToString::to_string).collect();
        bail!(
            "it has no {} platform, only: {}",
            os.unwrap_or("build"),
            all.join(", ")
        );
    };
    let default = fit.find(|p| *p == local).unwrap_or(first).clone();
    let mut alternatives = Vec::new();
    if os.is_none() {
        for pair in listed {
            if pair != default && !alternatives.contains(&pair) {
                alternatives.push(pair);
            }
        }
    }
    Ok((default, alternatives))
}

impl Choice {
    pub fn new(unit: Option<String>, os: Option<String>) -> Result<Self> {
        ensure!(
            matches!(os.as_deref(), None | Some("linux" | "macos" | "windows")),
            "--platform is linux, macos or windows"
        );
        Ok(Self { unit, os })
    }

    /// The unit to build, where the repository has `units` or has none.
    fn unit(&self, units: bool) -> Result<&str> {
        match self.unit.as_deref() {
            Some(REPOSITORY) => Ok(REPOSITORY),
            None if !units => Ok(REPOSITORY),
            Some(_) if !units => bail!(
                "this repository has no units, and its one build is `{REPOSITORY}`: leave out --unit"
            ),
            Some(unit) if is_unit(unit) => Ok(unit),
            _ => bail!(
                "name the build unit with --unit: a directory under units/, `kit` or `contracts` for a change of that directory, or `{REPOSITORY}` for a change outside all three"
            ),
        }
    }

    /// The fields of the request, from the unit's `unit.toml`. `repository` has none, and
    /// names a platform only where asked: the builder places it by its recipe. For the kit
    /// and the contracts `read` gives any text where their directory is there.
    fn build(
        &self,
        units: bool,
        read: impl FnOnce(&str) -> Result<Option<String>>,
        local: &Platform,
    ) -> Result<Value> {
        let unit = self.unit(units)?;
        let mut body = json!({"unit":unit});
        if unit == REPOSITORY {
            if let Some(os) = &self.os {
                body["platform"] = json!(os);
            }
            return Ok(body);
        }
        let area = is_area(unit);
        let text = read(unit)?.with_context(|| {
            let missing = if area {
                format!("{unit}/")
            } else {
                format!("units/{unit}/unit.toml")
            };
            format!("no build of {unit}: there is no {missing}")
        })?;
        let os = self.os.as_deref();
        let target = if area {
            choose(&AREA_PLATFORMS, os, local)
        } else {
            select(&text, os, local)
        };
        let (target, alternatives) = target
            .with_context(|| format!("no build of {unit}"))
            .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        body["platform"] = json!(target.os);
        body["arch"] = json!(target.arch());
        if !alternatives.is_empty() {
            body["ready_alternatives"] = Value::Array(
                alternatives
                    .iter()
                    .map(|p| json!({"platform":p.os,"arch":p.arch()}))
                    .collect(),
            );
        }
        Ok(body)
    }

    /// What the checkout would give now, so that the model can correct its choice.
    pub fn check(&self, trees: &Trees) -> Result<Value> {
        let read = |unit: &str| in_checkout(&trees.checkout, unit);
        self.build(
            checkout_has_units(&trees.checkout)?,
            read,
            &Platform::local(),
        )
    }

    /// The build at `head`, whatever the checkout holds by now.
    pub fn at(&self, trees: &Trees, head: &str) -> Result<Value> {
        let units = !units_at(trees, head)?.is_empty();
        self.build(
            units,
            |unit| in_commit(trees, head, unit),
            &Platform::local(),
        )
    }
}

/// The steps that an author names. The same choice makes the request and the platform that it
/// needs (hgl-ai#8134).
#[derive(Clone, Copy, Debug)]
pub struct Named<'a> {
    /// Steps of `recipe.toml`.
    pub steps: &'a [String],
    /// Steps of `tests.toml`.
    pub tests: &'a [String],
}

/// A recipe with the steps of it that an ask is for.
struct Picked<'a> {
    path: String,
    recipe: Steps,
    /// None: each step that the platform has.
    names: Option<&'a [String]>,
    /// The option that names them.
    option: &'static str,
}

impl Picked<'_> {
    fn asked(&self) -> impl Iterator<Item = &Step> {
        let asked = |step: &&Step| self.names.is_none_or(|all| all.contains(&step.name));
        self.recipe.step.iter().filter(asked)
    }

    /// Refuse the named steps that the builder or the tester would not run for their `on`.
    fn check_triggers(&self, unit: &str) -> Result<()> {
        if self.names.is_none() {
            return Ok(());
        }
        let path = &self.path;
        if self.option == "--steps" {
            let off = self.asked().filter(|step| step.off_main());
            let off: Vec<_> = off.map(Step::off_main_told).collect();
            ensure!(
                off.is_empty(),
                "--steps names only steps of {path} without `on` or with `main` in it, so the \
                 builder refuses {}. Nothing was asked for",
                off.join("; ")
            );
            return Ok(());
        }
        // The tester would skip them, and could pass the run on the others (hgl-ai#7437).
        let left_out: Vec<_> = self.asked().filter_map(|s| s.left_out(unit)).collect();
        ensure!(
            left_out.is_empty(),
            "a run of named tests has only steps of {path} without `on` or with `main` in it, so \
             it leaves out {}. Nothing was asked for: name the other tests alone",
            left_out.join("; ")
        );
        Ok(())
    }

    /// The names of the steps that run on `os` and `arch`, once each named one is there.
    fn fit(&self, unit: &str, os: Option<&str>, arch: Option<&str>) -> Result<Vec<&str>> {
        let (path, option) = (&self.path, self.option);
        let here = self.recipe.step.iter().filter(|s| s.runs_on(os, arch));
        let here: Vec<_> = here.collect();
        let on = [os, arch].into_iter().flatten().collect::<Vec<_>>();
        let on = match on.join("/") {
            on if on.is_empty() => on,
            on => format!(" for {on}"),
        };
        let barred = |step: &Step| match option {
            "--steps" => self.recipe.barred(&step.name, os, arch),
            _ => None,
        };
        for name in self.names.into_iter().flatten() {
            let Some(step) = here.iter().find(|step| step.name == *name) else {
                // No name that the next ask would be refused for.
                let known = here.iter().filter(|step| match option {
                    "--steps" => !step.off_main() && barred(step).is_none(),
                    _ => step.left_out(unit).is_none(),
                });
                let known: Vec<_> = known.map(|step| step.name.as_str()).collect();
                ensure!(
                    !known.is_empty(),
                    "{path} has no step {name}{on}, and none there that {option} can name"
                );
                bail!("{path} has no step {name}{on}, only: {}", known.join(", "));
            };
            if let Some(need) = barred(step) {
                bail!(
                    "step {name} of {path} needs a step that main does not run, so the builder \
                     refuses {need}. Nothing was asked for"
                );
            }
        }
        ensure!(!here.is_empty(), "{path} has no step{on}");
        Ok(here.iter().map(|step| step.name.as_str()).collect())
    }
}

impl Choice {
    /// The build that an author asks for before the work is done, as the checkout would give
    /// it now (hgl-ai#7356).
    pub fn trial(&self, trees: &Trees, repo: &str, named: Named) -> Result<Value> {
        let checkout = &trees.checkout;
        self.trial_of(
            checkout_has_units(checkout)?,
            |unit| in_checkout(checkout, unit),
            |path| file_in_checkout(checkout, path),
            &Platform::local(),
            (repo, named),
        )
    }

    /// The same at `head`.
    pub fn trial_at(&self, trees: &Trees, head: &str, repo: &str, named: Named) -> Result<Value> {
        self.trial_of(
            !units_at(trees, head)?.is_empty(),
            |unit| in_commit(trees, head, unit),
            |path| file_in_commit(trees, head, path),
            &Platform::local(),
            (repo, named),
        )
    }

    /// The unit and the platform for what is `named`. Where that is nothing, it names each
    /// build step of the platform, and the builder runs those that their `on` allows. For
    /// the same platform and processor, and without `worktree_trigger`, it runs the same ones for
    /// an implementor's `iterate` request where `steps` and `test` are absent. It refuses an empty
    /// list, so none is sent. `file` reads a path of the repository.
    fn trial_of(
        &self,
        units: bool,
        read: impl FnOnce(&str) -> Result<Option<String>>,
        file: impl Fn(&str) -> Result<Option<String>>,
        local: &Platform,
        (repo, named): (&str, Named),
    ) -> Result<Value> {
        let mut body = self.build(units, read, local)?;
        // Those are for a Ready alone.
        body.as_object_mut().unwrap().remove("ready_alternatives");
        let unit = self.unit(units)?;
        let pick = |name: &str, names, option| -> Result<Picked> {
            let mut path = match unit {
                REPOSITORY => name.to_owned(),
                unit => format!("units/{unit}/{name}"),
            };
            // The kit, the contracts and a new unit have a plan at the builder.
            let mut text = if is_area(unit) { None } else { file(&path)? };
            if text.is_none() && unit != REPOSITORY {
                let plan = format!("units/builder/plans/{repo}/{unit}/{name}");
                text = file(&plan)?;
                if text.is_some() || is_area(unit) {
                    path = plan;
                }
            }
            let text =
                text.with_context(|| format!("there is no {path} with the steps to name"))?;
            Ok(Picked {
                recipe: steps(&text, &path)?,
                path,
                names,
                option,
            })
        };
        let compiles = named.steps.is_empty() && named.tests.is_empty();
        let mut picked = vec![];
        if compiles || !named.steps.is_empty() {
            let names = (!compiles).then_some(named.steps);
            picked.push(pick("recipe.toml", names, "--steps")?);
        }
        if !named.tests.is_empty() {
            picked.push(pick("tests.toml", Some(named.tests), "--tests")?);
        }
        for picked in &picked {
            picked.check_triggers(unit)?;
        }
        let asked: Vec<_> = picked.iter().flat_map(Picked::asked).collect();
        // The builder places the rest of the repository by its recipe. Where the steps differ
        // by platform or processor, they are named for one that has to be named with them.
        let split = |of: fn(&Step) -> bool| asked.iter().any(|step| of(step));
        if body["platform"].is_null() && (compiles || split(Step::is_limited)) {
            body["platform"] = json!(local.os);
        }
        if body["arch"].is_null() && split(|step| step.arch.is_some()) {
            let os = body["platform"].as_str();
            let runs_all = |arch: &str| {
                let mut of_os = asked.iter().filter(|s| s.runs_on(os, None));
                of_os.all(|step| step.runs_on(os, Some(arch)))
            };
            let arch = match ["x86_64", "aarch64"].map(runs_all) {
                // The builder chooses.
                [true, true] => None,
                [true, false] => Some("x86_64"),
                [false, true] => Some("aarch64"),
                // Of a recipe with a step for each processor, this host's part is a whole build.
                // Nothing here says which part another platform's builder could run.
                [false, false] if os == Some(&local.os) => Some(local.arch()),
                [false, false] => {
                    let paths: Vec<_> = picked.iter().map(|p| p.path.as_str()).collect();
                    bail!(
                        "no one processor runs all of these steps of {} for {}: name steps that \
                         one processor runs",
                        paths.join(" and "),
                        os.unwrap_or_default()
                    )
                }
            };
            if let Some(arch) = arch {
                body["arch"] = json!(arch);
            }
        }
        let (os, arch) = (body["platform"].as_str(), body["arch"].as_str());
        let mut each = None;
        for picked in &picked {
            let fit = picked.fit(unit, os, arch)?;
            if compiles {
                each = Some(json!(fit));
            }
        }
        if let Some(each) = each {
            body["steps"] = each;
        }
        Ok(body)
    }
}

/// What a build or test recipe says of where and when a step runs. The rest is the builder's.
#[derive(serde::Deserialize)]
struct Step {
    name: String,
    run: toml::Value,
    platforms: Option<Vec<String>>,
    arch: Option<Vec<String>>,
    on: Option<Vec<String>>,
    needs: Option<Vec<String>>,
    target: Option<String>,
    package: Option<String>,
}

impl Step {
    /// Whether main does not run it. The builder takes no such build step from an author
    /// (hgl-ai#7846).
    fn off_main(&self) -> bool {
        let on = self.on.as_ref();
        on.is_some_and(|on| on.iter().all(|t| t != "main"))
    }

    /// Such a build step with its `on` and what runs it.
    fn off_main_told(&self) -> String {
        let on = self.on.as_deref().unwrap_or_default();
        let has = |name: &str| on.iter().any(|t| t == name);
        let by = if has("pull-request") {
            "`run-build` without --steps runs it"
        } else if has("train") {
            "the landing runs it"
        } else {
            "if the change needs it, ask the operator"
        };
        format!("{} (on: {}; {by})", self.name, on.join(", "))
    }

    /// The first step that this one needs, itself or through others, and that main does not
    /// run. A need that is not among `here`, the steps of the platform, is none there. One that
    /// `may_omit` takes is no fault, but what it needs still is.
    fn needs_off_main<'a>(
        &'a self,
        here: &[&'a Step],
        may_omit: impl Fn(&Step) -> bool,
    ) -> Option<&'a Step> {
        let mut seen = vec![];
        let mut due = vec![self];
        while let Some(step) = due.pop() {
            for need in step.needs.iter().flatten() {
                let name = match need.split_once(':') {
                    None => need,
                    Some(("step", name)) => name,
                    Some(_) => continue,
                };
                let Some(needed) = here.iter().find(|s| s.name == name) else {
                    continue;
                };
                if needed.off_main() && !may_omit(needed) {
                    return Some(needed);
                }
                if !seen.contains(&name) {
                    seen.push(name);
                    due.push(needed);
                }
            }
        }
        None
    }

    /// The step, its `on` and what runs it, where a run of named tests leaves it out. That run
    /// has the tester's trigger `full`, which selects what has no `on` or has `main` in it.
    fn left_out(&self, unit: &str) -> Option<String> {
        let on = self.on.as_ref()?;
        let has = |name: &str| on.iter().any(|t| t == name);
        if has("main") {
            return None;
        }
        // The test plan of a repository has the steps for pull requests, and the whole tests of
        // a unit those for a release too. A Ready leaves each step with `train` and without
        // `pull-request` for the landing, whatever else it lists (the tester's `ready_omission`).
        let ready = has("pull-request")
            || (unit != REPOSITORY && !has("train") && on.iter().any(|t| t != "nightly"));
        let by = if ready {
            "a Ready runs it"
        } else if has("train") {
            "the landing runs it"
        } else {
            "if the change needs it, ask the operator"
        };
        // The plan of a repository also goes by path, and that of a release cut by the night.
        let limit = match unit {
            _ if !ready && !has("train") => "",
            REPOSITORY => " where its platform and paths fit, unless the change cuts a release",
            _ if self.is_limited() => " on its own platform",
            _ => "",
        };
        Some(format!(
            "{} (on: {}; {by}{limit})",
            self.name,
            on.join(", ")
        ))
    }

    fn is_limited(&self) -> bool {
        self.platforms.is_some() || self.arch.is_some() || self.run.is_table()
    }

    /// Whether it runs on `os` and `arch`. One that is not known limits nothing.
    fn runs_on(&self, os: Option<&str>, arch: Option<&str>) -> bool {
        let has = |list: &Option<Vec<String>>, one: Option<&str>| {
            list.as_ref()
                .zip(one)
                .is_none_or(|(all, one)| all.iter().any(|s| s == one))
        };
        let command = self.run.as_table().zip(os);
        command.is_none_or(|(by, os)| by.contains_key(os) || by.contains_key("default"))
            && has(&self.platforms, os)
            && has(&self.arch, arch)
    }
}

/// A build or test recipe, as far as an ask goes by it.
#[derive(serde::Deserialize)]
struct Steps {
    step: Vec<Step>,
    /// The decisions that leave out a step on a platform.
    #[serde(default)]
    left_out: Vec<Decision>,
}

#[derive(serde::Deserialize)]
struct Decision {
    what: Option<String>,
    platform: Option<String>,
    arch: Option<String>,
    target: Option<String>,
    package: Option<String>,
}

impl Decision {
    /// Whether it leaves `step` out on `os` and `arch`, by the builder's rule (`omitted` in
    /// `units/builder/src/lane/prepare.rs`), once main has the decision too.
    fn may_omit(&self, step: &Step, (os, arch): (&str, &str)) -> bool {
        let same = |own: &Option<String>, of: &Option<String>| own.is_some() && own == of;
        self.platform.as_deref().is_none_or(|p| p == os)
            && self.arch.as_deref().is_none_or(|a| a == arch)
            && match self.what.as_deref() {
                Some("target") => same(&self.target, &step.target),
                Some("package") => same(&self.package, &step.package),
                _ => false,
            }
    }
}

impl Steps {
    /// The need for which the builder refuses the build step `name` wherever it can run. Where
    /// `os` or `arch` is not known the builder chooses, so one host that takes it is enough.
    fn barred(&self, name: &str, os: Option<&str>, arch: Option<&str>) -> Option<String> {
        let mut first = None;
        for on in ["linux", "macos", "windows"] {
            for cpu in ["x86_64", "aarch64"] {
                if os.is_some_and(|os| os != on) || arch.is_some_and(|arch| arch != cpu) {
                    continue;
                }
                let here = self.step.iter().filter(|s| s.runs_on(Some(on), Some(cpu)));
                let here: Vec<_> = here.collect();
                let Some(step) = here.iter().find(|step| step.name == name) else {
                    continue;
                };
                let may_omit = |step: &Step| {
                    let mut decisions = self.left_out.iter();
                    decisions.any(|decision| decision.may_omit(step, (on, cpu)))
                };
                let need = step.needs_off_main(&here, may_omit)?;
                first.get_or_insert_with(|| need.off_main_told());
            }
        }
        first
    }
}

fn steps(text: &str, path: &str) -> Result<Steps> {
    // The parser's own error quotes the file.
    toml::from_str(text)
        .ok()
        .with_context(|| format!("{path} is no list of steps"))
}

/// Whether the checkout has a `units/*/unit.toml`, as a commit of it would.
fn checkout_has_units(checkout: &Path) -> Result<bool> {
    use rustix::{
        fs::{AtFlags, Dir, FileType, Mode, OFlags, open, openat, statat},
        io::Errno,
    };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let root = open(checkout, flags, Mode::empty())?;
    let units = match openat(&root, "units", flags, Mode::empty()) {
        Ok(units) => units,
        // Git keeps a link or a file of this name as one entry, with nothing under it.
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(false),
        Err(e) => bail!("cannot read units/: {e}"),
    };
    for entry in Dir::read_from(&units)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().ok().filter(|n| is_unit(n)) else {
            continue;
        };
        let unit = match openat(&units, name, flags, Mode::empty()) {
            Ok(unit) => unit,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
            Err(e) => bail!("cannot read units/{name}: {e}"),
        };
        match statat(&unit, "unit.toml", AtFlags::SYMLINK_NOFOLLOW) {
            // A commit has no entry of its own for a directory (hgl-ai#3574).
            Ok(at) if FileType::from_raw_mode(at.st_mode).is_dir() => {}
            Ok(_) => return Ok(true),
            Err(Errno::NOENT) => {}
            Err(e) => bail!("cannot read units/{name}/unit.toml: {e}"),
        }
    }
    Ok(false)
}

/// The units that `head` has.
fn units_at(trees: &Trees, head: &str) -> Result<Vec<String>> {
    // Only a full commit ID is immutable. Keep just the last one for this turn.
    let cacheable = crate::check_head(head).is_ok();
    if cacheable
        && let Some((id, units)) = &*trees.units.lock().unwrap()
        && id == head
    {
        return Ok(units.clone());
    }
    let dirs = trees.git.run(
        &trees.checkout,
        ["ls-tree", "-d", "-z", "--name-only", head, "--", "units/"],
    )?;
    let paths: Vec<_> = dirs
        .split_terminator('\0')
        .filter(|path| path.strip_prefix("units/").is_some_and(is_unit))
        .map(|path| format!("{path}/unit.toml"))
        .collect();
    let mut units = vec![];
    for paths in paths.chunks(crate::work::PATH_BATCH) {
        let args = ["--literal-pathspecs", "ls-tree", "-z", head, "--"];
        let files = trees.git.run(
            &trees.checkout,
            args.into_iter().chain(paths.iter().map(String::as_str)),
        )?;
        for entry in files.split_terminator('\0') {
            let (meta, path) = entry.split_once('\t').context("invalid unit entry")?;
            if !meta.starts_with("040000 ")
                && let Some(unit) = path
                    .strip_prefix("units/")
                    .and_then(|p| p.strip_suffix("/unit.toml"))
                && is_unit(unit)
            {
                units.push(unit.to_owned());
            }
        }
    }
    if cacheable {
        *trees.units.lock().unwrap() = Some((head.to_owned(), units.clone()));
    }
    Ok(units)
}

/// The model can write the checkout: never follow a link or wait on a FIFO.
fn in_checkout(checkout: &Path, unit: &str) -> Result<Option<String>> {
    if is_area(unit) {
        // Git keeps a link of this name as one entry, with nothing under it.
        let found = checkout.join(unit).symlink_metadata();
        return Ok(found.is_ok_and(|at| at.is_dir()).then(String::new));
    }
    file_in_checkout(checkout, &format!("units/{unit}/unit.toml"))
}

fn file_in_checkout(checkout: &Path, path: &str) -> Result<Option<String>> {
    use rustix::{
        fs::{Mode, OFlags, open, openat},
        io::Errno,
    };
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let mut at = open(checkout, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        let kind = match names.peek() {
            Some(_) => OFlags::DIRECTORY,
            None => OFlags::empty(),
        };
        at = match openat(&at, name, flags | kind, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => bail!("cannot read {path}: {e}"),
        };
    }
    let file = std::fs::File::from(at);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "{path} is not a plain small file"
    );
    let mut text = String::new();
    file.take(MAX).read_to_string(&mut text)?;
    Ok(Some(text))
}

pub(crate) fn in_commit(trees: &Trees, head: &str, unit: &str) -> Result<Option<String>> {
    if is_area(unit) {
        let row = trees
            .git
            .run(&trees.checkout, ["ls-tree", head, "--", unit])?;
        return Ok(row.starts_with("040000 tree ").then(String::new));
    }
    file_in_commit(trees, head, &format!("units/{unit}/unit.toml"))
}

fn file_in_commit(trees: &Trees, head: &str, path: &str) -> Result<Option<String>> {
    blob(trees, head, path, MAX)
}

/// The tests that a Ready build of `unit` runs, as `head` has them. None for an area: the
/// builder's reviewed plan has its tests.
pub(crate) fn tests_at(trees: &Trees, head: &str, unit: &str) -> Result<Option<String>> {
    let path = match unit {
        REPOSITORY => "tests.toml".to_owned(),
        unit if is_unit(unit) && !is_area(unit) => format!("units/{unit}/tests.toml"),
        _ => return Ok(None),
    };
    let max = hgl_ai_kit::command::MAX_REQUEST_BYTES as u64;
    blob(trees, head, &path, max)
}

/// The processors that a `unit.toml` lists for `os`. The first is the one that a Ready with
/// `--platform OS` gets from the host `local`.
pub(crate) fn processors(unit: &str, os: &str, local: &Platform) -> Result<Vec<String>> {
    let all = listed(unit)?;
    let all = all.iter().map(|p| Platform::parse(p));
    let mut on = all.collect::<Result<Vec<_>>>()?;
    on.retain(|p| p.os == os);
    on.sort_by_key(|p| p != local);
    Ok(on.iter().map(|p| p.arch().to_owned()).collect())
}

/// A plain file of at most `max` bytes in `head`. None: it has none at `path`.
fn blob(trees: &Trees, head: &str, path: &str, max: u64) -> Result<Option<String>> {
    let row = trees
        .git
        .run(&trees.checkout, ["ls-tree", "-l", head, "--", path])?;
    let fields: Vec<_> = row.split_whitespace().collect();
    let [mode, _, blob, size, _] = fields[..] else {
        ensure!(fields.is_empty(), "cannot read {path} at {head}");
        return Ok(None);
    };
    ensure!(
        mode.starts_with("100") && size.parse::<u64>().is_ok_and(|n| n <= max),
        "{path} is not a plain small file"
    );
    Ok(Some(
        trees.git.run(&trees.checkout, ["cat-file", "blob", blob])?,
    ))
}

/// Whether a change of the kit's dependencies has this file: the kit's own two, and the
/// locks of the units. No other change of the kit goes with a unit's lock (`checks change`).
fn refreshes(path: &str) -> bool {
    if matches!(path, "kit/Cargo.toml" | "kit/Cargo.lock") {
        return true;
    }
    let unit = path.strip_prefix("units/");
    let unit = unit.and_then(|rest| rest.strip_suffix("/Cargo.lock"));
    unit.is_some_and(is_unit)
}

/// How this worker asks for its Ready build, for the prompt.
pub enum Ask {
    /// The repository has no units.
    Plain,
    /// The unit is the worker's to name.
    Units(Platform),
    /// The one unit that the task's branch has changed, and its platform.
    Unit(String, Platform),
    /// The branch has changed only the kit, with the units' locks, or only the contracts.
    Area(&'static str, Platform),
    /// The branch has changed only what no unit, the kit or the contracts hold.
    Repository,
}

impl Ask {
    /// `main` is the last one that the role merged: the clone's own can be older.
    pub fn of(trees: &Trees, main: Option<&str>) -> Result<Self> {
        Self::on(trees, main, Platform::local())
    }

    fn on(trees: &Trees, main: Option<&str>, local: Platform) -> Result<Self> {
        let head = trees.head()?;
        let units = units_at(trees, &head)?;
        if units.is_empty() {
            return Ok(Self::Plain);
        }
        // Without main in the clone nothing is known of the branch's own changes.
        let mains = ["merge-base", &head, "origin/main"];
        let base = trees
            .git
            .output(&trees.checkout, mains.into_iter().chain(main))?;
        if !base.ok {
            return Ok(Self::Units(local));
        }
        let base = base.stdout.trim();
        let args = [
            "diff",
            "--name-status",
            "--no-renames",
            "-z",
            base,
            &head,
            "--",
        ];
        let diff = trees.git.output(&trees.checkout, args)?;
        if !diff.ok {
            return Ok(Self::Units(local));
        }
        // Without renames each entry is a status and one path.
        let fields: Vec<_> = diff.stdout.split_terminator('\0').collect();
        let (changed, _) = fields.as_chunks::<2>();
        let paths = || changed.iter().map(|[_, path]| *path);
        let owned = |path: &str| {
            let area = path.split_once('/').map(|(area, _)| area);
            matches!(area, Some("units" | "kit" | "contracts"))
        };
        if paths().next().is_some() && !paths().any(owned) {
            return Ok(Self::Repository);
        }
        // A lock that comes or goes is no refresh: each file is there before and after.
        let refresh = || {
            let mut all = changed.iter();
            all.all(|[how, path]| matches!(*how, "M" | "T") && refreshes(path))
        };
        // A change of two areas has no one target, but for the kit with the units' locks.
        for area in AREAS {
            let inside = |path: &str| path.split_once('/').is_some_and(|(top, _)| top == area);
            if !paths().any(inside) {
                continue;
            }
            let one = paths().all(inside) || (area == "kit" && refresh());
            if one
                && in_commit(trees, &head, area)?.is_some()
                && let Ok((target, _)) = choose(&AREA_PLATFORMS, None, &local)
            {
                return Ok(Self::Area(area, target));
            }
            return Ok(Self::Units(local));
        }
        let mut touched: Vec<_> = paths()
            .filter_map(|path| path.strip_prefix("units/")?.split_once('/'))
            .map(|(unit, _)| unit)
            .collect();
        touched.dedup();
        if let [unit] = touched[..]
            && units.iter().any(|u| u == unit)
            && let Some(text) = in_commit(trees, &head, unit)?
            && let Ok((target, _)) = select(&text, None, &local)
        {
            return Ok(Self::Unit(unit.into(), target));
        }
        Ok(Self::Units(local))
    }

    /// The option for the unit in an ask for a build, and what a placeholder there means.
    pub fn unit_option(&self) -> (String, &'static str) {
        let unit = match self {
            Self::Plain => return (String::new(), ""),
            Self::Units(_) => {
                return (
                    " --unit UNIT".into(),
                    "UNIT is the directory under `units/` that you changed, `kit` or `contracts` for a change of that directory, or `repository` for a change outside all three. ",
                );
            }
            Self::Unit(unit, _) => unit,
            Self::Area(area, _) => *area,
            Self::Repository => REPOSITORY,
        };
        (format!(" --unit {unit}"), "")
    }

    pub fn text(&self) -> String {
        let send = |args: &str| {
            format!("`hgl-ai note send --kind ready --headline \"TEXT\"{args} --body-file -`")
        };
        match self {
            Self::Plain => format!("Ask with {}, the body on stdin.", send("")),
            Self::Units(local) => format!(
                "Ask with {}, the body on stdin. UNIT is the directory under `units/` that you changed, and its `unit.toml` lists its platforms. Without `--platform` the build is on {local} where the unit lists that, and else on the first one listed. For a change of `kit/` UNIT is `kit`, and for one of `contracts/` it is `contracts`. For a change outside all three UNIT is `{REPOSITORY}`: it has no `unit.toml`, and needs no `--platform`.",
                send(" --unit UNIT [--platform linux|macos|windows]")
            ),
            Self::Unit(unit, target) => format!(
                "Your branch changes the unit `{unit}`. Ask with {}, the body on stdin. The default is {target}. To pin the build to an OS, add `--platform` with an OS listed in `units/{unit}/unit.toml`.",
                send(&format!(" --unit {unit}"))
            ),
            Self::Area(area, target) => {
                let locks = if *area == "kit" {
                    " The locks of units go with `kit/Cargo.toml` and `kit/Cargo.lock` alone."
                } else {
                    ""
                };
                format!(
                    "Your branch changes `{area}/`. Ask with {}, the body on stdin. The default is {target}. To pin the build to an OS, add `--platform linux` or `--platform macos`. The builder refuses a change that also holds another area.{locks}",
                    send(&format!(" --unit {area}"))
                )
            }
            Self::Repository => format!(
                "Your branch changes nothing in `units/`, `kit/` or `contracts/`. Ask with {}, the body on stdin. For a change in a unit, name its directory under `units/` instead.",
                send(&format!(" --unit {REPOSITORY}"))
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB_ONLY: &str = "platforms = [\"linux-x86_64\", \"linux-arm64\"]";
    const BOTH: &str = "platforms = [\"linux-x86_64\", \"linux-arm64\", \"macos-arm64\"]";

    fn build(text: Option<&str>, unit: Option<&str>, os: Option<&str>, local: &str) -> Value {
        on(true, text, unit, os, local)
    }

    fn on(
        units: bool,
        text: Option<&str>,
        unit: Option<&str>,
        os: Option<&str>,
        local: &str,
    ) -> Value {
        let choice = Choice::new(unit.map(Into::into), os.map(Into::into)).unwrap();
        let read = |_: &str| Ok(text.map(Into::into));
        match choice.build(units, read, &Platform::parse(local).unwrap()) {
            Ok(body) => body,
            Err(e) => json!(e.to_string()),
        }
    }

    fn tested(tests: &[String]) -> Named<'_> {
        Named { steps: &[], tests }
    }

    #[test]
    fn a_trial_names_the_steps_of_its_platform_or_known_tests() {
        const RECIPE: &str = "[[step]]\nname = 'fmt'\nrun = 'a'\n\
            [[step]]\nname = 'mac'\nrun = 'a'\nplatforms = ['macos']\n\
            [[step]]\nname = 'arm'\nrun = 'a'\narch = ['aarch64']\n\
            [[step]]\nname = 'pack'\nrun.windows = 'a'\n\
            [[step]]\nname = 'compile'\nrun = {linux = 'a', macos = 'b'}\n";
        const TESTS: &str = "[[step]]\nname = 'unit'\nrun = 'a'\n";
        const PLAN: &str = "[[step]]\nname = 'unit'\nrun = 'a'\nplatforms = ['linux']\n\
            [[step]]\nname = 'unit-macos'\nrun = 'a'\nplatforms = ['macos']\n";
        const ARM: &str = "[[step]]\nname = 'fmt'\nrun = 'a'\n\
            [[step]]\nname = 'compile'\nrun = 'a'\narch = ['aarch64']\n";
        const SPLIT: &str = "[[step]]\nname = 'x'\nrun = 'a'\narch = ['x86_64']\n\
            [[step]]\nname = 'a'\nrun = 'a'\narch = ['aarch64']\n\
            [[step]]\nname = 'any'\nrun = 'a'\n";
        let read = |path: &str| {
            let text = match path {
                "units/demo/recipe.toml" | "units/builder/plans/demo/kit/recipe.toml" => RECIPE,
                "units/demo/tests.toml" | "units/builder/plans/demo/new/tests.toml" => TESTS,
                "units/builder/plans/demo/kit/tests.toml" => PLAN,
                "recipe.toml" | "tests.toml" => SPLIT,
                _ => return Ok(None),
            };
            Ok(Some(text.to_owned()))
        };
        let trial = |unit: Option<&str>, os: Option<&str>, tests: &[&str]| {
            let choice = Choice::new(unit.map(Into::into), os.map(Into::into)).unwrap();
            let tests: Vec<_> = tests.iter().map(|t| (*t).to_owned()).collect();
            let local = Platform::parse("linux-x86_64").unwrap();
            let unit = |_: &str| Ok(Some(BOTH.to_owned()));
            choice
                .trial_of(true, unit, read, &local, ("demo", tested(&tests)))
                .map_err(|e| e.to_string())
        };
        let linux = |unit: &str| json!({"unit":unit,"platform":"linux","arch":"x86_64"});
        for unit in ["demo", "kit"] {
            let mut body = linux(unit);
            body["steps"] = json!(["fmt", "compile"]);
            assert_eq!(trial(Some(unit), None, &[]).unwrap(), body);
        }
        assert_eq!(
            trial(Some("demo"), Some("macos"), &[]).unwrap()["steps"],
            json!(["fmt", "mac", "arm", "compile"])
        );
        for unit in ["demo", "kit", "new"] {
            assert_eq!(trial(Some(unit), None, &["unit"]).unwrap(), linux(unit));
        }
        assert!(trial(Some("kit"), Some("macos"), &["unit-macos"]).is_ok());
        // Steps for two processors never go in one request, and a pair is named with them.
        let mut body = linux(REPOSITORY);
        assert_eq!(trial(Some(REPOSITORY), None, &["x"]).unwrap(), body);
        body["steps"] = json!(["x", "any"]);
        assert_eq!(trial(Some(REPOSITORY), None, &[]).unwrap(), body);
        // A test for the other processor goes there, from this host and from another platform.
        for os in ["linux", "macos"] {
            assert_eq!(
                trial(Some(REPOSITORY), Some(os), &["a", "any"]).unwrap(),
                json!({"unit":REPOSITORY,"platform":os,"arch":"aarch64"})
            );
        }
        // A build leaves out no step that a processor has for itself.
        for (local, os) in [("linux-x86_64", None), ("macos-arm64", Some("linux"))] {
            let choice = Choice::new(Some(REPOSITORY.into()), os.map(str::to_owned)).unwrap();
            let read = |_: &str| Ok(Some(ARM.to_owned()));
            let local = Platform::parse(local).unwrap();
            let body = choice.trial_of(true, |_| Ok(None), read, &local, ("demo", tested(&[])));
            assert_eq!(
                body.unwrap(),
                json!({"unit":REPOSITORY,"platform":"linux","arch":"aarch64",
                    "steps":["fmt","compile"]})
            );
        }
        // Without such a step the builder places it.
        assert_eq!(
            trial(Some(REPOSITORY), None, &["any"]).unwrap(),
            json!({"unit":REPOSITORY})
        );
        // A step of another platform says nothing of this one's processor.
        let other = "[[step]]\nname = 'compile'\nrun = 'a'\n\
            [[step]]\nname = 'lint'\nrun = 'a'\nplatforms = ['linux']\narch = ['x86_64']\n";
        let build = |os: &str| {
            let choice = Choice::new(Some(REPOSITORY.into()), Some(os.into())).unwrap();
            let read = |_: &str| Ok(Some(other.to_owned()));
            let local = Platform::parse("linux-x86_64").unwrap();
            let body = choice.trial_of(true, |_| Ok(None), read, &local, ("demo", tested(&[])));
            body.unwrap()
        };
        assert_eq!(
            build("macos"),
            json!({"unit":REPOSITORY,"platform":"macos","steps":["compile"]})
        );
        assert_eq!(
            build("linux"),
            json!({"unit":REPOSITORY,"platform":"linux","arch":"x86_64",
                "steps":["compile","lint"]})
        );
        for (unit, os, tests, why) in [
            (
                Some("demo"),
                None,
                &["other"][..],
                "no step other for linux/x86_64, only: unit",
            ),
            (Some("kit"), Some("macos"), &["unit"], "only: unit-macos"),
            (Some(REPOSITORY), None, &["x", "a"], "no step a for linux"),
            (Some(REPOSITORY), Some("macos"), &[], "no one processor"),
            (Some("other"), None, &[], "no units/other/recipe.toml"),
            (
                Some("contracts"),
                None,
                &["unit"],
                "no units/builder/plans/demo/contracts/tests.toml",
            ),
            (None, None, &[], "name the build unit"),
        ] {
            let got = trial(unit, os, tests).unwrap_err();
            assert!(got.contains(why), "{why}: {got}");
        }
        assert!(
            steps("s3cret = [", "recipe.toml").is_err_and(|e| !e.to_string().contains("s3cret"))
        );
    }

    #[test]
    fn a_trial_refuses_each_named_test_that_its_trigger_leaves_out() {
        const TESTS: &str = "[[step]]\nname = 'unit'\nrun = 'a'\n\
            [[step]]\nname = 'main'\nrun = 'a'\non = ['main', 'nightly']\n\
            [[step]]\nname = 'pull'\nrun = 'a'\non = ['pull-request', 'nightly']\n\
            [[step]]\nname = 'train'\nrun = 'a'\non = ['train']\n\
            [[step]]\nname = 'mixed'\nrun = 'a'\non = ['release', 'train']\n\
            [[step]]\nname = 'mac'\nrun = 'a'\non = ['pull-request']\nplatforms = ['macos']\n\
            [[step]]\nname = 'tag'\nrun = 'a'\non = ['release']\n\
            [[step]]\nname = 'night'\nrun = 'a'\non = ['nightly']\nplatforms = ['macos']\n";
        const ASK: &str = "if the change needs it, ask the operator";
        const READY: &str = "a Ready runs it";
        const LANDING: &str = "the landing runs it";
        const NIGHT: &str = "[[step]]\nname = 'night'\nrun = 'a'\non = ['nightly']\n";
        let trial_in = |text: &str, unit: &str, tests: &[&str]| {
            let choice = Choice::new(Some(unit.into()), None).unwrap();
            let tests: Vec<_> = tests.iter().map(|t| (*t).to_owned()).collect();
            let local = Platform::parse("linux-x86_64").unwrap();
            let listed = |_: &str| Ok(Some(BOTH.to_owned()));
            let file = |_: &str| Ok(Some(text.to_owned()));
            choice
                .trial_of(true, listed, file, &local, ("demo", tested(&tests)))
                .map_err(|e| e.to_string())
        };
        let trial = |unit: &str, tests: &[&str]| trial_in(TESTS, unit, tests);
        let fits = " where its platform and paths fit, unless the change cuts a release";
        let own = " on its own platform";
        for (unit, tag, limit, mac) in [
            ("demo", READY, "", own),
            ("kit", READY, "", own),
            (REPOSITORY, ASK, fits, fits),
        ] {
            assert!(trial(unit, &["unit", "main"]).is_ok(), "{unit}");
            for (test, on, by, limit) in [
                ("pull", "pull-request, nightly", READY, limit),
                ("train", "train", LANDING, limit),
                // A Ready leaves it for the train, though it is for a release too.
                ("mixed", "release, train", LANDING, limit),
                // Told before their platform: there they would be refused as well.
                ("mac", "pull-request", READY, mac),
                ("night", "nightly", ASK, ""),
                ("tag", "release", tag, ""),
            ] {
                let why = trial(unit, &[test]).unwrap_err();
                let row = format!("leaves out {test} (on: {on}; {by}{limit}). Nothing");
                assert!(why.contains(&row), "{unit}: {why}");
            }
        }
        // One that would run does not carry the others, and each of those is named.
        let why = trial("demo", &["unit", "pull", "train"]).unwrap_err();
        assert!(
            why.contains("out pull (on: ") && why.contains("; train (on: "),
            "{why}"
        );
        // A wrong name is answered with those that can be asked for.
        let why = trial("demo", &["other"]).unwrap_err();
        assert!(why.ends_with("only: unit, main"), "{why}");
        let why = trial_in(NIGHT, "demo", &["other"]).unwrap_err();
        assert!(
            why.ends_with("no step other for linux/x86_64, and none there that --tests can name"),
            "{why}"
        );
        // Without tests the steps are the builder's.
        assert!(trial("demo", &[]).is_ok());
    }

    #[test]
    fn a_trial_takes_the_build_steps_that_the_builder_would_run_for_an_author() {
        const RECIPE: &str = "[[step]]\nname = 'fmt'\nrun = 'a'\n\
            [[step]]\nname = 'slow'\nrun = 'a'\non = ['main', 'nightly']\n\
            needs = ['tool:cargo', 'step:fmt', 'step:elsewhere']\n\
            [[step]]\nname = 'elsewhere'\nrun = 'a'\non = ['nightly']\nplatforms = ['macos']\n\
            [[step]]\nname = 'mac'\nrun = 'a'\nplatforms = ['macos']\n\
            [[step]]\nname = 'pull'\nrun = 'a'\non = ['pull-request']\n\
            [[step]]\nname = 'train'\nrun = 'a'\non = ['train']\n\
            [[step]]\nname = 'night'\nrun = 'a'\non = ['nightly']\n\
            [[step]]\nname = 'middle'\nrun = 'a'\nneeds = ['night', 'top']\n\
            [[step]]\nname = 'top'\nrun = 'a'\nneeds = ['step:middle']\n\
            [[step]]\nname = 'x'\nrun = 'a'\narch = ['x86_64']\n\
            [[step]]\nname = 'arm'\nrun = 'a'\narch = ['aarch64']\n";
        const TESTS: &str = "[[step]]\nname = 'unit'\nrun = 'a'\n\
            [[step]]\nname = 'mac-unit'\nrun = 'a'\nplatforms = ['macos']\n\
            [[step]]\nname = 'arm-unit'\nrun = 'a'\narch = ['aarch64']\n";
        let trial_in = |recipe: &str, unit: &str, os: Option<&str>, steps: &str, tests: &str| {
            let choice = Choice::new(Some(unit.into()), os.map(Into::into)).unwrap();
            let names = |text: &str| -> Vec<String> {
                text.split_whitespace().map(str::to_owned).collect()
            };
            let (steps, tests) = (names(steps), names(tests));
            let named = Named {
                steps: &steps,
                tests: &tests,
            };
            let file = |path: &str| {
                let recipe = path.ends_with("recipe.toml").then_some(recipe);
                Ok(Some(recipe.unwrap_or(TESTS).to_owned()))
            };
            let listed = |_: &str| Ok(Some(BOTH.to_owned()));
            let local = Platform::parse("linux-x86_64").unwrap();
            choice
                .trial_of(true, listed, file, &local, ("demo", named))
                .map_err(|e| e.to_string())
        };
        let trial = |unit: &str, os: Option<&str>, steps: &str, tests: &str| {
            trial_in(RECIPE, unit, os, steps, tests)
        };
        let pair =
            |unit: &str, os: &str, arch: &str| json!({"unit":unit,"platform":os,"arch":arch});
        for unit in ["demo", "kit", "contracts"] {
            // A need of another platform is none here.
            for (steps, tests) in [("slow", ""), ("slow fmt", "unit"), ("x", "")] {
                let got = trial(unit, None, steps, tests).unwrap();
                assert_eq!(got, pair(unit, "linux", "x86_64"), "{steps}");
            }
            let got = trial(unit, Some("macos"), "mac", "mac-unit").unwrap();
            assert_eq!(got, pair(unit, "macos", "aarch64"));
        }
        // Both lists decide where the rest of the repository has to run.
        for (os, steps, tests, want) in [
            (None, "slow", "unit", json!({"unit":REPOSITORY})),
            (None, "x", "unit", pair(REPOSITORY, "linux", "x86_64")),
            (
                None,
                "fmt",
                "arm-unit",
                pair(REPOSITORY, "linux", "aarch64"),
            ),
            (None, "arm", "", pair(REPOSITORY, "linux", "aarch64")),
            (
                Some("macos"),
                "fmt",
                "mac-unit",
                json!({"unit":REPOSITORY,"platform":"macos"}),
            ),
        ] {
            let got = trial(REPOSITORY, os, steps, tests).unwrap();
            assert_eq!(got, want, "{steps} {tests}");
        }
        for (unit, os, steps, tests, why) in [
            (
                "demo",
                None,
                "other",
                "",
                "units/demo/recipe.toml has no step other for linux/x86_64, only: fmt, slow, x",
            ),
            ("demo", None, "mac", "", "no step mac for linux/x86_64"),
            ("demo", None, "fmt unit", "", "no step unit for"),
            ("demo", None, "fmt", "fmt", "tests.toml has no step fmt for"),
            ("demo", None, "fmt", "mac-unit", "no step mac-unit for"),
            (
                "demo",
                None,
                "fmt pull train",
                "",
                "refuses pull (on: pull-request; `run-build` without --steps runs it); \
                 train (on: train; the landing runs it). Nothing",
            ),
            ("demo", None, "night", "", "ask the operator"),
            ("demo", None, "top", "", "refuses night (on: nightly;"),
            ("demo", Some("macos"), "slow", "", "refuses elsewhere (on:"),
            (REPOSITORY, None, "x", "arm-unit", "no step arm-unit for"),
            (
                REPOSITORY,
                Some("macos"),
                "x",
                "arm-unit",
                "steps of recipe.toml and tests.toml for macos",
            ),
        ] {
            let got = trial(unit, os, steps, tests).unwrap_err();
            assert!(got.contains(why), "{why}: {got}");
        }
        // Of a need, `more` says where it runs. The builder chooses the host of `repository`.
        let needs = |more: &str, rest: &str, unit: &str, os: Option<&str>| {
            let recipe = format!(
                "[[step]]\nname = 'slow'\nrun = 'a'\nneeds = ['prep']\n\
                 [[step]]\nname = 'prep'\non = ['nightly']\n{more}\n{rest}"
            );
            trial_in(&recipe, unit, os, "slow", "")
        };
        for (more, everywhere) in [
            ("run.default = 'a'", true),
            ("run = {linux = 'a', macos = 'a', windows = 'a'}", true),
            ("run = 'a'\nplatforms = ['windows', 'macos', 'linux']", true),
            ("run = 'a'\narch = ['aarch64', 'x86_64']", true),
            ("run = {linux = 'a', macos = 'a'}", false),
            ("run.default = 'a'\nplatforms = ['linux']", false),
            ("run = 'a'\narch = ['aarch64']", false),
        ] {
            let got = needs(more, "", REPOSITORY, None);
            assert_eq!(got.is_err(), everywhere, "{more}: {got:?}");
        }
        // A decision is of one need on its platform. What that need needs is judged too.
        let decided = |platform: &str, what: &str, rest: &str| {
            let rest = format!(
                "[[left_out]]\nwhat = '{what}'\n{what} = 'musl'\nplatform = '{platform}'\n\
                 arch = 'x86_64'\n{rest}"
            );
            needs("run = 'a'\ntarget = 'musl'", &rest, "demo", None)
        };
        assert!(decided("linux", "target", "").is_ok());
        for (platform, what) in [("macos", "target"), ("linux", "package")] {
            let why = decided(platform, what, "").unwrap_err();
            assert!(why.contains("refuses prep (on: nightly;"), "{why}");
        }
        let deeper = "[[left_out]]\nwhat = 'target'\ntarget = 'musl'\nplatform = 'linux'\n\
            arch = 'x86_64'\n[[step]]\nname = 'deep'\nrun = 'a'\non = ['train']\n";
        let why = needs(
            "run = 'a'\ntarget = 'musl'\nneeds = ['deep']",
            deeper,
            "demo",
            None,
        );
        assert!(why.unwrap_err().contains("refuses deep (on: train;"));
    }

    #[test]
    fn ready_pairs_preserve_the_default_and_only_offer_other_listed_pairs_once() {
        let text = "platforms = ['linux-x86_64','macos-arm64','macos-arm64','linux-x86_64']";
        let made = |os| build(Some(text), Some("demo"), os, "linux-x86_64");
        assert_eq!(
            made(None),
            json!({"unit":"demo","platform":"linux","arch":"x86_64","ready_alternatives":[{"platform":"macos","arch":"aarch64"}]})
        );
        assert_eq!(
            made(Some("linux")),
            json!({"unit":"demo","platform":"linux","arch":"x86_64"})
        );
    }

    #[test]
    fn a_unit_builds_on_this_host_or_the_first_platform_it_lists() {
        for (text, os, local, platform, arch) in [
            (HUB_ONLY, None, "linux-x86_64", "linux", "x86_64"),
            (HUB_ONLY, None, "linux-arm64", "linux", "aarch64"),
            // A Mac that changes a unit of the hub host alone.
            (HUB_ONLY, None, "macos-arm64", "linux", "x86_64"),
            (HUB_ONLY, Some("linux"), "macos-arm64", "linux", "x86_64"),
            (HUB_ONLY, Some("linux"), "linux-arm64", "linux", "aarch64"),
            (BOTH, None, "macos-arm64", "macos", "aarch64"),
            (BOTH, None, "macos-x86_64", "linux", "x86_64"),
            (BOTH, Some("macos"), "linux-x86_64", "macos", "aarch64"),
            (BOTH, Some("macos"), "macos-x86_64", "macos", "aarch64"),
            (BOTH, Some("linux"), "macos-arm64", "linux", "x86_64"),
        ] {
            let mut got = build(Some(text), Some("coordinator"), os, local);
            if os.is_none() {
                let others = got
                    .as_object_mut()
                    .unwrap()
                    .remove("ready_alternatives")
                    .unwrap();
                assert_eq!(
                    others.as_array().unwrap().len(),
                    if text == BOTH { 2 } else { 1 }
                );
                assert!(
                    !others
                        .as_array()
                        .unwrap()
                        .contains(&json!({"platform":platform,"arch":arch}))
                );
            }
            assert_eq!(
                got,
                json!({"unit":"coordinator","platform":platform,"arch":arch}),
                "{os:?} on {local}"
            );
        }
    }

    #[test]
    fn a_choice_that_the_unit_does_not_have_is_refused_with_what_it_has() {
        let refused = |text, os| {
            let why = build(text, Some("coordinator"), os, "macos-arm64");
            why.as_str().expect("refused").to_owned()
        };
        let why = refused(Some(HUB_ONLY), Some("macos"));
        assert!(
            why.contains("no macos platform, only: linux-x86_64, linux-arm64"),
            "{why}"
        );
        assert!(refused(None, None).contains("no units/coordinator/unit.toml"));
        for text in [
            "platforms = []",
            "name = \"secret\"",
            "platforms = [\"plan9-mips\"]",
            "platforms = secret",
        ] {
            let why = refused(Some(text), None);
            assert!(!why.contains("secret") && !why.contains("plan9"), "{why}");
        }
    }

    #[test]
    fn a_repository_without_units_has_one_build() {
        let plain = |unit, os| on(false, None, unit, os, "macos-arm64");
        for unit in [None, Some("repository")] {
            assert_eq!(plain(unit, None), json!({"unit":"repository"}));
            assert_eq!(
                plain(unit, Some("linux")),
                json!({"unit":"repository","platform":"linux"})
            );
        }
        // Its own name is no unit either, whether or not the pattern takes it.
        for unit in [
            "hgl_std",
            "hgl_core",
            "hgl-compiler",
            "hgraph",
            "hgl_jetbrains_plugin",
            "coordinator",
            "../secret",
            "",
        ] {
            let why = plain(Some(unit), None);
            let why = why.as_str().expect("refused");
            assert!(
                why.contains("has no units") && why.contains("`repository`: leave out --unit"),
                "{unit}: {why}"
            );
            assert!(!why.contains("secret"), "{why}");
        }
    }

    #[test]
    fn a_repository_with_units_builds_the_rest_only_by_name() {
        // A `unit.toml` of the reserved name is not read.
        assert_eq!(
            build(Some(BOTH), Some("repository"), None, "macos-arm64"),
            json!({"unit":"repository"})
        );
        assert_eq!(
            build(None, Some("repository"), Some("macos"), "linux-x86_64"),
            json!({"unit":"repository","platform":"macos"})
        );
        for unit in [None, Some("hgl_std"), Some("../demo"), Some("")] {
            let why = build(Some(BOTH), unit, None, "macos-arm64");
            let why = why.as_str().expect("refused");
            assert!(
                why.contains("--unit") && why.contains("or `repository`"),
                "{unit:?}: {why}"
            );
        }
        for os in ["mac", "auto", "linux-x86_64", ""] {
            assert!(Choice::new(None, Some(os.into())).is_err(), "{os}");
        }
    }

    #[test]
    fn the_kit_and_the_contracts_build_on_this_host_or_on_linux() {
        // Whatever a file of that name says: they have no `unit.toml`.
        for area in AREAS {
            for (os, local, platform, arch) in [
                (None, "linux-x86_64", "linux", "x86_64"),
                (None, "linux-arm64", "linux", "x86_64"),
                (None, "macos-arm64", "macos", "aarch64"),
                (Some("linux"), "macos-arm64", "linux", "x86_64"),
                (Some("macos"), "linux-x86_64", "macos", "aarch64"),
            ] {
                let mut expected = json!({"unit":area,"platform":platform,"arch":arch});
                if os.is_none() {
                    expected["ready_alternatives"] = if platform == "linux" {
                        json!([{"platform":"macos","arch":"aarch64"}])
                    } else {
                        json!([{"platform":"linux","arch":"x86_64"}])
                    };
                }
                assert_eq!(
                    build(Some("platforms = []"), Some(area), os, local),
                    expected,
                    "{os:?} on {local}"
                );
            }
            let refused = |units, text, os| {
                let why = on(units, text, Some(area), os, "linux-x86_64");
                why.as_str().expect("refused").to_owned()
            };
            let why = refused(true, Some(""), Some("windows"));
            assert!(
                why.contains("no windows platform, only: linux-x86_64, macos-arm64"),
                "{why}"
            );
            let why = refused(true, None, None);
            assert!(why.ends_with(&format!("there is no {area}/")), "{why}");
            assert!(refused(false, Some(""), None).contains("has no units"));
        }
    }

    #[test]
    fn an_area_is_a_directory_of_the_checkout_and_no_link() {
        let dir = tempfile::tempdir().unwrap();
        let has = |area| in_checkout(dir.path(), area).unwrap().is_some();
        // A unit of that name is not the area.
        std::fs::create_dir_all(dir.path().join("units/kit")).unwrap();
        std::fs::write(dir.path().join("units/kit/unit.toml"), HUB_ONLY).unwrap();
        assert!(!has("kit"));
        std::os::unix::fs::symlink(dir.path().join("units/kit"), dir.path().join("kit")).unwrap();
        std::fs::write(dir.path().join("contracts"), "").unwrap();
        assert!(!has("kit") && !has("contracts"));
        std::fs::remove_file(dir.path().join("contracts")).unwrap();
        std::fs::create_dir(dir.path().join("contracts")).unwrap();
        assert!(has("contracts"));
    }

    #[test]
    fn a_checkout_has_units_only_where_a_commit_of_it_would() {
        use std::{fs, os::unix::fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let has = || checkout_has_units(dir.path()).unwrap();
        let units = dir.path().join("units");
        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir_all(elsewhere.join("a")).unwrap();
        fs::write(elsewhere.join("a/unit.toml"), HUB_ONLY).unwrap();
        assert!(!has());
        fs::write(&units, "").unwrap();
        assert!(!has());
        fs::remove_file(&units).unwrap();
        symlink(&elsewhere, &units).unwrap();
        assert!(!has());
        fs::remove_file(&units).unwrap();
        // Sources of that name, with no unit among them.
        fs::create_dir_all(units.join("si")).unwrap();
        fs::write(units.join("unit.toml"), HUB_ONLY).unwrap();
        fs::create_dir(units.join("Not_a_unit")).unwrap();
        fs::write(units.join("Not_a_unit/unit.toml"), HUB_ONLY).unwrap();
        symlink(elsewhere.join("a"), units.join("a")).unwrap();
        assert!(!has());
        fs::create_dir(units.join("si/unit.toml")).unwrap();
        fs::write(units.join("si/unit.toml/file"), HUB_ONLY).unwrap();
        assert!(!has());
        fs::remove_dir_all(units.join("si/unit.toml")).unwrap();
        fs::write(units.join("si/unit.toml"), HUB_ONLY).unwrap();
        assert!(has());
    }

    #[test]
    fn the_checkouts_unit_file_is_read_without_links() {
        let dir = tempfile::tempdir().unwrap();
        let read = || in_checkout(dir.path(), "a");
        assert_eq!(read().unwrap(), None);
        let unit = dir.path().join("units/a");
        std::fs::create_dir_all(&unit).unwrap();
        assert_eq!(read().unwrap(), None);
        let file = unit.join("unit.toml");
        std::fs::write(&file, HUB_ONLY).unwrap();
        assert_eq!(read().unwrap().as_deref(), Some(HUB_ONLY));
        std::fs::write(&file, " ".repeat(MAX as usize + 1)).unwrap();
        assert!(read().is_err());
        std::fs::remove_file(&file).unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, "x").unwrap();
        std::os::unix::fs::symlink(&secret, &file).unwrap();
        assert!(read().is_err());
    }

    #[test]
    fn the_prompt_names_the_unit_and_describes_the_default_platform() {
        let at = |p| Platform::parse(p).unwrap();
        let text = Ask::Unit("coordinator".into(), at("linux-x86_64")).text();
        assert!(
            text.contains(
                "`hgl-ai note send --kind ready --headline \"TEXT\" --unit coordinator --body-file -`"
            ) && text.contains("The default is linux-x86_64"),
            "{text}"
        );
        let text = Ask::Units(at("macos-arm64")).text();
        assert!(
            text.contains("--unit UNIT")
                && text.contains("macos-arm64")
                && text.contains("UNIT is `repository`"),
            "{text}"
        );
        for area in AREAS {
            let text = Ask::Area(area, at("macos-arm64")).text();
            let send = format!("--unit {area} --body-file -`");
            assert!(
                text.contains(&send) && text.contains("The default is macos-arm64"),
                "{text}"
            );
            assert_eq!(text.contains("locks of units"), area == "kit", "{text}");
        }
        let text = Ask::Repository.text();
        assert!(
            text.contains("--headline \"TEXT\" --unit repository --body-file -`"),
            "{text}"
        );
        assert!(!Ask::Plain.text().contains("--unit"));
    }

    crate::integration_items!("src_target_tests.rs");

    #[test]
    fn only_immediate_unit_manifests_are_listed_once_per_commit() {
        let f = crate::scripted::fixture();
        let head = "a".repeat(40);
        f.script.expect(&[
            (
                "ls-tree -d -z --name-only",
                0,
                "units/a\0units/b\0units/Bad\0",
            ),
            (
                "-- units/a/unit.toml units/b/unit.toml",
                0,
                "100644 blob id\tunits/a/unit.toml\x00040000 tree id\tunits/b/unit.toml\0",
            ),
        ]);
        for _ in 0..2 {
            assert_eq!(units_at(&f.trees, &head).unwrap(), ["a"]);
        }
        f.script.done();
    }
}
