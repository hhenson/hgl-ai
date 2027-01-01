use super::*;
use crate::integration::git;
mod area;
mod pins;
mod planned;
mod rules;
mod sdk;
mod target;

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn commit(repo: &Path, message: &str) -> String {
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

/// Main of a repository without `units/`, with a submodule and tests of its own.
fn origin(place: &Path, repo: &str) -> (std::path::PathBuf, String) {
    let shared = place.join(format!("{repo}-shared"));
    write(&shared, "rules.txt", "shared\n");
    write(&shared, "tests/other.txt", "of the submodule\n");
    git(&shared, &["init", "-b", "main"]);
    commit(&shared, "shared");
    let origin = place.join(repo);
    write(
        &origin,
        "recipe.toml",
        &format!(
            "repo='{repo}'\nunit='repository'\n\
             [[step]]\nname='root'\nrun='cat spec/shared/rules.txt tests/native/case.txt >> $HGL_AI_BUILD_DIR/read'\n\
             [[step]]\nname='inner'\ncwd='native'\nneeds=['step:root']\nrun='cat name >> $HGL_AI_BUILD_DIR/read'\n"
        ),
    );
    write(
        &origin,
        "tests.toml",
        &format!("repo='{repo}'\nunit='repository'\n[[step]]\nname='native'\nrun='true'\n"),
    );
    write(&origin, "native/name", &format!("{repo}\n"));
    write(&origin, "tests/native/case.txt", "case\n");
    std::os::unix::fs::symlink("native/case.txt", origin.join("tests/link")).unwrap();
    git(&origin, &["init", "-b", "main"]);
    git(
        &origin,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            shared.to_str().unwrap(),
            "spec/shared",
        ],
    );
    let head = commit(&origin, "first");
    (origin, head)
}

/// The lander's request for the gate of a whole repository.
fn gate(repo: &str, id: &str, head: &str, base: &str) -> Message {
    let mut gate = placement::gate();
    let about = gate.env.about.as_mut().unwrap();
    (about.repo, about.issue) = (Some(repo.into()), Some(12));
    about.head = Some(head.into());
    gate.body["repo"] = repo.into();
    gate.body["unit"] = "repository".into();
    gate.body["id"] = id.into();
    gate.body["head"] = head.into();
    gate.body["base"] = base.into();
    gate.body["full"] = false.into();
    gate
}

impl Site {
    /// Have a tree that lists no checkout.
    fn install_tree(&self) {
        let root = self.root.path().canonicalize().unwrap();
        let tree = root.join("tree");
        if !tree.exists() {
            let played = Path::new("tests/support/tree").canonicalize().unwrap();
            fs::write(root.join("list.json"), "[]").unwrap();
            std::os::unix::fs::symlink(played, tree).unwrap();
        }
    }

    /// Have tree give `at` of this repository at the place `key`.
    fn give(&self, origin: &Path, repo: &str, key: &str, at: &str) -> std::path::PathBuf {
        let root = self.root.path().canonicalize().unwrap();
        self.install_tree();
        let dir = root.join(format!("{repo}-place"));
        let src = dir.join("src");
        if !src.exists() {
            fs::create_dir(&dir).unwrap();
            let (from, to) = (origin.to_str().unwrap(), src.to_str().unwrap());
            git(&root, &["clone", "-q", from, to]);
        }
        git(&src, &["fetch", "-q", "origin"]);
        git(&src, &["checkout", "-q", "--detach", at]);
        git(
            &src,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "update",
                "--init",
            ],
        );
        let play = |name: &str, value: Value| {
            fs::write(root.join(name), value.to_string()).unwrap();
        };
        play("response.json", json!({"key":key,"dir":dir}));
        play("free.json", json!({"key":key,"freed":true}));
        dir
    }

    async fn activate(&self, origin: &Path, repo: &str, main: &str) {
        self.give(origin, repo, &format!("{LINUX}={repo}"), main);
        self.worker.lane.refresh_recipe(repo, "repository").unwrap();
    }

    /// Give the `iterate` builds of `repo` a TEST slot, as the rules do. The default is none
    /// (hgl-ai#6137).
    fn allow_tests(&self, repo: &str) {
        let slots = &self.worker.slots;
        slots.resize(slots.limit(), [(repo.to_owned(), 1)].into());
    }

    /// Once every build has ended. Nothing gives a TEST slot meanwhile, so the build `id`
    /// fails its test as soon as its record says that it waits for one.
    async fn ends(&self, id: &str) {
        let mut rows = self.h.doc_watch(&key(id)).await.unwrap();
        let waits = async {
            loop {
                let row = rows.next().await.unwrap().unwrap().value;
                let why = row["reason"].as_str().unwrap_or_default();
                if why.starts_with("waits for a TEST slot") {
                    return row;
                }
            }
        };
        tokio::select! {
            biased;
            () = self.worker.drained() => {}
            row = waits => panic!("it would never start: {row}"),
        }
    }

    async fn build(&self, asked: Value) -> Value {
        let id = field(asked_body(&asked), "id").unwrap().to_owned();
        let row = self.worker.initial(self.h.as_ref(), &id, asked);
        self.worker.submit(self.h.clone(), row).await.unwrap();
        self.ends(&id).await;
        get(self.h.as_ref(), &id).await.unwrap().value
    }

    fn packed(&self, row: &Value) -> Vec<String> {
        let steps = row["steps"].as_array().unwrap();
        let pack = steps.iter().find(|s| s["name"] == "pack").unwrap();
        let files = pack["artifacts"].as_array().unwrap().iter();
        files.map(|f| f.as_str().unwrap().to_owned()).collect()
    }
}

