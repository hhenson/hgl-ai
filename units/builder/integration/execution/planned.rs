//! hgl-ai#3595: a gate or Ready build of a whole repository chooses its steps by one plan.
use super::*;
use crate::exec::{
    ArtifactTarget, BuildRoots, CargoPaths, Checkout, Collected, Executor, HostError,
};
use crate::exec::{
    Lines, Out, Prep, Probe, RawOut, StepRun, StepSpec, Workspace, launch::Launcher,
};

const FOURTH: &str = "20261218-163500-4c2a22";
const FIFTH: &str = "20261218-163500-4c2a23";
const RAN: &str = "run='echo $0 >> $HGL_AI_BUILD_DIR/ran'";

/// Wraps an executor so a named Git subcommand returns a scripted error. How it launches
/// and settles commands stays the inner one's: the trait's defaults are a proxy's, with
/// which no local build gets a checkout (hgl-ai#6098).
struct FailGit {
    inner: Arc<dyn Executor>,
    on: &'static str,
    outcome: Option<(i32, &'static str)>,
}

impl FailGit {
    fn injected(&self, args: &[&str]) -> Option<Result<RawOut, HostError>> {
        args.contains(&self.on).then(|| match self.outcome {
            Some((code, stderr)) => Ok(RawOut {
                ok: false,
                code: Some(code),
                stdout: Vec::new(),
                stderr: stderr.into(),
            }),
            None => Err(HostError::Failed("git failed".into())),
        })
    }
}

impl Executor for FailGit {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }
    fn build_roots(&self) -> Option<BuildRoots> {
        self.inner.build_roots()
    }
    fn unit_launcher(&self) -> Option<&Launcher> {
        self.inner.unit_launcher()
    }
    fn settle_tree(&self) -> Result<(), HostError> {
        self.inner.settle_tree()
    }
    fn unsettled(&self) -> bool {
        self.inner.unsettled()
    }
    fn kept_changes(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        self.inner.kept_changes()
    }
    fn keeps(&self, nonce: &str) -> Result<bool, HostError> {
        self.inner.keeps(nonce)
    }
    fn set_aside(&self, nonce: &str) -> Result<(), HostError> {
        self.inner.set_aside(nonce)
    }
    fn platform(&self) -> Platform {
        self.inner.platform()
    }
    fn sdk(&self, name: &str) -> Option<String> {
        self.inner.sdk(name)
    }
    fn sdk_names(&self) -> Vec<String> {
        self.inner.sdk_names()
    }
    fn has_tool(&self, tool: &str) -> Result<bool, HostError> {
        self.inner.has_tool(tool)
    }
    fn git(&self, cwd: &str, args: &[&str]) -> Result<Out, HostError> {
        match self.injected(args) {
            Some(result) => result.map(Out::from),
            None => self.inner.git(cwd, args),
        }
    }
    fn git_bytes(&self, cwd: &str, args: &[&str]) -> Result<RawOut, HostError> {
        match self.injected(args) {
            Some(result) => result,
            None => self.inner.git_bytes(cwd, args),
        }
    }
    fn index_tree(&self, src: &str, repo: &str) -> Result<Out, HostError> {
        self.inner.index_tree(src, repo)
    }
    fn merge_tree(&self, src: &str, repo: &str, start: &str, head: &str) -> Result<Out, HostError> {
        self.inner.merge_tree(src, repo, start, head)
    }
    fn git_input(&self, cwd: &str, args: &[&str], lines: Lines<'_>) -> Result<Out, HostError> {
        self.inner.git_input(cwd, args, lines)
    }
    fn merge_trees(
        &self,
        src: &str,
        repo: &str,
        merges: &[(&str, &str)],
    ) -> Result<Out, HostError> {
        self.inner.merge_trees(src, repo, merges)
    }
    fn fetch_main(&self, src: &str, repo: &str, cancel: &Cancel) -> Result<(), HostError> {
        self.inner.fetch_main(src, repo, cancel)
    }
    fn prepare(&self, c: &Checkout) -> Result<Workspace, Prep> {
        self.inner.prepare(c)
    }
    fn fetch_dependencies(
        &self,
        ws: &Workspace,
        dir: &str,
        cargo: Option<&CargoPaths>,
        inputs: crate::exec::FetchInputs<'_>,
        log_dir: &Path,
        cancel: &Cancel,
    ) -> Result<Vec<(String, String)>, String> {
        self.inner
            .fetch_dependencies(ws, dir, cargo, inputs, log_dir, cancel)
    }
    fn prepare_step_dirs(&self, ws: &Workspace, indices: &[usize]) -> Result<String, HostError> {
        self.inner.prepare_step_dirs(ws, indices)
    }
    fn run_step(&self, ws: &Workspace, step: &StepSpec, log: &Path, cancel: &Cancel) -> StepRun {
        self.inner.run_step(ws, step, log, cancel)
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
        self.inner.collect(ws, cwd, patterns, env, target, cancel)
    }
    fn cleanup(&self, ws: &Workspace) -> Result<(), HostError> {
        self.inner.cleanup(ws)
    }
    fn settle(&self, dir: Option<&str>) -> Result<(), HostError> {
        self.inner.settle(dir)
    }
    fn settle_for(&self, dir: Option<&str>, key: Option<&str>) -> Result<(), HostError> {
        self.inner.settle_for(dir, key)
    }
    fn settle_outside(&self, others: &[String]) -> Result<(), HostError> {
        self.inner.settle_outside(others)
    }
    fn settle_outside_for(&self, others: &[String], key: Option<&str>) -> Result<(), HostError> {
        self.inner.settle_outside_for(others, key)
    }
    fn has_kept(&self, nonce: &str) -> bool {
        self.inner.has_kept(nonce)
    }
    fn clean_all(&self, keep: &BTreeSet<String>) -> Result<(), HostError> {
        self.inner.clean_all(keep)
    }
    fn cargo_cache_slots(&self) -> Result<Vec<String>, HostError> {
        self.inner.cargo_cache_slots()
    }
    fn cargo_cache_path(&self, slot: &str) -> String {
        self.inner.cargo_cache_path(slot)
    }
    fn cargo_cache_size(&self, path: &str) -> Result<u64, HostError> {
        self.inner.cargo_cache_size(path)
    }
    fn remove_cargo_cache(&self, path: &str) -> Result<(), HostError> {
        self.inner.remove_cargo_cache(path)
    }
    fn probe(&self, tools: &[String]) -> Result<Probe, HostError> {
        self.inner.probe(tools)
    }
    fn shell(&self, ws: &Workspace, env: &[(String, String)]) -> std::io::Result<i32> {
        self.inner.shell(ws, env)
    }
}

