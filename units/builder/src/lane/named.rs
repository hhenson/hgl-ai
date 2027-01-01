//! The build steps that the `iterate` build of a role names, and those that make what its
//! named tests read (hgl-ai#7846). Both run although the trigger leaves them out, where
//! main runs them. A Ready, a gate and the operator's own steps are never chosen here.
use crate::{
    build::{Platform, Trigger},
    client::selection::Purpose,
    recipe::{
        CompileKind, Need, ParserKind, Recipe, RecipeError, Step, StepTrigger, expand_vars,
        wildcard,
    },
    request,
};
use hgl_ai_kit::command_path::resolve;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What a request names.
#[derive(Debug, Clone)]
pub(crate) struct Named {
    /// Build steps, of a `manual` request. Those of any other one keep to their `on`.
    steps: Vec<String>,
    /// Steps of `tests.toml`.
    tests: Vec<String>,
    trigger: Trigger,
}

/// Where the build runs, and what the commit and the recipe say of it there.
pub(crate) struct Site<'a> {
    pub platform: Platform,
    pub arch: Option<&'a str>,
    /// Whether a path of the unit is a file of the commit.
    pub tracked: &'a dyn Fn(&str) -> bool,
    /// Whether an approved decision leaves the step out.
    pub omitted: &'a dyn Fn(&Step) -> bool,
}

/// How a test step names a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// The directory it starts in, or an operand of `cd` or `tar`: without it nothing runs.
    Command,
    /// An argument. It can be an output that the step declares.
    Argument,
    /// A variable, maybe of all steps and of no use to this one.
    Variable,
}

/// What a test step reads, from the root of the unpacked tests.
#[derive(Debug, PartialEq, Eq)]
enum Read {
    /// `artifacts/STEP/FILE`.
    Artifact(String, By),
    /// A program, such as `tests/unit`. `unpacked`: it is below a directory that an archive
    /// has filled for this test.
    Program { path: String, unpacked: bool },
}

/// A step that has to run, and what for.
struct Due<'a> {
    step: &'a Step,
    /// The step that needs it. `None`: it was named, or makes `goal` itself.
    by: Option<&'a str>,
    /// The file or program, and the test step that reads it.
    goal: Option<String>,
}

impl Due<'_> {
    fn told(&self) -> String {
        let name = &self.step.name;
        match (self.by, &self.goal) {
            (None, None) => format!("step {name}"),
            (None, Some(goal)) => format!("step {name}, which makes {goal},"),
            (Some(by), None) => format!("step {name}, which step {by} needs,"),
            (Some(by), Some(goal)) => {
                format!("step {name}, which step {by} needs to make {goal},")
            }
        }
    }
}

fn invalid<T>(why: String) -> Result<T, RecipeError> {
    Err(RecipeError::Invalid(why))
}

fn on_main(step: &Step) -> bool {
    (step.on.as_ref()).is_none_or(|on| on.contains(&StepTrigger::Main))
}

fn triggers(step: &Step) -> String {
    let on = step.on.iter().flatten();
    let names = on.filter_map(|t| Some(serde_json::to_value(t).ok()?.as_str()?.to_owned()));
    names.collect::<Vec<_>>().join(", ")
}

fn artifact(path: &str) -> bool {
    path.starts_with("artifacts/")
}

/// The paths below `artifacts/` that a word names: itself, a part of a list, or the value
/// of an option. In a directory there, a word without a `/` can as well be a command or a
/// filter: it names none.
fn artifacts(cwd: &str, word: &str) -> Vec<String> {
    let path = |text: &str| {
        let text = text.trim_start_matches('@');
        let plain = text.contains('/') && !text.starts_with(['/', '-']) && !text.contains('$');
        plain.then(|| resolve(cwd, text)).filter(|p| artifact(p))
    };
    word.split([':', ',', ';'])
        .filter_map(|part| path(part).or_else(|| path(part.split_once('=')?.1)))
        .collect()
}

/// The variables of a step as the drivers set them, without those of the host.
fn variables(recipe: &BTreeMap<String, String>, step: &Step) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    for (name, value) in recipe.iter().chain(&step.env) {
        let value = expand_vars(value, &env);
        env.retain(|(known, _)| known != name);
        env.push((name.clone(), value));
    }
    env
}

/// `unpacked`: the directories that an archive has filled, at first by the tests that this
/// one needs.
fn reads(
    test: &Step,
    env: &[(String, String)],
    platform: Platform,
    unpacked: &mut BTreeSet<String>,
) -> Vec<Read> {
    let mut found = Vec::new();
    let mut cwd = resolve("", &test.cwd);
    if artifact(&cwd) {
        found.push(Read::Artifact(cwd.clone(), By::Command));
    }
    for (_, value) in env {
        // A value can be a list with spaces. One that names a single path is that path,
        // which can have a space in it.
        let words = shlex::split(value).unwrap_or_default();
        let mut paths: Vec<_> = words.iter().flat_map(|word| artifacts("", word)).collect();
        if paths.len() == 1 {
            paths = artifacts("", value);
        }
        found.extend(paths.into_iter().map(|p| Read::Artifact(p, By::Variable)));
    }
    let run = test.run_for(platform).unwrap_or_default();
    let run = match platform {
        Platform::Windows => run.replace('\\', "/"),
        _ => run.to_owned(),
    };
    // The tester refuses what it cannot read, here and below, and says which forms it takes.
    let words = shlex::split(&run).unwrap_or_default();
    for args in words.split(|word| word == "&&") {
        // PowerShell's call of a program.
        let args = match args {
            [call, rest @ ..] if call == "&" => rest,
            _ => args,
        };
        match args {
            [cd, dir] if cd == "cd" => {
                cwd = resolve(&cwd, dir);
                if artifact(&cwd) {
                    found.push(Read::Artifact(cwd.clone(), By::Command));
                }
            }
            [tar, flags, path] if tar == "tar" && flags == "-xf" => {
                let path = resolve(&cwd, path);
                if artifact(&path) {
                    found.push(Read::Artifact(path, By::Command));
                    unpacked.insert(cwd.clone());
                }
            }
            [program, rest @ ..] => {
                let parent = program.split('/').any(|part| part == "..");
                if program.contains('/') && !program.starts_with('/') && !parent {
                    let path = resolve(&cwd, program);
                    let below = |dir: &String| {
                        dir.is_empty()
                            || path
                                .strip_prefix(dir.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    };
                    if artifact(&path) {
                        found.push(Read::Artifact(path, By::Command));
                    } else {
                        let unpacked = unpacked.iter().any(below);
                        found.push(Read::Program { path, unpacked });
                    }
                }
                for path in rest.iter().flat_map(|word| artifacts(&cwd, word)) {
                    found.push(Read::Artifact(path, By::Argument));
                }
            }
            [] => {}
        }
    }
    found
}

/// The declared artifacts of `step`, with the variables that the recipe sets.
fn declared(recipe: &BTreeMap<String, String>, step: &Step) -> Vec<String> {
    let env = variables(recipe, step);
    let paths = step.artifacts.iter();
    paths
        .map(|path| expand_vars(path, &env).replace('\\', "/"))
        .collect()
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

/// Whether one of `artifacts` is surely `file`, which has its bare name. None: whether there
/// is one at all, as there is a directory then.
fn names_file(artifacts: &[String], file: Option<&str>) -> bool {
    let Some(file) = file else {
        return !artifacts.is_empty();
    };
    let known = artifacts.iter().map(|path| last(path));
    !file.contains('/')
        && known
            .into_iter()
            .any(|n| !n.contains('$') && wildcard(n, file))
}

/// The files that `test` declares as its own, as directory and pattern from the root of the
/// unpacked tests.
fn outputs(test: &Step, env: &[(String, String)]) -> Vec<(String, String)> {
    let paths = test.artifacts.iter();
    let paths = paths.map(|path| expand_vars(path, env).replace('\\', "/"));
    paths
        .filter(|path| !path.starts_with('/') && !path.contains('$'))
        .filter_map(|path| {
            let path = resolve(&test.cwd, &path);
            let (dir, file) = path.rsplit_once('/')?;
            Some((dir.to_owned(), file.to_owned()))
        })
        .collect()
}

/// Whether the pack has a program from a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Makes {
    No,
    /// Only if it makes several programs of one name, which the recipe does not tell.
    Unproven,
    Maybe,
    /// The step names it.
    Surely,
}

/// A program that Cargo made, where the pack has it (`pack.rs`): `tests/NAME` with the test
/// harness, else `bin/NAME`.
struct Packed<'a> {
    dir: &'a str,
    name: &'a str,
    /// Of `tests/NAME.KIND`, which is there beside another `tests/NAME`.
    kind: &'a str,
    /// It is not the first of its name.
    more: bool,
}

