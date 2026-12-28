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
const SECOND_RECIPE: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
pub(crate) const MAIN: &str = "cccccccccccccccccccccccccccccccccccccccc";

type Run = dyn Fn(&Workspace, &StepSpec, &Path, &Cancel) -> StepRun + Send + Sync;

#[derive(Default)]
pub(crate) struct Script {
    pub recipe: String,
    pub unit: Option<&'static str>,
    pub ready_base: Option<&'static str>,
    pub main: Mutex<Option<&'static str>>,
    pub tree: Mutex<Tree>,
    pub make: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub release: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub pack: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub free: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub freed: tokio::sync::Notify,
    pub run: Mutex<Option<Arc<Run>>>,
    pub kept: AtomicBool,
    pub kept_dir: Mutex<Option<String>>,
    pub kit: AtomicBool,
    pub train: AtomicBool,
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
    pub removed: Vec<String>,
    /// Step exit markers and tree free requests, in order.
    pub events: Vec<Value>,
    pub refuse_free: bool,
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
            "make" => {
                tree.makes.push(input.unwrap());
                if tree.busy > 0 {
                    tree.busy -= 1;
                    return Ok((Some(1), json!({"code":"in-use"})));
                }
                tree.checkout.clone()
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
                tree.removed.push(args.join(" "));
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
        let unit_tree = format!("040000 tree {unit}\t{dir}");
        let change = format!("A\0{}\0", self.changed_path());
        let train = self.train.load(Ordering::Relaxed);
        const FIRST_MERGE: &str = "1111111111111111111111111111111111111111";
        const ONE: &str = "2222222222222222222222222222222222222222";
        const TWO: &str = "3333333333333333333333333333333333333333";
        let tests;
        let text = match args {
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
            ] => &format!("{HEAD} {TREE}"),
            ["rev-parse", "HEAD"] | ["log", ..] => HEAD,
            ["--no-replace-objects", "show", "--no-patch", .., HEAD, "--"] if train => {
                &format!("{TREE}\0{FIRST_MERGE} {TWO}\0Batch: merge #12 at {TWO}")
            }
            [
                "--no-replace-objects",
                "show",
                "--no-patch",
                ..,
                FIRST_MERGE,
                "--",
            ] if train => &format!("{TREE}\0{MAIN} {ONE}\0Batch: merge #11 at {ONE}"),
            ["--no-replace-objects", "show", "--no-patch", ..] => {
                &format!("{TREE}\0{MAIN}\0ordinary")
            }
            [
                "--no-replace-objects",
                attr,
                "merge-tree",
                "--write-tree",
                "--no-messages",
                parent,
                ONE | TWO,
            ] if train => {
                assert_eq!(*attr, format!("--attr-source={parent}"));
                TREE
            }
            ["--no-replace-objects", "diff-tree", .., FIRST_MERGE, TREE]
            | ["--no-replace-objects", "diff-tree", .., MAIN, TWO]
                if train =>
            {
                "A\0units/second/change\0"
            }
            ["rev-parse", "HEAD^{tree}"] | ["--no-replace-objects", "write-tree"] => TREE,
            ["rev-parse", "origin/main"] => self.main.lock().unwrap().unwrap_or(MAIN),
            [
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "HEAD^{commit}",
            ] => HEAD,
            [
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                _,
                HEAD,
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
                HEAD,
            ] => TREE,
            ["rev-parse", path] if path.ends_with(":units/second/recipe.toml") => SECOND_RECIPE,
            ["cat-file", "blob", SECOND_RECIPE] | ["show", "HEAD:units/second/recipe.toml"] => {
                &self.recipe.replace("unit='demo'", "unit='second'")
            }
            ["--literal-pathspecs", "ls-tree", _, "--", "units/second"] => {
                "040000 tree second\tunits/second"
            }
            ["rev-parse", path] if path.ends_with(&recipe_suffix) => RECIPE,
            ["cat-file", "blob", RECIPE] => &self.recipe,
            ["show", path] if *path == head_recipe => &self.recipe,
            ["show", "HEAD:tests.toml"] => {
                tests = fs::read_to_string(Path::new(src).join("tests.toml"))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &tests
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
    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        let kept = self.kept_dir.lock().unwrap();
        if self.unsettled() && (dir.is_none() || kept.is_none() || kept.as_deref() == dir) {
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