struct Repo {
    _place: tempfile::TempDir,
    memory: MemoryHub,
    site: Site,
    origin: std::path::PathBuf,
    contracts: Contracts,
}

impl Repo {
    /// Main with a step for `src` and one for `docs` in both recipe files, and one that
    /// runs at night in tests.toml. A unit under `units/` has a step with paths too.
    async fn new() -> Self {
        let place = tempfile::tempdir().unwrap();
        let (memory, _) = fleet();
        let site = Site::new(&memory, LINUX).await;
        let origin = place.path().join(STD);
        let file = |unit: &str, steps: &str| format!("repo='{STD}'\nunit='{unit}'\n{steps}");
        let step =
            |name: &str, dir: &str| format!("[[step]]\nname='{name}'\npaths=['{dir}/**']\n{RAN}\n");
        let build = step("compile", "src") + &step("manual", "docs");
        let tests = step("unit", "src")
            + &step("links", "docs")
            + "[[step]]\nname='full'\non=['nightly','release']\nrun='true'\n"
            + "[release]\npaths=['releases']\nsteps=['full']\n";
        write(&origin, "recipe.toml", &file("repository", &build));
        write(&origin, "tests.toml", &file("repository", &tests));
        let demo = |steps: &str| file("demo", steps);
        write(
            &origin,
            "units/demo/recipe.toml",
            &demo(&step("compile", "src")),
        );
        write(
            &origin,
            "units/demo/tests.toml",
            &demo(&step("unit", "src")),
        );
        write(&origin, "src/a", "a\n");
        write(&origin, "docs/a", "a\n");
        write(&origin, "README.md", "a\n");
        git(&origin, &["init", "-b", "main"]);
        commit(&origin, "first");
        let contracts = Contracts::built().unwrap();
        Self {
            _place: place,
            memory,
            site,
            origin,
            contracts,
        }
    }