impl<'a> Packed<'a> {
    fn of(program: &'a str) -> Option<Self> {
        let (variant, path) = match program.strip_prefix("variants/") {
            Some(rest) => {
                let (index, path) = rest.split_once('/')?;
                index.parse::<usize>().ok().filter(|index| *index > 0)?;
                (true, path)
            }
            None => (false, program),
        };
        let (dir, file) = path.split_once('/')?;
        let (name, kind) = file.split_once('.').unwrap_or((file, ""));
        let there = match dir {
            // The program of an integration test comes first, and a variant tells its kind.
            "tests" => {
                kind != "exe"
                    && if variant {
                        !kind.is_empty()
                    } else {
                        kind != "test"
                    }
            }
            "bin" => !file.contains('.'),
            _ => false,
        };
        there.then_some(Self {
            dir,
            name,
            kind,
            more: variant || !kind.is_empty(),
        })
    }
}

/// What a Cargo command, given as its words, puts of `program` in the pack. That takes the
/// programs that Cargo reports as JSON.
fn cargo_makes(words: &[String], program: &Packed) -> Makes {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let words = match words.as_slice() {
        ["cd", _] => return Makes::No,
        ["cargo", toolchain, rest @ ..] if toolchain.starts_with('+') => rest,
        ["cargo", rest @ ..] => rest,
        _ => return Makes::Maybe,
    };
    // What follows is for the test program.
    let words = words.split(|word| *word == "--").next().unwrap_or_default();
    let test = match words.first() {
        Some(&("check" | "clippy" | "deny" | "doc" | "fmt")) => return Makes::No,
        Some(&("test" | "t" | "bench")) => true,
        Some(&("build" | "b")) => false,
        _ => return Makes::Maybe,
    };
    let values = |flag: &str| -> Vec<&str> {
        let next = words.windows(2).filter(|w| w[0] == flag).map(|w| w[1]);
        let joined = words
            .iter()
            .filter_map(|w| w.strip_prefix(flag)?.strip_prefix('='));
        next.chain(joined).collect()
    };
    if !values("--message-format")
        .iter()
        .any(|f| f.starts_with("json"))
    {
        return Makes::No;
    }
    let has = |flags: &[&str]| words.iter().any(|word| flags.contains(word));
    let Packed {
        dir, name, kind, ..
    } = *program;
    let [tests, bins, benches, examples] = ["--test", "--bin", "--bench", "--example"].map(values);
    let is = |names: &[&str]| names.iter().any(|pattern| wildcard(pattern, name));
    let chosen = !(tests.is_empty() && bins.is_empty() && benches.is_empty())
        || !examples.is_empty()
        || has(&["--tests", "--all-targets", "--benches", "--examples"])
        || has(&["--lib", "--bins", "--doc"]);
    let maybe = match dir {
        "tests" => {
            if tests.contains(&name) && matches!(kind, "" | "test") {
                return Makes::Surely;
            }
            has(&["--tests", "--all-targets", "--benches"])
                || is(&tests) && matches!(kind, "" | "test")
                || is(&benches)
                || test && (!chosen || has(&["--lib", "--bins", "--examples"]))
                || test && (is(&bins) || is(&examples))
        }
        "bin" => {
            if !test && bins.contains(&name) {
                return Makes::Surely;
            }
            // An integration test brings the programs of its package.
            !chosen
                || has(&[
                    "--tests",
                    "--all-targets",
                    "--benches",
                    "--examples",
                    "--bins",
                ])
                || !(tests.is_empty() && benches.is_empty() && examples.is_empty())
                || is(&bins)
        }
        _ => false,
    };
    if maybe { Makes::Maybe } else { Makes::No }
}

/// The files that the tester runs for `path`: on Windows also the one with `.exe`.
fn spelled(path: &str, platform: Platform) -> Vec<String> {
    let exe = platform == Platform::Windows && !path.ends_with(".exe");
    let exe = exe.then(|| format!("{path}.exe"));
    [path.to_owned()].into_iter().chain(exe).collect()
}

/// Whether `program` is in the pack where `step` passes.
fn makes(step: &Step, program: &str, platform: Platform) -> Makes {
    if step.name == "pack" {
        // The Windows builder keeps the directories of these files, any other the name alone
        // (`windows/prepared/fetch.rs` and `exec/local.rs`).
        let declared = step.artifacts.iter().any(|path| {
            let path = path.replace('\\', "/");
            let roots = ["$HGL_AI_BUILD_DIR/", "${HGL_AI_BUILD_DIR}/", "$HGL_AI_SRC/"];
            let roots = roots.iter().chain(&["${HGL_AI_SRC}/"]);
            let path = (roots.clone().find_map(|root| path.strip_prefix(root))).unwrap_or(&path);
            let path = match platform {
                Platform::Windows => resolve("", path),
                _ => last(path).to_owned(),
            };
            let split = |path: &str| {
                let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
                (dir.to_owned(), file.to_owned())
            };
            let ((dir, pattern), (at, file)) = (split(&path), split(program));
            dir == at && !path.contains('$') && wildcard(&pattern, &file)
        });
        if declared {
            return Makes::Surely;
        }
    }
    if step.parser != ParserKind::Cargo
        || super::compile::compile_kind(step, platform) == Some(CompileKind::Check)
    {
        return Makes::No;
    }
    let Some(program) = Packed::of(program) else {
        return Makes::No;
    };
    let run = step.run_for(platform).unwrap_or_default().trim();
    let words = shlex::split(run).filter(|_| !run.contains(['\n', ';', '|']));
    let makes = words.map_or(Makes::Maybe, |words| {
        let commands = words.split(|word| word == "&&");
        let makes = commands.map(|words| cargo_makes(words, &program));
        makes.max().unwrap_or(Makes::No)
    });
    match program.more {
        true => makes.min(Makes::Unproven),
        false => makes,
    }
}

