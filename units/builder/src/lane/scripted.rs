//! One checkout, its Git replies and a worker's step results, without child processes.
//! Keep the lane's real preparation, admission, driver, collection and packing paths.
use super::*;
use crate::exec::{
    ArtifactTarget, Checkout, Collected, HostError, Lines, Out, Prep, Probe, RawOut, StepRun,
    StepSpec,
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

const FIRST_TREE: &str = "4444444444444444444444444444444444444444";
const SECOND_TREE: &str = "5555555555555555555555555555555555555555";
const SECOND_MERGE: &str = "6666666666666666666666666666666666666666";
const UNDO: &str = "7777777777777777777777777777777777777777";
const FIRST_MERGE: &str = "1111111111111111111111111111111111111111";
const ONE: &str = "2222222222222222222222222222222222222222";
const TWO: &str = "3333333333333333333333333333333333333333";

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
    /// So many members, of `demo` and `second` in turn, with the last one at RESTAGED_TIP.
    Members(u64),
}

/// The commit that merges member `i` of `n`, and its tree and head. Member 0 is the base.
fn member(i: u64, n: u64) -> [String; 3] {
    let id = |kind: u64| format!("{:040x}", (kind << 16) + i);
    match i {
        0 => [MAIN.into(), id(3), MAIN.into()],
        _ if i == n => [RESTAGED_TIP.into(), TREE.into(), id(2)],
        _ => [id(1), id(3), id(2)],
    }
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
    /// Place `unit` under `libs/<unit>` instead of `units/<unit>`.
    pub is_lib: bool,
    /// Omit `unit` from `MAIN` so `planned_by_main` uses its reviewed plan.
    pub not_on_main: bool,
    /// Optional `libs/<name>/lib.toml` texts by repository path, for library gate tests.
    pub lib_manifests: Mutex<BTreeMap<String, String>>,
    /// Optional diff-tree output overriding the default single-file change.
    pub diff_override: Mutex<Option<String>>,
    /// Optional `areas` returned by `checks change`, overriding the default.
    pub areas_override: Mutex<Option<Vec<String>>>,
    /// Optional reviewed plan files (relative path -> blob text) for a first unit/library.
    pub plan_files: Mutex<BTreeMap<String, String>>,
    /// Optional candidate files (relative path -> blob text) under `unit`'s directory at HEAD.
    pub head_files: Mutex<BTreeMap<String, String>>,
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
    /// The health of the installed checks program.
    pub health: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub pack: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub free: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub freed: tokio::sync::Notify,
    pub run: Mutex<Option<Arc<Run>>>,
    pub merge_repos: Mutex<Vec<String>>,
    pub kept: AtomicBool,
    pub superseded: AtomicBool,
    pub kept_dir: Mutex<Option<String>>,
    /// The kept command may write where tree would make a new checkout.
    pub kept_outside: AtomicBool,
    pub kit: AtomicBool,
    pub train: Mutex<Train>,
    /// Before the changes of a train's members are read.
    pub members: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Before a Rust seed would change the times of the sources.
    pub seeding: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The commits that the clone does not have.
    pub gone: Mutex<Vec<String>>,
    /// The output directories whose builds share no download.
    pub apart: Mutex<Vec<String>>,
    /// Each process that the lane asked for: a Git command, or `checks`.
    pub asked: Mutex<Vec<String>>,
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
    /// The tree, the parents and the subject of a commit.
    fn commit(&self, at: &str) -> [String; 3] {
        let batch = |tree: &str, parent: &str, pr: u64, head: &str| {
            let subject = format!("Batch: merge #{pr} at {head}");
            [tree.into(), format!("{parent} {head}"), subject]
        };
        match (at, *self.train.lock().unwrap()) {
            (_, Train::Members(n)) => {
                let i = (1..=n).find(|i| member(*i, n)[0] == at);
                let i = i.unwrap_or_else(|| panic!("unexpected train commit {at}"));
                let [_, tree, head] = member(i, n);
                batch(&tree, &member(i - 1, n)[0], 12 + n - i, &head)
            }
            (_, Train::Ordinary) => [TREE.into(), MAIN.into(), "ordinary".into()],
            (RESTAGED_TIP, Train::Staged(pr)) => batch(TREE, MAIN, pr, HEAD),
            (HEAD, Train::Single) => batch(TREE, MAIN, 12, ONE),
            (FIRST_MERGE, _) => batch(FIRST_TREE, MAIN, 11, ONE),
            (SECOND_MERGE, Train::Revert) => batch(SECOND_TREE, FIRST_MERGE, 13, TWO),
            (HEAD, Train::Revert) => batch(TREE, SECOND_MERGE, 12, UNDO),
            (HEAD | RESTAGED_TIP, _) => batch(TREE, FIRST_MERGE, 12, TWO),
            _ => panic!("unexpected train commit {at}"),
        }
    }

    /// The first parents from `tip` back to MAIN.
    fn first_parents(&self, tip: &str) -> Vec<(String, [String; 3])> {
        let mut all = Vec::new();
        let mut at = tip.to_owned();
        while at != MAIN {
            let commit = self.commit(&at);
            let parent = commit[1].split(' ').next().unwrap().to_owned();
            all.push((std::mem::replace(&mut at, parent), commit));
        }
        all
    }

    /// What a member of [`Train::Members`] changes, by its head or its merge: each one also
    /// the attributes of its unit.
    fn member_change(&self, to: &str) -> Option<String> {
        let Train::Members(n) = *self.train.lock().unwrap() else {
            return None;
        };
        let i = (1..=n).find(|i| member(*i, n).iter().any(|id| id == to))?;
        let unit = if i % 2 == 1 { "demo" } else { "second" };
        let paths = [".gitattributes", "change"];
        Some(
            paths
                .map(|path| format!("M\0units/{unit}/{path}\0"))
                .concat(),
        )
    }

    fn merged(&self, parent: &str, head: &str) -> String {
        let train = *self.train.lock().unwrap();
        let tree = match (parent, head, train) {
            (_, _, Train::Members(n)) => {
                let i = (1..=n).find(|i| member(*i, n)[2] == head).unwrap();
                assert_eq!(parent, member(i - 1, n)[0]);
                return member(i, n)[1].clone();
            }
            (MAIN, HEAD, Train::Staged(_)) => TREE,
            (MAIN, ONE, Train::Single | Train::WrongFirstTree) => TREE,
            (MAIN, ONE, _) => FIRST_TREE,
            (FIRST_MERGE, TWO, Train::Revert) => SECOND_TREE,
            (FIRST_MERGE, TWO, _) | (SECOND_MERGE, UNDO, Train::Revert) => TREE,
            _ => panic!("unexpected train parents {parent} {head}"),
        };
        tree.into()
    }

    /// As one process of `checks` answers them.
    pub(super) fn checks_changes(&self, requests: &[&Value]) -> Vec<(Option<i32>, Value)> {
        self.asked.lock().unwrap().push("checks change".into());
        if let Some(areas) = self.areas_override.lock().unwrap().clone() {
            return requests
                .iter()
                .map(|_| (Some(0), json!({"areas":areas,"findings":[]})))
                .collect();
        }
        let areas = requests.iter().map(|request| {
            if request["tree"]["units/second/change"] == "after" {
                return "units/second".into();
            }
            assert!(
                request["tree"][self.changed_path()] == "after"
                    || request["base"][self.changed_path()] == "before"
            );
            if request["tree"]["kit/change"] == "after" {
                return "kit".into();
            }
            if self.unit() == crate::unit::REPOSITORY {
                return "other".into();
            }
            self.unit_dir()
        });
        let found = areas.map(|area: String| json!({"areas":[area],"findings":[]}));
        found.map(|result| (Some(0), result)).collect()
    }

    pub(super) fn unit(&self) -> &str {
        self.unit.unwrap_or("demo")
    }

    pub(super) fn unit_dir(&self) -> String {
        if self.is_lib {
            crate::unit::lib_dir(self.unit())
        } else {
            crate::unit::dir(self.unit())
        }
    }

    pub(super) fn changed_path(&self) -> String {
        if self.kit.load(Ordering::Relaxed) {
            return "kit/change".into();
        }
        if self.unit() == crate::unit::REPOSITORY {
            return "README.md".into();
        }
        crate::unit::path_in(&self.unit_dir(), "change")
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

impl Script {
    /// The commit that a checkout has.
    fn tip(&self) -> &'static str {
        let train = *self.train.lock().unwrap();
        let changed =
            self.merged.load(Ordering::Relaxed) && self.merged_recipe.lock().unwrap().is_some();
        match train {
            Train::Restaged | Train::Staged(_) | Train::Members(_) => RESTAGED_TIP,
            _ if changed => RESTAGED_TIP,
            _ => HEAD,
        }
    }

    /// What Git prints for `args`.
    fn answer(&self, src: &str, args: &[&str]) -> Result<Out, HostError> {
        let unit = self.unit();
        let dir = self.unit_dir();
        let plan = crate::unit::plan(crate::unit::HOME, unit);
        let recipe = crate::unit::path_in(&dir, "recipe.toml");
        let recipe_suffix = format!(":{recipe}");
        let head_recipe = format!("HEAD:{recipe}");
        let head_pack = format!("HEAD:{}", crate::unit::path_in(&dir, "pack.sh"));
        let tests = crate::unit::path_in(&dir, "tests.toml");
        let head_tests = format!("HEAD:{tests}");
        let unit_tree = format!("040000 tree {unit}\t{dir}");
        let change = self
            .diff_override
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| format!("A\0{}\0", self.changed_path()));
        let train = *self.train.lock().unwrap();
        let merged_recipe = self.merged_recipe.lock().unwrap().clone();
        let changed = self.merged.load(Ordering::Relaxed) && merged_recipe.is_some();
        let tip = self.tip();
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
            ["cat-file", "-e", commit] => {
                let gone = self.gone.lock().unwrap().iter().any(|c| c == commit);
                return Ok(Out {
                    ok: !gone,
                    code: Some(gone.into()),
                    ..Default::default()
                });
            }
            ["rev-list", "--count", _] => "1",
            ["log", .., "--format=%H %ct", "-1", HEAD, "--", "kit"] => {
                &format!("{MAIN} 1797413412")
            }
            ["rev-parse", "HEAD"] | ["log", ..] => tip,
            ["--no-replace-objects", "show", "--no-patch", .., at, "--"] => {
                &self.commit(at).join("\0")
            }
            ["--no-replace-objects", "log", "-z", .., range, "--"] => {
                let (_, tip) = range.split_once("..").unwrap();
                let all = self.first_parents(tip).into_iter();
                let all = all.map(|(id, commit)| format!("{id}\0{}\0", commit.join("\0")));
                &all.collect::<String>()
            }
            ["--no-replace-objects", "rev-parse", pair] if pair.contains("...") => {
                let (parent, head) = pair.split_once("...").unwrap();
                let start = match (parent, head) {
                    (SECOND_MERGE, UNDO) => FIRST_MERGE,
                    _ => self.ready_base.unwrap_or(MAIN),
                };
                &format!("{head}\n{parent}\n^{start}\n")
            }
            [
                "--no-replace-objects",
                attributes,
                "merge-tree",
                "--write-tree",
                "--no-messages",
                parent,
                head,
            ] => {
                assert_eq!(*attributes, format!("--attr-source={parent}"));
                &format!("{}\n", self.merged(parent, head))
            }
            ["--no-replace-objects", "diff-tree", .., to] if self.member_change(to).is_some() => {
                &self.member_change(to).unwrap()
            }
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
            ["--literal-pathspecs", "ls-tree", _, "--", "units/second"]
            | [
                "--literal-pathspecs",
                "ls-tree",
                _,
                "--",
                "units/second",
                "libs/second",
            ] => "040000 tree second\tunits/second",
            ["cat-file", "blob", spec]
                if spec.contains(":libs/") && spec.ends_with("/lib.toml") =>
            {
                let (_, path) = spec.split_once(':').unwrap();
                if let Some(body) = self.lib_manifests.lock().unwrap().get(path).cloned() {
                    file = body;
                    &file
                } else {
                    return Ok(Out {
                        ok: false,
                        code: Some(128),
                        ..Default::default()
                    });
                }
            }
            ["cat-file", "blob", oid] if oid.starts_with("plan-file:") => {
                let key = oid.strip_prefix("plan-file:").unwrap();
                file = self
                    .plan_files
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .ok_or_else(|| HostError::Failed(format!("missing plan blob {key}")))?;
                &file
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
            ["show", path] if *path == head_recipe || path.ends_with(&recipe_suffix) => {
                &self.recipe
            }
            ["ls-tree", "HEAD", "--", path] if *path == tests => {
                if Path::new(src).join(&tests).is_file() {
                    "tests"
                } else {
                    ""
                }
            }
            ["cat-file", "blob", path] if [head_tests.as_str(), &head_pack].contains(path) => {
                file = fs::read_to_string(Path::new(src).join(path.trim_start_matches("HEAD:")))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &file
            }
            ["show", path]
                if [head_tests.as_str(), "HEAD:tests.toml"].contains(path)
                    || path.ends_with(&format!(":{tests}")) =>
            {
                let rel = path.split_once(':').map_or(*path, |(_, rel)| rel);
                file = fs::read_to_string(Path::new(src).join(rel))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &file
            }
            ["--literal-pathspecs", "ls-tree", "-z", rev, "--", path]
                if *rev != "HEAD" && Path::new(src).join(path).is_file() =>
            {
                file = format!("100755 blob tracked\t{path}\0");
                &file
            }
            ["--literal-pathspecs", "ls-tree", rev, "--", u, l] if *u == dir || *l == dir => {
                if *rev == MAIN && self.not_on_main {
                    ""
                } else {
                    &unit_tree
                }
            }
            ["--literal-pathspecs", "ls-tree", rev, "--", path] if *path == dir => {
                if *rev == MAIN && self.not_on_main {
                    ""
                } else {
                    &unit_tree
                }
            }
            ["--literal-pathspecs", "ls-tree", _, "--", u, l]
                if u.starts_with("units/") && l.starts_with("libs/") =>
            {
                ""
            }
            ["--literal-pathspecs", "ls-tree", _, "--", path] if path.starts_with("units/") => "",
            // A path in a directory that is named too: Git lists what the directory holds, and
            // not the directory.
            ["ls-tree", "HEAD", "--", "kit", path] if path.starts_with("kit/") => {
                "100644 blob manifest\tkit/Cargo.toml\n040000 tree sources\tkit/src"
            }
            ["ls-tree", "HEAD", "--", "kit", path] => {
                if Path::new(src).join(path).is_file() {
                    &format!("040000 tree kit\tkit\n100644 blob integration\t{path}")
                } else {
                    "040000 tree kit\tkit"
                }
            }
            ["ls-tree", "HEAD", "--", "kit"] => "040000 tree kit\tkit",
            // The reviewed plan of the kit, the contracts, or a first unit/library.
            [
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                MAIN,
                "--",
                path,
            ] if *path == plan => {
                let custom = self.plan_files.lock().unwrap();
                if !custom.is_empty() {
                    file = custom
                        .keys()
                        .map(|k| format!("100644 blob plan-file:{k}\t{path}/{k}\0"))
                        .collect();
                    &file
                } else {
                    file = format!(
                        "100644 blob plan-recipe\t{path}/recipe.toml\0100644 blob plan-tests\t{path}/tests.toml\0"
                    );
                    &file
                }
            }
            [
                "--literal-pathspecs",
                "ls-tree",
                "-r",
                "-z",
                "HEAD",
                "--",
                path,
            ] if *path == dir && !self.head_files.lock().unwrap().is_empty() => {
                let custom = self.head_files.lock().unwrap();
                let plan_custom = self.plan_files.lock().unwrap();
                file = custom
                    .iter()
                    .map(|(k, v)| {
                        let oid = if plan_custom.get(k) == Some(v) {
                            format!("plan-file:{k}")
                        } else {
                            format!("head-file:{k}")
                        };
                        format!("100644 blob {oid}\t{path}/{k}\0")
                    })
                    .collect();
                &file
            }
            ["rev-parse", path] if path.strip_prefix(MAIN) == Some(&format!(":{plan}")) => "plan",
            ["cat-file", "blob", "plan-recipe"] => &self.recipe,
            ["cat-file", "blob", "plan-tests"] => {
                file = fs::read_to_string(Path::new(src).join(&dir).join("tests.toml"))
                    .map_err(|error| HostError::Failed(error.to_string()))?;
                &file
            }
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
            | ["--literal-pathspecs", "ls-tree", "-r" | "-z", ..] => "",
            _ => return Err(HostError::Failed(format!("unexpected git {args:?}"))),
        };
        Ok(Out {
            ok: true,
            code: Some(0),
            stdout: text.into(),
            stderr: String::new(),
        })
    }
}