    fn head(&self) -> String {
        git(&self.origin, &["rev-parse", "HEAD"])
    }

    /// A commit of the branch `topic` from the current main, which stays checked out.
    fn change(&self, files: &[(&str, &str)]) -> String {
        git(&self.origin, &["switch", "-qC", "topic"]);
        for (path, text) in files {
            write(&self.origin, path, text);
        }
        let head = commit(&self.origin, "change");
        git(&self.origin, &["switch", "-q", "main"]);
        head
    }

    fn give(&self, at: &str) -> std::path::PathBuf {
        let dir = self
            .site
            .give(&self.origin, STD, &format!("{LINUX}={STD}=12"), at);
        let _ = fs::remove_file(dir.join("build/ran"));
        dir
    }

    fn check_built(&mut self, row: &Value, v: u32) {
        let errors = self.contracts.check("doc.builder.build.v2", row);
        assert!(errors.is_empty(), "{errors:?} {row}");
        let sent = self.memory.stored();
        let sent = sent.iter().map(|s| s.decode().unwrap());
        let mut own = sent.filter(|m| m.body["id"] == row["id"] && m.env.kind.contains("built"));
        let event = own.next().unwrap_or_else(|| panic!("no result: {row}"));
        assert_eq!(event.env.v, v);
        let errors = self
            .contracts
            .check(&format!("evt.builder.built.v{v}"), &event.to_json());
        assert!(errors.is_empty(), "{errors:?}");
        for k in ["compared", "test_plan"] {
            assert_eq!(event.body[k], row[k]);
        }
        assert_eq!(row["status"], "pass", "{row}");
    }

    /// The record of a build, once it and its event keep to their contracts.
    async fn build(&mut self, ask: Message, v: u32) -> Value {
        let row = self.site.build(json!({"request":ask.to_json()})).await;
        self.check_built(&row, v);
        row
    }

    async fn fresh(&mut self, ask_id: &str, old: &str) -> Value {
        let body = json!({"way":"fresh","item":{"id":old},"reason":"rerun"});
        let ov = serde_json::from_value(body.clone()).unwrap();
        let mut ask = message(&body);
        ask.env.id = ask_id.into();
        let after = self
            .site
            .worker
            .way(self.site.h.clone(), &ask, &ov)
            .await
            .unwrap()
            .after
            .unwrap();
        self.site.worker.drained().await;
        let id = field(&after, "id").unwrap();
        let row = get(self.site.h.as_ref(), id).await.unwrap().value;
        self.check_built(&row, 2);
        row
    }

    async fn set_exec(&mut self, exec: Arc<dyn Executor>) {
        let cfg = self.site.worker.lane.cfg.clone();
        let mut lane = Lane::for_shell(cfg).await.unwrap();
        lane.arch = self.site.worker.lane.arch.clone();
        lane.exec = exec;
        self.site.worker = Worker::new(lane);
    }

    fn ready_ask(&self, unit: &str, id: &str, head: &str) -> Message {
        let mut ask = placement::role_request(id);
        ask.body = super::super::ask(STD, id, head);
        ask.body["unit"] = unit.into();
        let about = ask.env.about.as_mut().unwrap();
        (about.repo, about.issue) = (Some(STD.into()), Some(12));
        about.head = Some(head.into());
        ask
    }

    async fn ready(&mut self, id: &str, head: &str) -> Value {
        self.give(head);
        let ask = self.ready_ask("repository", id, head);
        self.build(ask, 2).await
    }

    /// The gate of `unit`, with the merge of `head` onto the current main.
    async fn gate(&mut self, unit: &str, id: &str, head: &str) -> Value {
        let base = self.head();
        git(&self.origin, &["switch", "-qC", "merged"]);
        git(&self.origin, &["merge", "-q", "-m", "gate", head]);
        let merged = self.head();
        git(&self.origin, &["switch", "-q", "main"]);
        self.give(&merged);
        let mut ask = gate(STD, id, head, &base);
        ask.body["unit"] = unit.into();
        self.build(ask, if unit == "demo" { 1 } else { 2 }).await
    }
}