impl Named {
    /// `None`: `on` and the steps of the request alone decide. Without a sender a request
    /// with tests is known to be a role's: the operator names none.
    pub(crate) fn of(b: &Value, sender: Option<&str>) -> Option<Self> {
        if b["purpose"] != "iterate" || sender.is_some_and(|s| !s.starts_with("bridge.")) {
            return None;
        }
        let names = |list: &Value| -> Vec<String> {
            let names = list.as_array().into_iter().flatten();
            names.filter_map(|n| n.as_str().map(String::from)).collect()
        };
        let trigger = request::trigger(b);
        let tests = names(&b["test"]["steps"]);
        let steps = match trigger {
            Trigger::Manual if sender.is_some() || !tests.is_empty() => names(&b["steps"]),
            _ => Vec::new(),
        };
        (!steps.is_empty() || !tests.is_empty()).then_some(Self {
            steps,
            tests,
            trigger,
        })
    }

    pub(crate) fn has_tests(&self) -> bool {
        !self.tests.is_empty()
    }

    fn left_out(&self, step: &Step) -> bool {
        self.trigger != Trigger::Manual
            && step
                .trigger_skip_for(&self.trigger, Purpose::Other)
                .is_some()
    }

    /// Whether the request alone runs `step`.
    fn runs(&self, step: &Step, only: Option<&[String]>) -> bool {
        only.is_none_or(|only| only.contains(&step.name)) && !self.left_out(step)
    }

    /// The step of `steps`, those that run here, that makes `path` for `test`, which has
    /// `outputs` of its own.
    fn maker<'a>(
        &self,
        recipe: &Recipe,
        steps: &[&'a Step],
        (test, outputs): (&Step, &[(String, String)]),
        (path, by): (&str, By),
        platform: Platform,
    ) -> Result<Option<&'a Step>, RecipeError> {
        let writes = |(dir, pattern): &(String, String)| {
            (path.rsplit_once('/')).is_some_and(|(at, file)| at == dir && wildcard(pattern, file))
        };
        // Its directory, or one above.
        let holds = |(dir, _): &(String, String)| {
            (dir.strip_prefix(path)).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        if by != By::Command && outputs.iter().any(|own| writes(own) || holds(own)) {
            return Ok(None);
        }
        let inside = path.strip_prefix("artifacts/").unwrap_or(path);
        let (name, file) = match inside.split_once('/') {
            Some((name, file)) => (name, Some(file)),
            None => (inside, None),
        };
        // `@resource` is the tester's to fetch, and `STEP@first` is a former attempt.
        if name.contains('@') {
            return Ok(None);
        }
        let maker = steps.iter().copied().find(|step| step.name == name);
        if name != "pack"
            && let Some(maker) = maker
            && names_file(&declared(&recipe.env, maker), file)
        {
            return Ok(Some(maker));
        }
        let known = recipe.steps.iter().any(|step| step.name == name);
        if by == By::Variable && !known {
            return Ok(None);
        }
        let why = if name == "pack" {
            "the files of the pack are not below artifacts/ in a test run".into()
        } else if maker.is_some() {
            format!("`artifacts` of step {name} in recipe.toml does not surely name that file")
        } else {
            format!("recipe.toml has no step {name} on {platform}")
        };
        invalid(format!(
            "the test step {} reads {path}, and {why}, so no step is known to make it",
            test.name
        ))
    }

