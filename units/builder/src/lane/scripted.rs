//! One checkout, its Git replies and a worker's step results, without child processes.
//! Keep the lane's real preparation, admission, driver, collection and packing paths.
use super::*;
use crate::exec::{
    ArtifactTarget, Checkout, Collected, HostError, Out, Prep, Probe, StepRun, StepSpec,
};
use std::{
    collections::BTreeSet,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const PROCESSORS: usize = 2;
pub(crate) const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TREE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const RECIPE: &str = "dddddddddddddddddddddddddddddddddddddddd";
const MAIN_RECIPE: &str = "ffffffffffffffffffffffffffffffffffffffff";
const SECOND_RECIPE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
pub(crate) const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";

pub(crate) const RESTAGED_TIP: &str = "9999999999999999999999999999999999999999";

#[derive(Default, Copy, Clone, PartialEq, Eq)]
pub(crate) enum Train {
    #[default]
    Ordinary,
    Single,
    /// A merge of HEAD onto MAIN at RESTAGED_TIP, with the same tree as HEAD.
    Staged(u64),
    Two,
    WrongFirstTree,
    Revert,
    Restaged,
}

type Run = dyn Fn(&Workspace, &StepSpec, &Path, &Cancel) -> StepRun + Send + Sync;

#[derive(Default)]
pub(crate) struct Script {
    pub before_unlock: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    pub artifact_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub recipe: String,
    pub unit: Option<&'static str>,
    pub ready_base: Option<&'static str>,
    pub main: Mutex<Option<&'static str>>,
    /// An updated recipe at MAIN, independent of the candidate's edits.
    pub main_recipe: Mutex<Option<String>>,
    pub merged_recipe: Mutex<Option<String>>,
    pub conflict: AtomicBool,
    pub merged: AtomicBool,
    pub tree: Mutex<Tree>,
    pub list: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub make: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub release: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub pack: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub free: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub freed: tokio::sync::Notify,
    pub run: Mutex<Option<Arc<Run>>>,
    pub kept: AtomicBool,
    pub superseded: AtomicBool,
    pub kept_dir: Mutex<Option<String>>,
    /// The kept command may write where tree would make a new checkout.
    pub kept_outside: AtomicBool,
    pub kit: AtomicBool,
    pub train: Mutex<Train>,
}

impl std::fmt::Debug for Script {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Script")
            .field("recipe", &self.recipe)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(crate) struct Tree {
    pub checkout: Value,
    pub makes: Vec<Value>,
    pub busy: usize,
    pub list: Option<Value>,
    /// The places removed, with `--salvage` where it was asked for.
    pub removed: Vec<String>,
    /// The opening that has the place, for a script that judges `--opening` and `--id` as
    /// tree does. `None`: each removal is carried out.
    pub place: Option<Place>,
    /// Step exit markers and tree free requests, in order.
    pub events: Vec<Value>,
    pub refuse_free: bool,
}

#[derive(Default)]
pub(crate) struct Place {
    /// `None` where no place stands.
    pub opening: Option<String>,
    /// It has work that is not on the forge.
    pub unpushed: bool,
    /// The ids of the removals so far.
    pub ids: Vec<String>,
}

impl Place {
    /// Tree's refusal of a removal, or its answer to one that it has on record.
    fn answer(&mut self, args: &[&str]) -> Option<(Option<i32>, Value)> {
        let of = |flag| args.iter().skip_while(|arg| **arg != flag).nth(1).copied();
        let id = of("--id").map(str::to_owned);
        if id.as_ref().is_some_and(|id| self.ids.contains(id)) {
            return Some((Some(0), json!({"key":args[0],"repeated":true})));
        }
        let code = match (self.opening.as_deref(), of("--opening")) {
            (None, _) => "gone",
            (Some(now), Some(ends)) if now != ends => "other-opening",
            _ if self.unpushed && !args.contains(&"--salvage") => "not-on-forge",
            _ => {
                self.opening = None;
                self.unpushed = false;
                self.ids.extend(id);
                return None;
            }
        };
        Some((Some(1), json!({"code":code,"error":code})))
    }
}

impl Script {
    pub(super) fn unit(&self) -> &str {
        self.unit.unwrap_or("demo")
    }

    pub(super) fn changed_path(&self) -> String {
        if self.kit.load(Ordering::Relaxed) {
            return "kit/change".into();
        }
        if self.unit() == crate::unit::REPOSITORY {
            return "README.md".into();
        }
        format!("units/{}/change", self.unit())
    }

    pub(super) fn command(
        &self,
        cmd: &str,
        args: &[&str],
        input: Option<Value>,
    ) -> Result<(Option<i32>, Value)> {
        if cmd == "list" {
            // The walk for the sizes can take longer than an asker waits (hgl-ai#6569).
            assert_eq!(args, ["--no-size"]);
            let wait = self.list.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
        }
        if cmd == "make" {
            let wait = self.make.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
        }
        if cmd == "free" {
            let wait = self.free.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
        }
        if cmd == "remove" {
            let wait = self.remove.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
        }
        let mut tree = self.tree.lock().unwrap();
        let value = match cmd {
            "list" => tree.list.clone().context("tree list failed")?,
            "make" | "copy" => {
                tree.makes.push(input.unwrap());
                if tree.busy > 0 {
                    tree.busy -= 1;
                    return Ok((Some(1), json!({"code":"in-use"})));
                }
                let ask = tree.makes.last().unwrap();
                let mut checkout = tree.checkout.clone();
                if cmd == "copy" {
                    ensure!(ask["purpose"] == "gate", "unexpected copy");
                    checkout["key"] = format!("{}=gate", field(&checkout, "key")?).into();
                }
                if let Some(issue) = ask["task"]["issue"]
                    .as_u64()
                    .filter(|i| *i >= FIRST_POOL_TREE)
                    && let Some((prefix, _)) = field(&checkout, "key")?.rsplit_once('=')
                {
                    checkout["key"] = format!("{prefix}={issue}").into();
                }
                if ask["merge"].is_object() && self.conflict.load(Ordering::Relaxed) {
                    return Ok((Some(1), json!({"code":"merge-conflict","error":"conflict"})));
                }
                self.merged
                    .store(ask["merge"].is_object(), Ordering::Relaxed);
                checkout
            }
            "free" => {
                let request = input.unwrap();
                let response = json!({"key":request["key"],"freed":true});
                tree.events.push(request);
                self.freed.notify_one();
                ensure!(!tree.refuse_free, "tree free failed");
                response
            }
            "remove" => {
                if let Some(answer) = tree.place.as_mut().and_then(|place| place.answer(args)) {
                    return Ok(answer);
                }
                let shown = args.iter().take_while(|arg| **arg != "--opening");
                let shown: Vec<_> = shown.copied().collect();
                tree.removed.push(shown.join(" "));
                json!({"key":args[0],"marked":true})
            }
            _ => bail!("unexpected tree {cmd}"),
        };
        Ok((Some(0), value))
    }

    pub(crate) fn pass() -> StepRun {
        StepRun {
            exit: Some(0),
            peak: Some(64 << 20),
            ended: chrono::DateTime::from_timestamp_micros(1),
            ..Default::default()
        }
    }
}

impl Executor for Script {
    fn kind(&self) -> &'static str {
        "local"
    }
    fn platform(&self) -> Platform {
        Platform::Linux
    }
    fn sdk(&self, _: &str) -> Option<String> {
        None
    }
    fn sdk_names(&self) -> Vec<String> {
        Vec::new()
    }
    fn has_tool(&self, _: &str) -> Result<bool, HostError> {
        Ok(true)
    }
    fn git(&self, src: &str, args: &[&str]) -> Result<Out, HostError> {
        let unit = self.unit();
        let dir = crate::unit::dir(unit);
        let recipe = crate::unit::path(unit, "recipe.toml");
        let recipe_suffix = format!(":{recipe}");
        let head_recipe = format!("HEAD:{recipe}");
        let head_pack = format!("HEAD:{}", crate::unit::path(unit, "pack.sh"));
        let tests = crate::unit::path(unit, "tests.toml");
        let head_tests = format!("HEAD:{tests}");
        let unit_tree = format!("040000 tree {unit}\t{dir}");
        let change = format!("A\0{}\0", self.changed_path());
        let train = *self.train.lock().unwrap();
        let merged_recipe = self.merged_recipe.lock().unwrap().clone();
        let changed = self.merged.load(Ordering::Relaxed) && merged_recipe.is_some();
        let tip = if matches!(train, Train::Restaged | Train::Staged(_)) || changed {
            RESTAGED_TIP
        } else {
            HEAD
        };
        const FIRST_TREE: &str = "4444444444444444444444444444444444444444";
        const SECOND_TREE: &str = "5555555555555555555555555555555555555555";
        const SECOND_MERGE: &str = "6666666666666666666666666666666666666666";
        const UNDO: &str = "7777777777777777777777777777777777777777";
        const FIRST_MERGE: &str = "1111111111111111111111111111111111111111";
        const ONE: &str = "2222222222222222222222222222222222222222";
        const TWO: &str = "3333333333333333333333333333333333333333";
        let file;
        let text = match args {
            [
                "--no-replace-objects",
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "--name-only",
                "-z",
                _,
                HEAD,
            ] => {
                return Ok(Out {
                    code: Some(1),
                    stdout: format!("{TREE}\0z\0a file\0z\0"),
                    ..Default::default()
                });
            }
            ["show", "HEAD:units/release/release.toml"] => {
                if let Some(wait) = self.release.lock().unwrap().take() {
                    wait();
                }
                ""
            }
            [
                "show",
                "-s",
                "--no-show-signature",
                "--format=%H %T",
                "HEAD",
                "--",
            ] => &format!("{tip} {TREE}"),
            ["rev-parse", "HEAD"] | ["log", ..] => tip,
            ["--no-replace-objects", "show", "--no-patch", .., at, "--"] => match (*at, train) {
                (_, Train::Ordinary) => &format!("{TREE}\0{MAIN}\0ordinary"),
                (RESTAGED_TIP, Train::Staged(pr)) => {
                    &format!("{TREE}\0{MAIN} {HEAD}\0Batch: merge #{pr} at {HEAD}")
                }
                (HEAD, Train::Single) => {
                    &format!("{TREE}\0{MAIN} {ONE}\0Batch: merge #12 at {ONE}")
                }
                (FIRST_MERGE, _) => {
                    &format!("{FIRST_TREE}\0{MAIN} {ONE}\0Batch: merge #11 at {ONE}")
                }
                (SECOND_MERGE, Train::Revert) => {
                    &format!("{SECOND_TREE}\0{FIRST_MERGE} {TWO}\0Batch: merge #13 at {TWO}")
                }
                (HEAD, Train::Revert) => {
                    &format!("{TREE}\0{SECOND_MERGE} {UNDO}\0Batch: merge #12 at {UNDO}")
                }
                (at, _) if at == tip => {
                    &format!("{TREE}\0{FIRST_MERGE} {TWO}\0Batch: merge #12 at {TWO}")
                }
                _ => panic!("unexpected train commit {at}"),
            },
            [
                "--no-replace-objects",
                attr,
                "merge-tree",
                "--write-tree",
                "--no-messages",
                parent,
                member,
            ] => {
                assert_eq!(*attr, format!("--attr-source={parent}"));
                match (*parent, *member, train) {
                    (MAIN, HEAD, Train::Staged(_)) => TREE,
                    (MAIN, ONE, Train::Single | Train::WrongFirstTree) => TREE,
                    (MAIN, ONE, _) => FIRST_TREE,
                    (FIRST_MERGE, TWO, Train::Revert) => SECOND_TREE,
                    (FIRST_MERGE, TWO, _) | (SECOND_MERGE, UNDO, Train::Revert) => TREE,
                    _ => panic!("unexpected train parents {parent} {member}"),
                }
            }
            [
                "--no-replace-objects",
                "merge-base",
                "--all",
                SECOND_MERGE,
                UNDO,
            ] => FIRST_MERGE,
            ["--no-replace-objects", "diff-tree", .., FIRST_MERGE, UNDO]
            | ["--no-replace-objects", "diff-tree", .., SECOND_MERGE, TREE] => {
                "D\0units/demo/change\0"
            }
            [
                "--no-replace-objects",
                "diff-tree",
                ..,
                FIRST_MERGE,
                TREE | SECOND_TREE,
            ]
            | ["--no-replace-objects", "diff-tree", .., MAIN, TWO] => "A\0units/second/change\0",
            ["--no-replace-objects", "diff-tree", .., MAIN, TREE] => match train {
                Train::Revert => "A\0units/second/change\0",
                Train::Ordinary | Train::Single | Train::Staged(_) => &change,
                _ => "A\0units/demo/change\0A\0units/second/change\0",
            },
            ["rev-parse", "HEAD^{tree}"] | ["--no-replace-objects", "write-tree"] => TREE,
            ["rev-parse", "origin/main"] => self.main.lock().unwrap().unwrap_or(MAIN),
            [
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "HEAD^{commit}",
            ] => tip,
            [
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                _,
                HEAD | RESTAGED_TIP,
            ] => "",
            ["--no-replace-objects", "merge-base", ..] => self.ready_base.unwrap_or(MAIN),
            ["--no-replace-objects", "--no-literal-pathspecs", "diff", ..] => "",
            ["merge-base", "--is-ancestor", MAIN, HEAD]
                if self.ready_base.is_some_and(|base| base != MAIN) =>
            {
                return Ok(Out {
                    code: Some(1),
                    ..Default::default()
                });
            }
            [
                "--no-replace-objects",
                "merge-tree",
                "--write-tree",
                "--no-messages",
                _,
                HEAD | RESTAGED_TIP,
            ] => TREE,
            ["rev-parse", path] if path.ends_with(":units/second/recipe.toml") => SECOND_RECIPE,
            ["cat-file", "blob", SECOND_RECIPE] | ["show", "HEAD:units/second/recipe.toml"] => {
                &self.recipe.replace("unit='demo'", "unit='second'")
            }
            ["--literal-pathspecs", "ls-tree", _, "--", "units/second"] => {
                "040000 tree second\tunits/second"
            }
            ["rev-parse", path] if path.ends_with(&recipe_suffix) => {
                if path.strip_suffix(&recipe_suffix) == Some(MAIN)
                    && self.main_recipe.lock().unwrap().is_some()
                {
                    MAIN_RECIPE
                } else {
                    RECIPE
                }
            }
            ["cat-file", "blob", MAIN_RECIPE] => &self.main_recipe.lock().unwrap().clone().unwrap(),
            ["cat-file", "blob", RECIPE] => &self.recipe,
            ["show", path] if *path == head_recipe && changed => merged_recipe.as_deref().unwrap(),
            ["show", path] if *path == head_recipe => &self.recipe,
            ["ls-tree", "HEAD", "--", path] if *path == tests => {
                if Path::new(src).join(&tests).is_file() {
                    "tests"
                } else {
                    ""
                }
            }
            ["cat-file", "blob", path] if *path == head_tests => {
                file = fs::read_to_string(Path::new(src).join(&tests))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &file
            }
            ["show", path]
                if [head_tests.as_str(), &head_pack, "HEAD:tests.toml"].contains(path) =>
            {
                file = fs::read_to_string(Path::new(src).join(path.trim_start_matches("HEAD:")))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &file
            }
            ["--literal-pathspecs", "ls-tree", _, "--", path] if *path == dir => &unit_tree,
            ["--no-replace-objects", "diff-tree", ..] => &change,
            ["ls-tree", "-r", "HEAD", "--", tests, ..] => {
                let wait = self.pack.lock().unwrap().take();
                if let Some(wait) = wait {
                    wait();
                }
                &format!("100644 blob tests\t{tests}")
            }
            ["fetch" | "merge-base", ..]
            | [
                "--no-replace-objects",
                "--no-optional-locks",
                "status" | "submodule",
                ..,
            ]
            | ["--literal-pathspecs", "ls-tree", "-r" | "-z", ..]
            | ["ls-tree", "HEAD", "--", "kit"] => "",
            _ => return Err(HostError::Failed(format!("unexpected git {args:?}"))),
        };
        Ok(Out {
            ok: true,
            code: Some(0),
            stdout: text.into(),
            stderr: String::new(),
        })
    }
    fn prepare(&self, _: &Checkout) -> Result<Workspace, Prep> {
        unreachable!()
    }
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        fs::write(log, []).unwrap();
        if !step.name.starts_with("checks-") && !step.name.ends_with("@verify") {
            let run = self.run.lock().unwrap().clone();
            if let Some(run) = run {
                return run(ws, step, log, cancel);
            }
        }
        Self::pass()
    }
    fn collect(
        &self,
        ws: &Workspace,
        cwd: &str,
        patterns: &[String],
        env: &[(String, String)],
        target: ArtifactTarget<'_>,
        cancel: &Cancel,
    ) -> Collected {
        // Only the no-follow file walk, with the driver's attempt and byte budgets.
        Local::new(
            ws.tmp.clone().into(),
            Default::default(),
            Default::default(),
        )
        .collect(ws, cwd, patterns, env, target, cancel)
    }
    fn cleanup(&self, _: &Workspace) -> Result<(), HostError> {
        Ok(())
    }
    fn unsettled(&self) -> bool {
        self.kept.load(Ordering::Relaxed)
    }
    fn superseded(&self) -> bool {
        self.superseded.load(Ordering::Relaxed)
    }
    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        let kept = self.kept_dir.lock().unwrap();
        if self.unsettled() && (dir.is_none() || kept.is_none() || kept.as_deref() == dir) {
            return Err(HostError::Failed("command still running".into()));
        }
        Ok(())
    }
    fn settle_outside(&self, _: &[String]) -> Result<(), HostError> {
        if self.unsettled() && self.kept_outside.load(Ordering::Relaxed) {
            return Err(HostError::Failed("command still running".into()));
        }
        Ok(())
    }
    fn clean_all(&self, _: &BTreeSet<String>) -> Result<(), HostError> {
        Ok(())
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        Ok(Vec::new())
    }
    fn cargo_cache_path(&self, _: &str) -> String {
        unreachable!()
    }
    fn cargo_cache_size(&self, _: &str) -> Result<u64, HostError> {
        unreachable!()
    }
    fn remove_cargo_cache(&self, _: &str) -> Result<(), HostError> {
        unreachable!()
    }
    fn probe(&self, _: &[String]) -> Result<Probe, HostError> {
        Ok(Probe::default())
    }
    fn shell(&self, _: &Workspace, _: &[(String, String)]) -> std::io::Result<i32> {
        unreachable!()
    }
}