/// Name, status and why, for each step but `pack`.
fn rows(row: &Value) -> Vec<(&str, &str, &Value)> {
    let steps = row["steps"].as_array().unwrap().iter();
    let steps = steps.filter(|s| s["name"] != "pack");
    steps
        .map(|s| {
            (
                field(s, "name").unwrap(),
                field(s, "status").unwrap(),
                &s["selection"],
            )
        })
        .collect()
}

fn src_only() -> Value {
    json!([{"name":"unit"}, {"name":"links","selection":"unrelated"},
        {"name":"full","trigger_skip":"trigger-mismatch"}])
}

#[tokio::test]
async fn ready_on_top_of_main_answers_the_gate_and_one_behind_it_does_not() {
    let mut repo = Repo::new().await;
    let main = repo.head();
    let head = repo.change(&[("src/a", "b\n")]);
    let ready = repo.ready(FIRST, &head).await;
    assert_eq!(ready["compared"], main);
    assert_eq!(ready["base"], main);
    assert_eq!(ready["base_sha"], Value::Null);
    assert_eq!(ready["test_plan"], src_only());
    let (matched, unrelated) = (json!("matched"), json!("unrelated"));
    let built = [
        ("compile", "pass", &matched),
        ("manual", "skipped", &unrelated),
    ];
    assert_eq!(rows(&ready), built);

    let gate = repo.gate("repository", SECOND, &head).await;
    assert_eq!(gate["reused"]["from"], FIRST);
    assert_eq!(
        (&gate["compared"], &gate["base_sha"]),
        (&main.clone().into(), &main.clone().into())
    );
    assert_eq!(gate["test_plan"], ready["test_plan"]);
    assert_eq!(rows(&gate), built);

    // Main moves: Ready is still compared with where its branch left main.
    write(&repo.origin, "docs/a", "b\n");
    let moved = commit(&repo.origin, "landed");
    let behind = repo.ready(THIRD, &head).await;
    assert_eq!(behind["compared"], main);
    assert_eq!(behind["base"], main);
    assert_eq!(behind["base_sha"], Value::Null);
    assert_eq!(behind["test_plan"], src_only());
    assert_eq!(behind["ready_key"], Value::Null);
    let gate = repo.gate("repository", FOURTH, &head).await;
    assert_eq!(gate["reused"], Value::Null);
    assert_eq!(gate["compared"], moved);
    assert_eq!(rows(&gate), built);
}

/// A path can leave out other steps, so it is other work. No path leaves out a step of a
/// unit under `units/`, and its work is one, as before.
#[tokio::test]
async fn one_tree_on_two_bases_is_two_builds_of_the_repository_and_one_of_a_unit() {
    for unit in ["repository", "demo"] {
        let mut repo = Repo::new().await;
        let head = repo.change(&[("docs/a", "b\n")]);
        let first = repo.gate(unit, FIRST, &head).await;
        git(&repo.origin, &["commit", "--allow-empty", "-m", "moved"]);
        let second = repo.gate(unit, SECOND, &head).await;
        assert_eq!(first["tree"], second["tree"]);
        assert_ne!(first["base_sha"], second["base_sha"]);
        if unit == "demo" {
            assert_eq!(second["reused"]["from"], FIRST);
            assert_eq!(first["work_key"], second["work_key"]);
            assert_eq!(rows(&second), [("compile", "pass", &Value::Null)]);
            assert_eq!(second["compared"], Value::Null);
            assert_eq!(second["test_plan"], Value::Null);
        } else {
            assert_eq!(second["reused"], Value::Null);
            assert_ne!(first["work_key"], second["work_key"]);
            assert_eq!(second["compared"], second["base_sha"]);
        }
    }
}