#[tokio::test]
async fn two_repositories_without_units_build_gate_and_pack_from_their_roots() {
    let place = tempfile::tempdir().unwrap();
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let h = site.h.as_ref();
    let (std, std_main) = origin(place.path(), STD);
    let (core, core_main) = origin(place.path(), CORE);
    site.activate(&std, STD, &std_main).await;
    site.activate(&core, CORE, &core_main).await;

    for (origin, repo, main, id) in [
        (&std, STD, &std_main, FIRST),
        (&core, CORE, &core_main, SECOND),
    ] {
        let dir = site.give(origin, repo, &format!("{LINUX}={repo}=12"), main);
        let b = ask(repo, id, main);
        let host = site.worker.select(h, &b, None, None).await.unwrap();
        assert_eq!(host.as_deref(), Some(LINUX));
        let row = site.build(json!({"request":{"body":b}})).await;
        assert_eq!(row["status"], "pass", "{row}");
        let src = dir.join("src");
        let version = site.worker.lane.version(src.to_str().unwrap(), ".");
        assert_eq!(version.unwrap(), *main);
        // Each step ran in the checkout's root or below it, with the submodule there.
        assert_eq!(
            fs::read_to_string(dir.join("build/read")).unwrap(),
            format!("shared\ncase\n{repo}\n")
        );
        // The checks of `units/checks` are for hgl-ai.
        assert!(!dir.join("build/checked").exists());
        let packed = site.packed(&row);
        assert_eq!(
            packed,
            [
                "artifacts/pack/tests.toml",
                "artifacts/pack/tests/link",
                "artifacts/pack/tests/native/case.txt"
            ]
        );
        // Where the tester reads it, and the owner that it compares with the build.
        let pack = site.worker.lane.cfg.root.join("artifacts").join(id);
        let tests = fs::read_to_string(pack.join("pack/tests.toml")).unwrap();
        let tests: Value = toml::from_str(&tests).unwrap();
        assert_eq!(
            (&tests["repo"], &tests["unit"]),
            (&row["repo"], &row["unit"])
        );
        let link = fs::read_to_string(pack.join("pack/tests/link")).unwrap();
        assert_eq!(link, "case\n");
    }

    // The gate builds the merge of both sides, by main's recipe.
    git(&std, &["switch", "-qc", "candidate"]);
    write(&std, "tests/native/more.txt", "more\n");
    let head = commit(&std, "candidate");
    git(&std, &["switch", "-q", "main"]);
    write(&std, "native/name", "merged\n");
    let base = commit(&std, "landed");
    git(&std, &["merge", "-qm", "gate", "candidate"]);
    let merged = git(&std, &["rev-parse", "HEAD"]);
    let dir = site.give(&std, STD, &format!("{LINUX}={STD}=12"), &merged);
    fs::remove_file(dir.join("build/read")).unwrap();
    let gate = gate(STD, THIRD, &head, &base);
    let row = site.build(json!({"request":gate.to_json()})).await;
    assert_eq!(row["status"], "pass", "{row}");
    assert_eq!(row["checkout_sha"], merged);
    assert_eq!(
        fs::read_to_string(dir.join("build/read")).unwrap(),
        "shared\ncase\nmerged\n"
    );
    let packed = site.packed(&row);
    assert!(packed.contains(&"artifacts/pack/tests/native/more.txt".into()));
}

/// Both files name the unit, on main and in the candidate, as for any unit.
#[tokio::test]
async fn a_root_recipe_of_another_unit_or_repository_is_refused() {
    let place = tempfile::tempdir().unwrap();
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let (std, main) = origin(place.path(), STD);
    site.activate(&std, STD, &main).await;
    let recipe = fs::read_to_string(std.join("recipe.toml")).unwrap();
    for (id, from, to, why) in [
        (
            FIRST,
            "unit='repository'",
            "unit='std'",
            "recipe names another unit",
        ),
        (SECOND, STD, CORE, "recipe names another repository"),
    ] {
        write(&std, "recipe.toml", &recipe.replacen(from, to, 1));
        let head = commit(&std, "wrong recipe");
        site.give(&std, STD, &format!("{LINUX}={STD}"), &head);
        let error = site.worker.lane.refresh_recipe(STD, "repository");
        assert_eq!(error.unwrap_err().to_string(), why);
        site.give(&std, STD, &format!("{LINUX}={STD}=12"), &head);
        let row = site
            .build(json!({"request":{"body":ask(STD, id, &head)}}))
            .await;
        assert_ne!(row["status"], "pass", "{row}");
    }
    // Neither replaced the installed one.
    let installed = site.worker.lane.cfg.installed_recipes(STD);
    assert_eq!(
        fs::read_to_string(installed.join("repository")).unwrap(),
        recipe.trim_end()
    );
}

/// Beside them a unit still gets its artifacts, on each of its platforms.
#[tokio::test]
async fn a_unit_that_lands_with_an_area_has_its_artifacts_alone() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    site.control("draining").await;
    let mut landing = landed(&"a".repeat(40));
    landing.env.about.as_mut().unwrap().repo = Some("hgl-ai".into());
    let platforms = ["linux-x86_64", "macos-arm64"];
    landing.body["units"] =
        json!(["kit", "demo", "contracts"].map(|unit| json!({"unit":unit,"platforms":platforms})));
    site.worker.handle(site.h.clone(), &landing).await.unwrap();
    let mut claims = site.h.doc_keys(landing::CLAIMS).await.unwrap();
    claims.sort();
    let ids = platforms.map(|p| next_id(&landing, &format!("demo-{p}")));
    let mut expected = ids.map(|id| landing::claim_doc(&id));
    expected.sort();
    assert_eq!(claims, expected);
}