    /// The steps of `steps` that the program `path` of `test` comes from: one, or some that
    /// run anyway. None where only an archive is known to have it, as `unpacked` says.
    fn packers<'a>(
        &self,
        steps: &[&'a Step],
        only: Option<&[String]>,
        (test, path, unpacked): (&str, &str, bool),
        site: &Site,
    ) -> Result<Vec<&'a Step>, RecipeError> {
        let platform = site.platform;
        let paths = spelled(path, platform);
        let best = |step: &Step| paths.iter().map(|path| makes(step, path, platform)).max();
        let of = |level: Makes| -> Vec<&'a Step> {
            let steps = steps.iter().copied();
            steps.filter(|step| best(step) == Some(level)).collect()
        };
        // A list of steps without `manual` can be all of them, and so no choice.
        let chosen = |step: &&Step| self.steps.contains(&step.name);
        let unclear = |makers: &[&Step]| {
            let names: Vec<_> = makers.iter().map(|step| step.name.as_str()).collect();
            invalid(format!(
                "the test {test} runs {path}, and the recipe does not say which step makes it: \
                 one of {}. Name that step too",
                names.join(", ")
            ))
        };
        let mut makers = of(Makes::Surely);
        if unpacked {
            // The archive can hold the program, or data beside it.
            makers.retain(|step| !(site.omitted)(step) && (on_main(step) || self.runs(step, only)));
        } else if makers.is_empty() {
            makers = of(Makes::Maybe);
            if makers.is_empty() {
                makers = of(Makes::Unproven);
                if !makers.is_empty() && !makers.iter().any(chosen) {
                    return unclear(&makers);
                }
            }
        }
        if makers.is_empty() && !unpacked {
            return invalid(format!(
                "the test {test} runs {path}, and no step of recipe.toml is known to make it on \
                 {platform}"
            ));
        }
        if makers.len() > 1 {
            if makers.iter().any(chosen) {
                makers.retain(chosen);
            } else if makers.iter().any(|step| !self.runs(step, only)) {
                return unclear(&makers);
            }
        }
        Ok(makers)
    }

    /// Take the `on` from each step that has to run although the trigger leaves it out, and
    /// add to `only` what is missing there. Returns the names of both, in the recipe's order.
    /// `recipe`: with the steps of every platform. `tests`: the `tests.toml` of the commit,
    /// where it can be read.
    pub(crate) fn select(
        &self,
        recipe: &mut Recipe,
        only: &mut Option<Vec<String>>,
        tests: Option<&Recipe>,
        site: &Site,
    ) -> Result<Vec<String>, RecipeError> {
        let platform = site.platform;
        let here = |step: &&Step| step.applies(platform) && step.on_arch(site.arch);
        let steps: Vec<&Step> = recipe.steps.iter().filter(here).collect();
        let find = |name: &str| steps.iter().copied().find(|step| step.name == name);

        let mut due = Vec::new();
        for name in &self.steps {
            let known = recipe.steps.iter().any(|step| step.name == *name);
            match find(name) {
                Some(step) => due.push(Due {
                    step,
                    by: None,
                    goal: None,
                }),
                None if known && !name.starts_with("checks-") => {
                    return invalid(format!("step {name} does not run on {platform} here"));
                }
                // The plan refuses it, or it is one of the builder's own checks.
                None => {}
            }
        }
        let named = |step: &&Step| self.tests.contains(&step.name);
        let program = |of: (&str, &str, bool)| -> Result<Vec<&Step>, RecipeError> {
            // The pack has these files of the commit.
            let packed = ["tests/", "scripts/", "rehearsal/"];
            let packed = packed.iter().any(|dir| of.1.starts_with(dir));
            match packed
                && spelled(of.1, platform)
                    .iter()
                    .any(|path| (site.tracked)(path))
            {
                true => Ok(Vec::new()),
                false => self.packers(&steps, only.as_deref(), of, site),
            }
        };
        if let Some(file) = tests {
            // The tester also runs a program of the pack by its bare name.
            for name in &self.tests {
                if !file.steps.iter().any(|step| step.name == *name) {
                    let path = format!("tests/{name}");
                    let makers = program((name, &path, false))?;
                    due.extend(makers.into_iter().map(|step| Due {
                        step,
                        by: None,
                        goal: Some(format!("{path} for the test {name}")),
                    }));
                }
            }
            // The directories that each test finds filled. Only what it needs has surely run
            // before it, and `tests.toml` has that first.
            let mut filled: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
            for test in file.steps.iter().filter(here).filter(named) {
                let mut unpacked = BTreeSet::new();
                let mut missing = Vec::new();
                for need in test.needs() {
                    if let Need::Step(need) = need {
                        match filled.get(need.as_str()) {
                            Some(dirs) => unpacked.extend(dirs.iter().cloned()),
                            None => missing.push(need),
                        }
                    }
                }
                let env = variables(&file.env, test);
                let outputs = outputs(test, &env);
                for read in reads(test, &env, platform, &mut unpacked) {
                    let (path, makers) = match &read {
                        Read::Artifact(path, by) => {
                            let test = (test, outputs.as_slice());
                            let maker = self.maker(recipe, &steps, test, (path, *by), platform)?;
                            (path, maker.into_iter().collect())
                        }
                        Read::Program { path, unpacked } => {
                            let makers = program((&test.name, path, *unpacked));
                            let makers = makers.map_err(|why| match (why, missing.is_empty()) {
                                (RecipeError::Invalid(why), false) => RecipeError::Invalid(format!(
                                    "{why}. It needs the test step {}: if that unpacks it, name \
                                     that too",
                                    missing.join(", ")
                                )),
                                (why, _) => why,
                            })?;
                            (path, makers)
                        }
                    };
                    due.extend(makers.into_iter().map(|step| Due {
                        step,
                        by: None,
                        goal: Some(format!("{path} for the test step {}", test.name)),
                    }));
                }
                filled.insert(&test.name, unpacked);
            }
        }

        // A step is skipped where one that it needs is, so these run too, also for a step
        // that the trigger selects. As in any build, a need on another platform is none
        // here, and one that is left out by a decision only passes on its own needs.
        let mut seen = BTreeSet::new();
        let mut chosen = BTreeSet::new();
        while let Some(next) = due.pop() {
            let step = next.step;
            let omitted = (site.omitted)(step);
            if omitted && next.by.is_none() {
                return invalid(format!(
                    "{} is left out on {platform} by a decision in recipe.toml",
                    next.told()
                ));
            }
            // A plain list of steps runs what `on` says, and no more.
            let forced = self.trigger == Trigger::Manual || !self.runs(step, only.as_deref());
            if !omitted && forced && !on_main(step) {
                return invalid(format!(
                    "{} does not run on main (`on` is {}), so no author can ask for it",
                    next.told(),
                    triggers(step)
                ));
            }
            if !omitted {
                chosen.insert(step.name.as_str());
            }
            if !seen.insert(step.name.as_str()) {
                continue;
            }
            for need in step.needs() {
                if let Need::Step(name) = need
                    && let Some(needed) = find(&name)
                {
                    due.push(Due {
                        step: needed,
                        by: Some(&step.name),
                        goal: next.goal.clone(),
                    });
                }
            }
        }
        let added = steps.iter().filter(|step| {
            chosen.contains(step.name.as_str()) && !self.runs(step, only.as_deref())
        });
        let added: Vec<String> = added.map(|step| step.name.clone()).collect();
        for step in &mut recipe.steps {
            if added.contains(&step.name) {
                step.on = None;
            }
        }
        if let Some(only) = only {
            let missing = added.iter().filter(|name| !only.contains(name));
            let missing: Vec<_> = missing.cloned().collect();
            only.extend(missing);
        }
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BUILD: &str = r#"
repo = "demo"
[[step]]
name = "fmt"
run = "true"
[[step]]
name = "generate"
run = "true"
on = ["main"]
[[step]]
name = "test-programs"
run = "true"
on = ["main", "nightly"]
needs = ["step:fmt", "step:generate", "tool:tar"]
artifacts = ["$HGL_AI_BUILD_DIR/test-programs.tar.gz", "$HGL_AI_BUILD_DIR/*.json"]
[[step]]
name = "cargo-tests"
run = "cargo test --locked --no-run --message-format=json"
parser = "cargo"
on = ["main"]
[[step]]
name = "bench"
run = "true"
on = ["nightly", "release"]
artifacts = ["bench.txt"]
[[step]]
name = "mac"
run = "true"
platforms = ["macos"]
artifacts = ["mac.txt"]
"#;

    /// Steps of `tests.toml` with these commands, named `t0`, `t1`, …
    fn tests(runs: &[&str]) -> Recipe {
        let steps = runs.iter().enumerate();
        let steps = steps.map(|(n, run)| format!("[[step]]\nname = 't{n}'\nrun = \"{run}\"\n"));
        Recipe::test_plan(&format!("repo = 'demo'\n{}", steps.collect::<String>())).unwrap()
    }

    fn manual(steps: &[&str]) -> Value {
        json!({"purpose":"iterate","steps":steps,"worktree_trigger":"manual"})
    }

    fn tested(names: &[&str]) -> Value {
        json!({"purpose":"iterate","test":{"steps":names,"times":1}})
    }

    /// The added steps, those of the request then, and the recipe.
    type Chosen = (Vec<String>, Option<Vec<String>>, Recipe);

    fn choose_in(build: &str, b: &Value, tests: Option<&Recipe>) -> Result<Chosen, String> {
        choose_on(Platform::Linux, build, b, tests)
    }

    fn choose_on(
        platform: Platform,
        build: &str,
        b: &Value,
        tests: Option<&Recipe>,
    ) -> Result<Chosen, String> {
        let mut recipe = Recipe::parse(build).unwrap();
        let mut only = serde_json::from_value(b["steps"].clone()).unwrap();
        let named = Named::of(b, Some("bridge.host-a")).unwrap();
        let arch = Some("x86_64");
        let decisions = recipe.left_out.clone();
        let site = Site {
            platform,
            arch,
            tracked: &|path| ["tests/script", "tests/tool.exe"].contains(&path),
            omitted: &|step| crate::lane::omitted(&decisions, step, platform, arch),
        };
        let added = named.select(&mut recipe, &mut only, tests, &site);
        added
            .map(|added| (added, only, recipe))
            .map_err(|e| e.to_string())
    }

    fn choose(b: &Value, tests: Option<&Recipe>) -> Result<Chosen, String> {
        choose_in(BUILD, b, tests)
    }

    const UNPACK: &str = "tar -xf artifacts/test-programs/test-programs.tar.gz && tests/unit";

    #[test]
    fn a_named_test_brings_the_step_that_makes_its_file_and_what_that_needs() {
        let (added, only, recipe) = choose(&tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap();
        // `fmt` runs for a change anyway.
        assert_eq!(added, ["generate", "test-programs"]);
        assert_eq!(only, None);
        let trigger = request::trigger(&tested(&["t0"]));
        let runs = |step: &&Step| step.trigger_skip(&trigger).is_none();
        let runs: Vec<_> = recipe.steps.iter().filter(runs).map(|s| &s.name).collect();
        assert_eq!(runs, ["fmt", "generate", "test-programs", "mac"]);

        // A list of steps without `manual` keeps to `on`, but for what the test reads.
        let mut b = tested(&["t0"]);
        b["steps"] = json!(["fmt", "cargo-tests"]);
        let (added, only, recipe) = choose(&b, Some(&tests(&[UNPACK]))).unwrap();
        assert_eq!(added, ["generate", "test-programs"]);
        let all = ["fmt", "cargo-tests", "generate", "test-programs"];
        assert_eq!(only.unwrap(), all);
        let cargo = recipe.steps.iter().find(|s| s.name == "cargo-tests");
        assert!(cargo.unwrap().on.is_some());
    }

    #[test]
    fn only_the_named_tests_count_and_a_test_without_such_a_file_changes_nothing() {
        let tests = tests(&["tests/script", UNPACK]);
        let b = tested(&["t0"]);
        let (added, only, recipe) = choose(&b, Some(&tests)).unwrap();
        assert!(added.is_empty() && only.is_none());
        assert_eq!(recipe, Recipe::parse(BUILD).unwrap());
        // The tester runs the packed program of a name that is no step, and says what is
        // wrong with one that is not there, or with a file that cannot be read.
        let (added, ..) = choose(&tested(&["lists"]), Some(&tests)).unwrap();
        assert_eq!(added, ["cargo-tests"]);
        assert!(choose(&b, None).unwrap().0.is_empty());
    }

    #[test]
    fn a_step_named_by_its_author_runs_with_what_it_needs_where_main_runs_it() {
        let (added, only, _) = choose(&manual(&["test-programs"]), None).unwrap();
        assert_eq!(added, ["fmt", "generate"]);
        assert_eq!(only.unwrap(), ["test-programs", "fmt", "generate"]);
        let (added, only, _) = choose(&manual(&["cargo-tests"]), None).unwrap();
        assert!(added.is_empty());
        assert_eq!(only.unwrap(), ["cargo-tests"]);
        let why = choose(&manual(&["fmt", "bench"]), None).unwrap_err();
        assert_eq!(
            why,
            "recipe: step bench does not run on main (`on` is nightly, release), so no author \
             can ask for it"
        );
    }

    #[test]
    fn a_refusal_names_the_file_and_the_step() {
        for (run, parts) in [
            (
                "tar -xf artifacts/test-programs/other.tar && tests/unit",
                &[
                    "t0",
                    "artifacts/test-programs/other.tar",
                    "does not surely name",
                ][..],
            ),
            (
                "tar -xf artifacts/gone/a.tar && tests/unit",
                &["t0", "artifacts/gone/a.tar", "no step gone on linux"],
            ),
            (
                "tests/unit artifacts/mac/mac.txt",
                &["t0", "artifacts/mac/mac.txt", "no step mac on linux"],
            ),
            (
                "tests/script artifacts/bench/bench.txt",
                &["t0", "artifacts/bench/bench.txt", "step bench", "nightly"],
            ),
        ] {
            let why = choose(&tested(&["t0"]), Some(&tests(&[run]))).unwrap_err();
            assert!(parts.iter().all(|part| why.contains(part)), "{why}");
        }
        let needs = BUILD
            .replace("\"step:generate\", ", "\"step:late\", ")
            .replace(
                "[[step]]\nname = \"test-programs\"",
                "[[step]]\nname = \"late\"\nrun = \"true\"\non = [\"release\"]\n\
             [[step]]\nname = \"test-programs\"",
            );
        let why = choose_in(&needs, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap_err();
        assert!(
            why.contains(
                "step late, which step test-programs needs to make \
                 artifacts/test-programs/test-programs.tar.gz for the test step t0, does not run"
            ),
            "{why}"
        );
    }

    #[test]
    fn a_packed_program_comes_from_the_one_cargo_step_or_from_one_that_runs() {
        let b = tested(&["t0"]);
        let unit = tests(&["tests/unit --quiet"]);
        assert_eq!(choose(&b, Some(&unit)).unwrap().0, ["cargo-tests"]);

        let more = "[[step]]\nname = \"more\"\nparser = \"cargo\"\n";
        let second = format!("{BUILD}{more}run = \"sh more.sh\"\non = [\"main\"]\n");
        let why = choose_in(&second, &b, Some(&unit)).unwrap_err();
        for part in ["t0", "tests/unit", "cargo-tests, more"] {
            assert!(why.contains(part), "{why}");
        }
        // The author can say which.
        let mut which = manual(&["more"]);
        which["test"] = b["test"].clone();
        let (added, only, _) = choose_in(&second, &which, Some(&unit)).unwrap();
        assert!(added.is_empty());
        assert_eq!(only.unwrap(), ["more"]);

        // One that runs anyway says nothing of the program either.
        let runs = format!("{BUILD}{more}run = \"sh more.sh\"\n");
        let why = choose_in(&runs, &b, Some(&unit)).unwrap_err();
        assert!(why.contains("one of cargo-tests, more"), "{why}");
        // A list of all steps is no choice: `run-build` sends that.
        let mut all = b.clone();
        all["steps"] = json!(["fmt", "generate", "test-programs", "cargo-tests", "more"]);
        let why = choose_in(&runs, &all, Some(&unit)).unwrap_err();
        assert!(why.contains("one of cargo-tests, more"), "{why}");
        // Where all of them run, each can make it.
        let both = runs.replace("parser = \"cargo\"\non = [\"main\"]", "parser = \"cargo\"");
        assert!(choose_in(&both, &b, Some(&unit)).unwrap().0.is_empty());
        // The Cargo target tells.
        let says = runs.replace(
            "sh more.sh",
            "cargo test --test unit --test other --message-format=json",
        );
        assert!(choose_in(&says, &b, Some(&unit)).unwrap().0.is_empty());
        // Clippy makes no program.
        let clippy = "cargo clippy --all-targets --locked -- -D warnings";
        let lint = format!("{BUILD}{more}run = \"{clippy}\"\n");
        let (added, ..) = choose_in(&lint, &b, Some(&unit)).unwrap();
        assert_eq!(added, ["cargo-tests"]);
    }

    #[test]
    fn a_cargo_command_tells_which_programs_it_can_put_in_the_pack() {
        let on = |run: &str, program: &str| {
            let step = format!("{BUILD}[[step]]\nname = 'x'\nparser = 'cargo'\nrun = '{run}'\n");
            makes(
                Recipe::parse(&step).unwrap().steps.last().unwrap(),
                program,
                Platform::Linux,
            )
        };
        for (run, program, want) in [
            ("test --no-run", "tests/unit", Makes::Maybe),
            ("test --test unit", "tests/unit", Makes::Surely),
            ("+nightly test --test=unit", "tests/unit", Makes::Surely),
            (
                "test --test unit",
                "variants/1/tests/unit.test",
                Makes::Unproven,
            ),
            ("test --test unit", "variants/0/tests/unit.test", Makes::No),
            ("test --test unit", "variants/1/tests/unit", Makes::No),
            ("test --test unit", "tests/unit.test", Makes::No),
            ("test --test unit", "tests/unit.exe", Makes::No),
            ("build --bins", "variants/1/bin/unit", Makes::Unproven),
            ("test --test unit", "tests/unit.lib", Makes::No),
            ("test --lib", "tests/unit.lib", Makes::Unproven),
            ("build --test other", "tests/unit", Makes::No),
            ("build --test other", "bin/unit", Makes::Maybe),
            ("build --tests", "tests/unit", Makes::Maybe),
            ("build", "tests/unit", Makes::No),
            ("build", "bin/unit", Makes::Maybe),
            ("build --bin unit", "bin/unit", Makes::Surely),
            ("build --bin other", "bin/unit", Makes::No),
            ("build --lib", "bin/unit", Makes::No),
            ("run", "tests/unit", Makes::Maybe),
        ] {
            let run = format!("cargo {run} --message-format=json -- --test unit");
            assert_eq!(on(&run, program), want, "{run} {program}");
        }
        // Without the messages nobody finds the program.
        assert_eq!(on("cargo test --test unit", "tests/unit"), Makes::No);
        let chain = "cd a && cargo fmt --check && cargo build --message-format json --test unit";
        assert_eq!(on(chain, "tests/unit"), Makes::Surely);
        assert_eq!(on("sh pack.sh", "tests/unit"), Makes::Maybe);
        assert_eq!(
            on("sh pack.sh", "variants/1/tests/unit.test"),
            Makes::Unproven
        );
        assert_eq!(on("sh pack.sh", "helpers/unit"), Makes::No);

        // The author can vouch for a variant.
        let b = tested(&["t0"]);
        let variant = tests(&["variants/1/tests/unit.test"]);
        let why = choose(&b, Some(&variant)).unwrap_err();
        assert!(
            why.contains("one of cargo-tests. Name that step too"),
            "{why}"
        );
        let mut named = manual(&["cargo-tests"]);
        named["test"] = b["test"].clone();
        assert!(choose(&named, Some(&variant)).unwrap().0.is_empty());

        let second = format!(
            "{BUILD}[[step]]\nname = 'other'\nparser = 'cargo'\n\
             run = 'cargo build --test other --message-format=json'\n"
        );
        let unit = tests(&["tests/unit"]);
        let (added, ..) = choose_in(&second, &tested(&["t0"]), Some(&unit)).unwrap();
        assert_eq!(added, ["cargo-tests"]);
    }

    #[test]
    fn a_file_of_the_pack_step_is_where_the_builder_puts_it() {
        let build = format!(
            "{BUILD}[[step]]\nname = 'pack'\nrun = 'true'\n\
             artifacts = ['$HGL_AI_BUILD_DIR/out/unit', '$HGL_AI_BUILD_DIR/tests/*.exe']\n"
        );
        let recipe = Recipe::parse(&build).unwrap();
        let pack = recipe.steps.last().unwrap();
        for (platform, program, want) in [
            (Platform::Linux, "unit", Makes::Surely),
            (Platform::Linux, "out/unit", Makes::No),
            (Platform::Linux, "tests/a.exe", Makes::No),
            (Platform::Windows, "out/unit", Makes::Surely),
            (Platform::Windows, "tests/a.exe", Makes::Surely),
            (Platform::Windows, "unit", Makes::No),
        ] {
            assert_eq!(makes(pack, program, platform), want, "{platform} {program}");
        }
        let (added, ..) =
            choose_in(&build, &tested(&["t0"]), Some(&tests(&["tests/unit"]))).unwrap();
        assert_eq!(added, ["cargo-tests"]);

        // The tester finds `NAME.exe` on Windows, and nowhere else.
        let build = build.replace("parser = \"cargo\"\n", "") + "on = ['main']\n";
        let plan = tests(&["tests/a", "tests/tool"]);
        let windows = |name| choose_on(Platform::Windows, &build, &tested(&[name]), Some(&plan));
        for name in ["a", "t0"] {
            assert_eq!(windows(name).unwrap().0, ["pack"]);
            assert!(choose_in(&build, &tested(&[name]), Some(&plan)).is_err());
        }
        for name in ["tool", "t1"] {
            assert!(windows(name).unwrap().0.is_empty());
        }
    }

    #[test]
    fn a_step_that_only_a_pull_request_runs_is_not_for_an_author_to_ask() {
        let pr = "[[step]]\nname = \"pr\"\nrun = \"true\"\non = [\"pull-request\"]\n\
                  artifacts = [\"pr.txt\"]\n\
                  [[step]]\nname = \"after\"\nrun = \"true\"\non = [\"main\"]\n\
                  needs = [\"step:pr\"]\nartifacts = [\"after.txt\"]\n";
        let build = format!("{BUILD}{pr}");
        for name in ["pr", "after"] {
            let why = choose_in(&build, &manual(&[name]), None).unwrap_err();
            assert!(why.contains("step pr"), "{why}");
            assert!(why.contains("does not run on main"), "{why}");
        }
        // The change runs it itself, so a test can read what it makes.
        let test = tests(&["tests/script artifacts/pr/pr.txt artifacts/after/after.txt"]);
        let (added, ..) = choose_in(&build, &tested(&["t0"]), Some(&test)).unwrap();
        assert_eq!(added, ["after"]);
        // A list without it does not run it.
        let mut some = tested(&["t0"]);
        some["steps"] = json!(["fmt"]);
        let why = choose_in(&build, &some, Some(&test)).unwrap_err();
        assert!(why.contains("step pr, which"), "{why}");
        assert!(why.contains("does not run on main"), "{why}");
    }

    #[test]
    fn a_program_that_no_step_makes_is_refused() {
        let none = BUILD.replace("parser = \"cargo\"\n", "");
        for run in ["tests/unit", "./tests/unit", "helpers/unit"] {
            let why = choose_in(&none, &tested(&["t0"]), Some(&tests(&[run]))).unwrap_err();
            let path = run.trim_start_matches("./");
            assert!(
                why.contains(&format!("the test t0 runs {path}, and no step")),
                "{why}"
            );
        }
        // No command before it is known to write it. The host has `sh`.
        let unit = tests(&["tests/script && tests/missing", "tests/script"]);
        let why = choose_in(&none, &tested(&["t0"]), Some(&unit)).unwrap_err();
        assert!(
            why.contains("the test t0 runs tests/missing, and no step"),
            "{why}"
        );
        let shell = tests(&["sh -c true"]);
        let (added, ..) = choose_in(&none, &tested(&["t0"]), Some(&shell)).unwrap();
        assert!(added.is_empty());
        // The same goes for a bare name.
        let why = choose_in(&none, &tested(&["missing"]), Some(&unit)).unwrap_err();
        assert!(
            why.contains("the test missing runs tests/missing, and no step"),
            "{why}"
        );
        let (added, ..) = choose(&tested(&["script"]), Some(&unit)).unwrap();
        assert!(added.is_empty());
    }

    #[test]
    fn a_maker_that_runs_anyway_still_brings_what_it_needs() {
        let build = BUILD.replace(
            "parser = \"cargo\"\non = [\"main\"]",
            "parser = \"cargo\"\nneeds = [\"step:generate\"]",
        );
        let (added, ..) =
            choose_in(&build, &tested(&["t0"]), Some(&tests(&["tests/unit"]))).unwrap();
        assert_eq!(added, ["generate"]);
    }

    #[test]
    fn a_command_is_read_in_its_order_and_its_quotes() {
        let read = |run: &str| {
            let plan = Recipe::test_plan(&format!(
                "repo = 'demo'\n[[step]]\nname = 't0'\nrun = '''{run}'''\n"
            ));
            let step = &plan.unwrap().steps[0];
            reads(step, &[], Platform::Linux, &mut BTreeSet::new())
        };
        let file = |path: &str, by| Read::Artifact(path.into(), by);
        let program = |path: &str, unpacked| Read::Program {
            path: path.into(),
            unpacked,
        };
        assert_eq!(
            read("bin/prepare && tar -xf artifacts/a/b.tar && tests/unit"),
            [
                program("bin/prepare", false),
                file("artifacts/a/b.tar", By::Command),
                program("tests/unit", true)
            ]
        );
        assert_eq!(
            read("tests/first && tar -xf 'artifacts/a/b c.tar' && cd out && ./unit"),
            [
                program("tests/first", false),
                file("artifacts/a/b c.tar", By::Command),
                program("out/unit", true)
            ]
        );
        assert_eq!(
            read("tests/unit '--in=artifacts/a/b c' artifacts/d/e:artifacts/f /x/artifacts/g"),
            [
                program("tests/unit", false),
                file("artifacts/a/b c", By::Argument),
                file("artifacts/d/e", By::Argument),
                file("artifacts/f", By::Argument),
            ]
        );
        assert_eq!(
            read("cd artifacts/a && ./b"),
            [
                file("artifacts/a", By::Command),
                file("artifacts/a/b", By::Command)
            ]
        );
    }

    #[test]
    fn a_program_is_read_as_powershell_calls_it() {
        let mut plan = tests(&["true"]);
        let run = "& .\\tests\\unit.exe --in artifacts\\a\\b";
        plan.steps[0].run = crate::recipe::Run::One(run.into());
        let found = reads(&plan.steps[0], &[], Platform::Windows, &mut BTreeSet::new());
        let program = Read::Program {
            path: "tests/unit.exe".into(),
            unpacked: false,
        };
        let file = Read::Artifact("artifacts/a/b".into(), By::Argument);
        assert_eq!(found, [program, file]);
    }

    #[test]
    fn a_variable_of_the_file_or_of_the_step_names_what_it_reads() {
        let mut plan = tests(&["tests/script"]);
        let b = tested(&["t0"]);
        plan.env.insert("DIR".into(), "artifacts/programs".into());
        plan.env.insert("OUT".into(), "artifacts/out/new".into());
        let step = &mut plan.steps[0];
        step.env.insert("FILE".into(), "$DIR/a b.tar".into());
        let build = format!(
            "{BUILD}[[step]]\nname = \"programs\"\nrun = \"true\"\non = [\"main\"]\n\
             artifacts = [\"a b.tar\"]\n"
        );
        // No step is called `out`: the test can write there.
        assert_eq!(choose_in(&build, &b, Some(&plan)).unwrap().0, ["programs"]);
        // The step's own value counts.
        let step = &mut plan.steps[0];
        step.env
            .insert("DIR".into(), "artifacts/test-programs".into());
        let why = choose_in(&build, &b, Some(&plan)).unwrap_err();
        assert!(why.contains("artifacts/test-programs/a b.tar"), "{why}");
        plan.steps[0].env.clear();
        plan.env
            .insert("FILE".into(), "artifacts/@resource/x/y.tar".into());
        assert_eq!(choose_in(&build, &b, Some(&plan)).unwrap().0, ["programs"]);
    }

    #[test]
    fn a_path_that_has_to_be_there_is_refused_where_no_step_surely_makes_it() {
        let build = format!(
            "env = {{ KIND = \"small\" }}\n{BUILD}[[step]]\nname = \"report\"\nrun = \"true\"\n\
             on = [\"main\"]\nartifacts = [\"$KIND.json\", \"report-$OS.json\"]\n"
        );
        let b = tested(&["t0"]);
        for (run, part) in [
            ("tests/script artifacts/report/report-x.json", "surely name"),
            (
                "tests/script artifacts/test-programs/a/b.json",
                "surely name",
            ),
            ("tar -xf artifacts/pack/missing.tar", "files of the pack"),
            ("tests/script artifacts/fmt", "surely name"),
        ] {
            let why = choose_in(&build, &b, Some(&tests(&[run]))).unwrap_err();
            assert!(why.contains(part), "{why}");
        }
        for path in ["artifacts/report/small.json", "artifacts/report"] {
            let run = format!("tests/script {path}");
            let (added, ..) = choose_in(&build, &b, Some(&tests(&[&run]))).unwrap();
            assert_eq!(added, ["report"]);
        }
        let mut plan = tests(&["true"]);
        plan.steps[0].cwd = "artifacts/gone".into();
        let why = choose_in(&build, &b, Some(&plan)).unwrap_err();
        assert!(why.contains("reads artifacts/gone"), "{why}");
    }

    #[test]
    fn what_a_test_writes_itself_needs_no_step() {
        // Each is also a build step that no author can ask for, and makes files.
        let build = format!(
            "{BUILD}[[step]]\nname = 'results'\nrun = 'true'\non = ['nightly']\n\
             artifacts = ['*.json']\n\
             [[step]]\nname = 'tools'\nrun = 'true'\non = ['main']\nartifacts = ['runner']\n"
        );
        let b = tested(&["t0"]);
        let choose = |step: &str| {
            let plan = format!("repo = 'demo'\n[[step]]\nname = 't0'\n{step}");
            let plan = Recipe::test_plan(&plan).unwrap();
            choose_in(&build, &b, Some(&plan)).map(|(added, ..)| added)
        };
        let run = "run = 'tests/script --out artifacts/results artifacts/results/a.json'\n";
        let env = "env = { OUT = 'artifacts/results' }\n";
        for own in ["$OUT/*.json", "artifacts/results/a.json"] {
            let step = format!("{run}{env}artifacts = ['{own}']\n");
            assert!(choose(&step).unwrap().is_empty());
        }
        // Without that they are read.
        let why = choose(&format!("{run}{env}")).unwrap_err();
        assert!(why.contains("step results"), "{why}");
        // So is another file in the directory.
        let step = format!("{run}{env}artifacts = ['$OUT/b.json']\n");
        let why = choose(&step).unwrap_err();
        assert!(why.contains("artifacts/results/a.json"), "{why}");

        // The paths start where the step does.
        let run = "cwd = 'artifacts/tools'\nrun = './runner --out out/a.json'\n";
        let step = format!("{run}artifacts = ['out/*.json']\n");
        assert_eq!(choose(&step).unwrap(), ["tools"]);
        let why = choose(run).unwrap_err();
        assert!(why.contains("artifacts/tools/out/a.json"), "{why}");
    }

    #[test]
    fn an_option_or_a_bare_word_in_a_directory_of_artifacts_is_no_path() {
        let build = format!(
            "{BUILD}[[step]]\nname = 'artifacts'\nrun = 'true'\non = ['main']\n\
             artifacts = ['runner']\n"
        );
        let choose = |run: &str| {
            let chosen = choose_in(&build, &tested(&["t0"]), Some(&tests(&[run])));
            chosen.map(|(added, ..)| added)
        };
        let run = "cd artifacts/artifacts && ./runner --quiet -j4 list";
        assert_eq!(choose(run).unwrap(), ["artifacts"]);
        for input in ["./lost", "--in=./lost"] {
            let why = choose(&format!("{run} {input}")).unwrap_err();
            assert!(why.contains("reads artifacts/artifacts/lost"), "{why}");
        }
    }

    #[test]
    fn a_maker_that_a_decision_leaves_out_is_refused() {
        let build = BUILD.replace(
            "run = \"true\"\non = [\"main\", \"nightly\"]",
            "run = \"true\"\non = [\"main\", \"nightly\"]\ntarget = \"musl\"",
        ) + "[[left_out]]\nwhat = \"target\"\ntarget = \"musl\"\nplatform = \"linux\"\n\
             by = \"owner\"\nwhy = \"unavailable\"\narch = \"x86_64\"\non = \"2026-12-01\"\n";
        let test = tests(&[UNPACK]);
        for (b, part) in [
            (tested(&["t0"]), "for the test step t0"),
            (manual(&["test-programs"]), "step test-programs is left out"),
        ] {
            let why = choose_in(&build, &b, Some(&test)).unwrap_err();
            assert!(why.contains("by a decision"), "{why}");
            assert!(why.contains(part), "{why}");
        }
    }

    /// `step:NAME` is a step "that must pass when it runs": main builds without it there.
    #[test]
    fn a_need_of_another_platform_is_none_here_but_a_named_step_is_refused() {
        let build = BUILD
            .replace("\"step:generate\", ", "\"step:mac\", ")
            .replace(
                "[[step]]\nname = \"test-programs\"",
                "[[step]]\nname = \"mac\"\nrun = \"true\"\nplatforms = [\"macos\"]\n\
             [[step]]\nname = \"test-programs\"",
            );
        let build = &build[..build.rfind("[[step]]").unwrap()];
        let (added, ..) = choose_in(build, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap();
        assert_eq!(added, ["test-programs"]);
        let why = choose(&manual(&["mac"]), None).unwrap_err();
        assert!(why.contains("step mac does not run on linux"), "{why}");
    }

    #[test]
    fn a_test_runs_from_what_an_earlier_named_one_unpacks() {
        let mut plan = tests(&[
            "tar -xf artifacts/test-programs/test-programs.tar.gz && cd units/demo && tests/lib",
            "cd units/demo && tests/contracts",
        ]);
        plan.steps[1].needs = vec!["step:t0".into()];
        let (added, ..) = choose(&tested(&["t1", "t0"]), Some(&plan)).unwrap();
        assert_eq!(added, ["generate", "test-programs"]);
        // The tester runs the named steps alone.
        let why = choose(&tested(&["t1"]), Some(&plan)).unwrap_err();
        for part in [
            "t1 runs units/demo/tests/contracts",
            "It needs the test step t0",
        ] {
            assert!(why.contains(part), "{why}");
        }
    }

    #[test]
    fn an_archive_serves_its_own_test_and_what_needs_that() {
        let data = "tar -xf artifacts/test-programs/test-programs.tar.gz && tests/script";
        let b = tested(&["t0", "t1"]);
        // The tester can start the second one first.
        let (added, ..) = choose(&b, Some(&tests(&[data, "tests/unit"]))).unwrap();
        assert_eq!(added, ["generate", "test-programs", "cargo-tests"]);
        // A step that names the program makes it, also beside an archive.
        let says = BUILD.replace("--no-run", "--test unit --no-run");
        let (added, ..) = choose_in(&says, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap();
        assert_eq!(added, ["generate", "test-programs", "cargo-tests"]);
        // Two that name it leave open which of them does.
        let two = format!(
            "{says}[[step]]\nname = 'again'\nparser = 'cargo'\non = ['main']\n\
             run = 'cargo build --test unit --message-format=json'\n"
        );
        let why = choose_in(&two, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap_err();
        assert!(why.contains("one of cargo-tests, again"), "{why}");
        // One that an author cannot ask for leaves the archive as the source.
        let night = says.replace(
            "parser = \"cargo\"\non = [\"main\"]",
            "parser = \"cargo\"\non = [\"nightly\"]",
        );
        let (added, ..) = choose_in(&night, &tested(&["t0"]), Some(&tests(&[UNPACK]))).unwrap();
        assert_eq!(added, ["generate", "test-programs"]);
    }

    #[test]
    fn tests_that_share_an_archive_through_many_others_cost_no_more() {
        let runs = (0..90).map(|n| if n == 0 { UNPACK } else { "tests/unit" });
        let mut plan = tests(&runs.collect::<Vec<_>>());
        for (n, step) in plan.steps.iter_mut().enumerate().skip(1) {
            let needs = (n.max(2) - 2..n).map(|need| format!("step:t{need}"));
            step.needs = needs.collect();
        }
        let names: Vec<_> = plan.steps.iter().map(|step| step.name.as_str()).collect();
        let (added, ..) = choose(&tested(&names), Some(&plan)).unwrap();
        assert_eq!(added, ["generate", "test-programs"]);
    }

    #[test]
    fn only_a_role_s_iterate_request_chooses_steps() {
        let bridge = Some("bridge.host-a");
        let both = [manual(&["fmt"]), tested(&["t0"])];
        for b in &both {
            assert!(Named::of(b, bridge).is_some());
            assert!(Named::of(b, Some("operator")).is_none());
            for purpose in ["ready", "gate", "custom", "release", "artifact"] {
                let mut other = b.clone();
                other["purpose"] = purpose.into();
                assert!(Named::of(&other, bridge).is_none(), "{purpose}");
            }
        }
        // Without a sender only the tests tell.
        assert!(Named::of(&both[0], None).is_none());
        assert!(Named::of(&both[1], None).is_some());
        let mut with = manual(&["fmt"]);
        with["test"] = both[1]["test"].clone();
        assert_eq!(Named::of(&with, None).unwrap().steps, ["fmt"]);
        // `run-build` without names lists each step: those keep to `on`.
        let all = json!({"purpose":"iterate","steps":["fmt","cargo-tests"]});
        assert!(Named::of(&all, bridge).is_none());
    }
}