#[tokio::test]
async fn a_change_that_leaves_out_every_step_passes_and_packs_its_tests() {
    // With a `pack` step of the recipe's own, a path leaves that out too.
    for own in ["", "[[step]]\nname='pack'\npaths=['src/**']\nrun='false'\n"] {
        let mut repo = Repo::new().await;
        let recipe = fs::read_to_string(repo.origin.join("recipe.toml")).unwrap();
        write(&repo.origin, "recipe.toml", &(recipe + own));
        git(&repo.origin, &["commit", "--allow-empty", "-am", "recipe"]);
        let head = repo.change(&[("README.md", "b\n")]);
        let row = repo.gate("repository", FIRST, &head).await;
        let unrelated = json!("unrelated");
        assert_eq!(
            rows(&row),
            ["compile", "manual"].map(|name| (name, "skipped", &unrelated))
        );
        assert_eq!(row["compared"], repo.head());
        assert_eq!(
            row["test_plan"],
            json!([{"name":"unit","selection":"unrelated"},
                {"name":"links","selection":"unrelated"},
                {"name":"full","trigger_skip":"trigger-mismatch"}])
        );
        // The tester takes files only from a step that passed.
        let steps = row["steps"].as_array().unwrap();
        let pack = steps.iter().find(|s| s["name"] == "pack").unwrap();
        assert_eq!(
            (&pack["status"], &pack["selection"]),
            (&json!("pass"), &Value::Null)
        );
        assert_eq!(row["total_steps"], steps.len());
        assert!(
            repo.site
                .packed(&row)
                .contains(&"artifacts/pack/tests.toml".into())
        );
        let place = repo.site.root.path().join(format!("{STD}-place/build/ran"));
        assert!(!place.exists());
    }
}

#[tokio::test]
async fn a_release_cut_and_a_head_without_a_common_commit_run_the_nights_steps() {
    let mut repo = Repo::new().await;
    let every = json!([{"name":"unit"}, {"name":"links"}, {"name":"full"}]);
    let (nightly, full) = (json!("nightly"), json!("full"));
    let ran = |why| ["compile", "manual"].map(|name| (name, "pass", why));
    let head = repo.change(&[("releases/1.md", "cut\n")]);
    let cut = repo.gate("repository", FIRST, &head).await;
    assert_eq!(cut["test_plan"], every);
    assert_eq!(cut["compared"], repo.head());
    assert_eq!(rows(&cut), ran(&nightly));

    git(&repo.origin, &["switch", "-q", "--orphan", "other"]);
    git(&repo.origin, &["checkout", "main", "--", "."]);
    let head = commit(&repo.origin, "of no main");
    git(&repo.origin, &["switch", "-q", "main"]);
    let row = repo.ready(SECOND, &head).await;
    assert_eq!(row["test_plan"], every);
    assert_eq!(row["compared"], Value::Null);
    assert_eq!(row["ready_key"], Value::Null);
    // Not known to be a release: a full pull request, with the night's steps (hgl-ai#6240).
    assert_eq!(rows(&row), ran(&full));
}

/// Also where main would have the name in both files only after the landing.
#[tokio::test]
async fn a_step_name_in_both_files_ends_the_build_with_the_reason() {
    for (file, from, to) in [
        ("tests.toml", "'links'", "'manual'"),
        ("recipe.toml", "'manual'", "'links'"),
    ] {
        let repo = Repo::new().await;
        let text = fs::read_to_string(repo.origin.join(file)).unwrap();
        let head = repo.change(&[(file, &text.replace(from, to))]);
        repo.give(&head);
        let asked = json!({"request":{"body":super::super::ask(STD, FIRST, &head)}});
        let row = repo.site.build(asked).await;
        assert_eq!(row["status"], "not-run", "{row}");
        let name = to.trim_matches('\'');
        let why = format!("recipe: step {name} is in both recipe.toml and tests.toml");
        assert_eq!(row["reason"], why);
    }
}

