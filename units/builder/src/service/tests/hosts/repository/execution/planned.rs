//! hgl-ai#3595: a gate or Ready build of a whole repository chooses its steps by one plan.
use super::*;

const FOURTH: &str = "20261218-163500-4c2a22";
const RAN: &str = "run='echo $0 >> $HGL_AI_BUILD_DIR/ran'";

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
        let contracts = Contracts::open(&site.examples.roots()).unwrap();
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

    /// The record of a build, once it and its event keep to their contracts.
    async fn build(&mut self, ask: Message, v: u32) -> Value {
        let row = self.site.build(json!({"request":ask.to_json()})).await;
        let errors = self.contracts.check("doc.builder.build.v2", &row);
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
        row
    }

    async fn ready(&mut self, id: &str, head: &str) -> Value {
        self.give(head);
        let mut ask = placement::role_request(id);
        ask.body = super::super::ask(STD, id, head);
        let about = ask.env.about.as_mut().unwrap();
        (about.repo, about.issue) = (Some(STD.into()), Some(12));
        about.head = Some(head.into());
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
    let head = repo.change(&[("releases/1.md", "cut\n")]);
    let cut = repo.gate("repository", FIRST, &head).await;
    assert_eq!(cut["test_plan"], every);
    assert_eq!(cut["compared"], repo.head());

    git(&repo.origin, &["switch", "-q", "--orphan", "other"]);
    git(&repo.origin, &["checkout", "main", "--", "."]);
    let head = commit(&repo.origin, "of no main");
    git(&repo.origin, &["switch", "-q", "main"]);
    let row = repo.ready(SECOND, &head).await;
    assert_eq!(row["test_plan"], every);
    assert_eq!(row["compared"], Value::Null);
    let nightly = json!("nightly");
    let ran = ["compile", "manual"].map(|name| (name, "pass", &nightly));
    assert_eq!(rows(&row), ran);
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