impl Executor for Script {
    fn rust_seed(
        &self,
        _: &Workspace,
        _: &str,
        _: Option<&str>,
        _: u32,
        _: &Cancel,
    ) -> Result<Option<crate::exec::RustSeed>, HostError> {
        if let Some(seen) = self.seeding.lock().unwrap().take() {
            seen();
        }
        Ok(None)
    }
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
        self.asked.lock().unwrap().push(args.join(" "));
        self.answer(src, args)
    }
    fn merge_trees(
        &self,
        src: &str,
        repo: &str,
        merges: &[(&str, &str)],
    ) -> Result<Out, HostError> {
        self.merge_repos.lock().unwrap().push(repo.to_owned());
        self.git_input(
            src,
            crate::exec::MERGES,
            Lines::Each(&crate::exec::merge_lines(merges)),
        )
    }
    fn git_bytes(&self, src: &str, args: &[&str]) -> Result<RawOut, HostError> {
        self.asked.lock().unwrap().push(args.join(" "));
        let dir = self.unit_dir();
        let head_tests = format!("HEAD:{}", crate::unit::path_in(&dir, "tests.toml"));
        let head_pack = format!("HEAD:{}", crate::unit::path_in(&dir, "pack.sh"));
        if let ["cat-file", "blob", path] = args
            && [head_tests.as_str(), head_pack.as_str()].contains(path)
        {
            let stdout = fs::read(Path::new(src).join(path.trim_start_matches("HEAD:")))
                .map_err(|error| HostError::Failed(error.to_string()))?;
            return Ok(RawOut {
                ok: true,
                code: Some(0),
                stdout,
                stderr: String::new(),
            });
        }
        Err(HostError::Failed(format!("unexpected raw git {args:?}")))
    }
    fn git_input(&self, src: &str, args: &[&str], lines: Lines<'_>) -> Result<Out, HostError> {
        self.asked.lock().unwrap().push(args.join(" "));
        if args.contains(&"diff-tree") {
            let wait = self.members.lock().unwrap().take();
            if let Some(wait) = wait {
                wait();
            }
        }
        let mut stdout = String::new();
        for line in lines.text().lines() {
            stdout += &match (lines, args) {
                (Lines::Each(_), _) => {
                    let args: Vec<_> = args.iter().copied().chain(line.split(' ')).collect();
                    self.answer(src, &args)?.stdout
                }
                (_, [_, "diff-tree", .., "--stdin", "--always"]) => {
                    let (first, second) = line.split_once(' ').unwrap();
                    // The tree of a merge, and a member's head as it is.
                    let merges = self.first_parents(self.tip());
                    let merge = merges.iter().find(|(id, _)| id == first);
                    let to = merge.map_or(first, |(_, commit)| &commit[0]);
                    let diff = ["--no-replace-objects", "diff-tree", "-r", second, to];
                    format!("{first}\0{}", self.answer(src, &diff)?.stdout)
                }
                _ => panic!("unexpected input of git {args:?}"),
            };
        }
        Ok(Out {
            ok: true,
            code: Some(0),
            stdout,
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
    fn keep_apart(&self, ws: &Workspace) -> Result<(), HostError> {
        self.apart.lock().unwrap().push(ws.build.clone());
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