/// hgl-ai#5687: Ready prepares its `compared` commit as its base, a gate prepares its
/// own base, reruns keep the prepared base, and a strict step is skipped rather than
/// red when there is truly no base.
#[tokio::test]
async fn ready_gate_and_rerun_prepare_the_base_and_skip_strict_without_one() {
    let mut repo = Repo::new().await;
    let recipe = format!(
        "repo='{STD}'\nunit='repository'\n\
         [[step]]\nname='strict'\npaths=['src/**']\n\
         env={{HGL_AI_REQUIRES_BASE='1'}}\n\
         run='test \"$HGL_AI_BASE_SHA\" != none && printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n\
         [[step]]\nname='fallback'\npaths=['src/**']\n\
         env={{HGL_AI_REQUIRES_BASE='fallback'}}\n\
         run='printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n"
    );
    write(&repo.origin, "recipe.toml", &recipe);
    let main = commit(&repo.origin, "marked recipe");
    repo.site.activate(&repo.origin, STD, &main).await;
    let head = repo.change(&[("src/a", "b\n")]);

    let step_log = |repo: &Repo, row: &Value, step: &str| {
        let dir = repo.site.worker.lane.log_dir(work(row)).unwrap();
        fs::read_to_string(dir.join(format!("{step}.log"))).unwrap()
    };
    let step_row = |row: &Value, name: &str| {
        row["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()
            .clone()
    };

    // Ready on top of main prepares `compared` as its base; its rerun keeps it,
    // and the fresh Ready pass answers the gate on that base.
    let ready = repo.ready(FIRST, &head).await;
    assert_eq!(ready["compared"], main);
    assert_eq!(ready["base"], main);
    assert_eq!(ready["base_sha"], Value::Null);
    assert!(ready["ready_key"].is_string(), "{ready}");
    assert_eq!(step_row(&ready, "strict")["status"], "pass");
    assert_eq!(step_row(&ready, "fallback")["status"], "pass");
    assert_eq!(step_log(&repo, &ready, "strict"), format!("{main}\n"));
    assert_eq!(step_log(&repo, &ready, "fallback"), format!("{main}\n"));

    let again = repo.fresh("fresh-ready", FIRST).await;
    assert_eq!(again["reused"], Value::Null);
    assert_eq!(again["replaces"], FIRST);
    assert_eq!(again["compared"], main);
    assert_eq!(again["base"], main);
    assert_eq!(again["base_sha"], Value::Null);
    assert!(again["ready_key"].is_string(), "{again}");
    assert_eq!(step_log(&repo, &again, "strict"), format!("{main}\n"));
    assert_eq!(step_log(&repo, &again, "fallback"), format!("{main}\n"));

    let reused = repo.gate("repository", SECOND, &head).await;
    assert_eq!(reused["reused"]["from"], again["id"]);
    assert_eq!(reused["base"], main);
    assert_eq!(reused["base_sha"], main);
    assert_eq!(reused["compared"], main);

    // Main moves: Ready behind main still prepares the merge base (`main`) and does
    // not answer the gate on `moved`.
    write(&repo.origin, "docs/a", "b\n");
    let moved = commit(&repo.origin, "landed");
    let behind = repo.ready(THIRD, &head).await;
    assert_eq!(behind["compared"], main);
    assert_eq!(behind["base"], main);
    assert_eq!(behind["base_sha"], Value::Null);
    assert_eq!(behind["ready_key"], Value::Null);
    assert_eq!(behind["reused"]["from"], again["id"]);
    assert_eq!(step_log(&repo, &behind, "strict"), format!("{main}\n"));
    assert_eq!(step_log(&repo, &behind, "fallback"), format!("{main}\n"));

    // Gate on the moved main prepares `moved`, and its rerun does too.
    let gate = repo.gate("repository", FOURTH, &head).await;
    assert_eq!(gate["reused"], Value::Null);
    assert_eq!(gate["compared"], moved);
    assert_eq!(gate["base"], moved);
    assert_eq!(gate["base_sha"], moved);
    assert_eq!(step_log(&repo, &gate, "strict"), format!("{moved}\n"));
    assert_eq!(step_log(&repo, &gate, "fallback"), format!("{moved}\n"));

    let again = repo.fresh("fresh-gate", FOURTH).await;
    assert_eq!(again["reused"], Value::Null);
    assert_eq!(again["replaces"], FOURTH);
    assert_eq!(again["compared"], moved);
    assert_eq!(again["base"], moved);
    assert_eq!(again["base_sha"], moved);
    assert_eq!(step_log(&repo, &again, "strict"), format!("{moved}\n"));
    assert_eq!(step_log(&repo, &again, "fallback"), format!("{moved}\n"));

    // Truly no base (an orphan head with no common commit with main): strict is
    // skipped with that reason, fallback runs with `none`, and the build passes.
    git(&repo.origin, &["switch", "-q", "--orphan", "other"]);
    git(&repo.origin, &["checkout", "main", "--", "."]);
    let orphan_head = commit(&repo.origin, "of no main");
    git(&repo.origin, &["switch", "-q", "main"]);
    let orphan = repo.ready(FIFTH, &orphan_head).await;
    assert_eq!(orphan["compared"], Value::Null);
    assert_eq!(orphan["base"], Value::Null);
    assert_eq!(orphan["base_sha"], Value::Null);
    assert_eq!(orphan["ready_key"], Value::Null);
    let strict = step_row(&orphan, "strict");
    assert_eq!(strict["status"], "skipped");
    assert_eq!(strict["reason"], "build has no comparison base");
    assert_eq!(step_row(&orphan, "fallback")["status"], "pass");
    assert_eq!(step_log(&repo, &orphan, "fallback"), "none\n");
}

/// hgl-ai#5687: a failed path diff drops `compared` and runs all steps, keeping the
/// resolved merge base for strict and fallback guards while withholding gate reuse so a
/// subsequent gate runs its own PullRequest plan. All steps are those of both triggers, as
/// a release cannot be ruled out (hgl-ai#6240).
#[tokio::test]
async fn a_failed_path_diff_still_runs_strict_and_fallback_with_the_resolved_base() {
    let mut repo = Repo::new().await;
    let recipe = format!(
        "repo='{STD}'\nunit='repository'\n\
         [[step]]\nname='strict'\npaths=['src/**']\n\
         env={{HGL_AI_REQUIRES_BASE='1'}}\n\
         run='test \"$HGL_AI_BASE_SHA\" != none && printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n\
         [[step]]\nname='fallback'\npaths=['src/**']\n\
         env={{HGL_AI_REQUIRES_BASE='fallback'}}\n\
         run='printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n\
         [[step]]\nname='pr-only'\non=['pull-request']\nrun='true'\n"
    );
    write(&repo.origin, "recipe.toml", &recipe);
    let main = commit(&repo.origin, "marked recipe");
    let head = repo.change(&[("src/a", "b\n")]);

    let base_exec = repo.site.worker.lane.exec.clone();
    repo.set_exec(Arc::new(FailGit {
        inner: base_exec.clone(),
        on: "diff",
        outcome: Some((128, "diff failed")),
    }))
    .await;

    let step_of = |row: &Value, name: &str| {
        row["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()
            .clone()
    };

    let ready = repo.ready(FIRST, &head).await;
    assert_eq!(ready["compared"], Value::Null);
    assert_eq!(ready["base"], main);
    assert_eq!(ready["base_sha"], Value::Null);
    assert_eq!(ready["ready_key"], Value::Null);
    let pr_only = step_of(&ready, "pr-only");
    assert_eq!(pr_only["status"], "pass", "{pr_only}");
    assert_eq!(pr_only["trigger_skip"], Value::Null);
    let every = json!([{"name":"unit"}, {"name":"links"}, {"name":"full"}]);
    assert_eq!(ready["test_plan"], every);
    let dir = repo.site.worker.lane.log_dir(work(&ready)).unwrap();
    for name in ["strict", "fallback"] {
        assert_eq!(step_of(&ready, name)["status"], "pass", "{name}");
        let log = fs::read_to_string(dir.join(format!("{name}.log"))).unwrap();
        assert_eq!(log, format!("{main}\n"), "{name}");
    }

    // With a working diff, the gate does not reuse the fallback-planned Ready and runs
    // the PR-only step alongside both marked guards.
    repo.set_exec(base_exec).await;
    let gate = repo.gate("repository", SECOND, &head).await;
    assert_eq!(gate["reused"], Value::Null);
    assert_eq!(gate["compared"], main);
    assert_eq!(gate["base"], main);
    assert_eq!(gate["base_sha"], main);
    assert_eq!(step_of(&gate, "pr-only")["status"], "pass");
    assert_eq!(gate["test_plan"], src_only());
    let dir = repo.site.worker.lane.log_dir(work(&gate)).unwrap();
    for name in ["strict", "fallback"] {
        assert_eq!(step_of(&gate, name)["status"], "pass", "{name}");
        let log = fs::read_to_string(dir.join(format!("{name}.log"))).unwrap();
        assert_eq!(log, format!("{main}\n"), "{name}");
    }
}

/// hgl-ai#5687: an execution failure in `git merge-base` ends Ready as `not-run` rather
/// than silently treating it as unrelated history and skipping strict guards.
#[tokio::test]
async fn a_failed_merge_base_ends_ready_as_not_run_instead_of_skipping_strict() {
    let mut repo = Repo::new().await;
    let marked = |unit: &str| {
        format!(
            "repo='{STD}'\nunit='{unit}'\n\
             [[step]]\nname='strict'\nenv={{HGL_AI_REQUIRES_BASE='1'}}\n\
             run='test \"$HGL_AI_BASE_SHA\" != none && printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n\
             [[step]]\nname='fallback'\nenv={{HGL_AI_REQUIRES_BASE='fallback'}}\n\
             run='printf \"%s\\n\" \"$HGL_AI_BASE_SHA\"'\n"
        )
    };
    write(&repo.origin, "recipe.toml", &marked("repository"));
    write(&repo.origin, "units/demo/recipe.toml", &marked("demo"));
    let main = commit(&repo.origin, "marked recipes");
    let head = repo.change(&[("src/a", "b\n")]);
    let base_exec = repo.site.worker.lane.exec.clone();

    let mut n = 0u32;
    let mut next = || {
        n += 1;
        format!("20261218-163500-5a{n:04x}")
    };
    for unit in ["repository", "demo"] {
        for outcome in [
            Some((128, "fatal: bad object")),
            Some((1, "unexpected stderr")),
            None,
        ] {
            repo.set_exec(Arc::new(FailGit {
                inner: base_exec.clone(),
                on: "merge-base",
                outcome,
            }))
            .await;
            repo.give(&head);
            let ask = repo.ready_ask(unit, &next(), &head);
            let row = repo.site.build(json!({"request": ask.to_json()})).await;
            assert_eq!(row["status"], "not-run", "{unit} {outcome:?}: {row}");
            // It is this failure that ended it, and none before it.
            let why = match outcome {
                Some(_) => "cannot verify checkout (merge-base)",
                None => "git failed",
            };
            let reason = row["reason"].as_str().unwrap();
            assert!(reason.contains(why), "{unit} {outcome:?}: {row}");
        }
    }

    // With a working executor, a non-repository Ready prepares its base and skips
    // strict only on genuine unrelated history.
    repo.set_exec(base_exec).await;
    repo.give(&head);
    let ask = repo.ready_ask("demo", &next(), &head);
    let demo = repo.build(ask, 1).await;
    assert_eq!(demo["base"], main);
    assert_eq!(demo["base_sha"], Value::Null);
    let dir = repo.site.worker.lane.log_dir(work(&demo)).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("strict.log")).unwrap(),
        format!("{main}\n")
    );
    assert_eq!(
        fs::read_to_string(dir.join("fallback.log")).unwrap(),
        format!("{main}\n")
    );

    git(&repo.origin, &["switch", "-q", "--orphan", "other"]);
    git(&repo.origin, &["checkout", "main", "--", "."]);
    let orphan_head = commit(&repo.origin, "of no main");
    git(&repo.origin, &["switch", "-q", "main"]);
    repo.give(&orphan_head);
    let ask = repo.ready_ask("demo", &next(), &orphan_head);
    let orphan = repo.build(ask, 1).await;
    assert_eq!(orphan["base"], Value::Null);
    let strict = orphan["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "strict")
        .unwrap();
    assert_eq!(strict["status"], "skipped");
    assert_eq!(strict["reason"], "build has no comparison base");
    let dir = repo.site.worker.lane.log_dir(work(&orphan)).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("fallback.log")).unwrap(),
        "none\n"
    );
}
