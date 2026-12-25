//! hgl-ai#3542: a repository without `units/` is one unit, at its root.
use super::*;

const STD: &str = "hgl_std";
const CORE: &str = "hgl_core";

fn ask(repo: &str, id: &str, head: &str) -> Value {
    let mut b = ready(id).body;
    b["repo"] = repo.into();
    b["unit"] = "repository".into();
    b["head"] = head.into();
    b
}

#[tokio::test(start_paused = true)]
async fn each_repository_has_its_own_installed_recipe() {
    let (memory, _) = fleet();
    let site = Site::new(&memory, LINUX).await;
    let cfg = &site.worker.lane.cfg;
    let placement = cfg.root.join("placement");
    // hgl-ai's are where they were. No other place can be the file of one of its units.
    assert_eq!(cfg.installed_recipes("hgl-ai"), placement);
    for repo in [STD, CORE, "hgl-ai"] {
        let dir = cfg.installed_recipes(repo);
        assert!(repo == "hgl-ai" || dir == placement.join(format!("repo={repo}")));
        fs::create_dir_all(&dir).unwrap();
        let recipe = format!(
            "repo='{repo}'\nunit='repository'\n[[step]]\nname='of-{}'\nrun='true'\n",
            repo.replace('_', "-")
        );
        fs::write(dir.join("repository"), recipe).unwrap();
    }
    let head = "a".repeat(40);
    for repo in [STD, CORE, "hgl-ai"] {
        let b = ask(repo, FIRST, &head);
        let data = site
            .worker
            .placement_data(site.h.as_ref(), &b)
            .await
            .unwrap();
        let recipe = data.recipe.unwrap();
        assert_eq!(recipe.repo, repo);
        assert_eq!(
            recipe.steps[0].name,
            format!("of-{}", repo.replace('_', "-"))
        );
    }
    let missing = ask("hgraph", FIRST, &head);
    let outside = ask("../hgl_std", FIRST, &head);
    for (b, why) in [
        (missing, "missing installed placement recipe"),
        (outside, "invalid repository"),
    ] {
        let found = site.worker.placement_data(site.h.as_ref(), &b).await;
        let found = found.err().unwrap().to_string();
        assert!(found.starts_with(why), "{found}");
    }
}

#[cfg(feature = "integration")]
mod execution {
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
        /// Have tree give `at` of this repository at the place `key`.
        fn give(&self, origin: &Path, repo: &str, key: &str, at: &str) -> std::path::PathBuf {
            let root = self.root.path().canonicalize().unwrap();
            let tree = root.join("tree");
            if !tree.exists() {
                let played = Path::new("tests/support/tree").canonicalize().unwrap();
                std::os::unix::fs::symlink(played, tree).unwrap();
                fs::write(root.join("list.json"), "[]").unwrap();
            }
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

        async fn build(&self, asked: Value) -> Value {
            let id = field(asked_body(&asked), "id").unwrap().to_owned();
            let row = self.worker.initial(self.h.as_ref(), &id, asked);
            self.worker.submit(self.h.clone(), row).await.unwrap();
            self.worker.drained().await;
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

    /// Its landing deploys nothing, so the task's place waits for no build. Older landings
    /// name the kit and the contracts, which run nowhere.
    #[tokio::test]
    async fn a_landing_without_artifacts_frees_the_task_in_either_order() {
        let head = "a".repeat(40);
        let platforms = ["linux-x86_64", "macos-arm64"];
        let area = |unit: &str| json!({"unit":unit,"platforms":platforms});
        for (repo, units) in [
            (STD, json!([])),
            ("hgl-ai", json!([])),
            ("hgl-ai", json!([area("kit")])),
            ("hgl-ai", json!([area("contracts"), area("kit")])),
        ] {
            for (landed_first, restart) in
                [(true, false), (false, false), (true, true), (false, true)]
            {
                let (memory, _) = fleet();
                let mut site = Site::new(&memory, LINUX).await;
                let root = site.root.path().canonicalize().unwrap();
                let tree = Path::new("tests/support/tree").canonicalize().unwrap();
                std::os::unix::fs::symlink(tree, root.join("tree")).unwrap();
                fs::write(root.join("list.json"), "[]").unwrap();
                let mut landing = landed(&head);
                landing.env.about.as_mut().unwrap().repo = Some(repo.into());
                landing.body["units"] = units.clone();
                let about = landing.env.about.clone().unwrap();
                let issue = about.issue.unwrap();
                let end = json!({"env":{"id":"decision","kind":"evt.coordinator.decision","v":2,
                    "time":"20261218T172001Z","sender":"coordinator","about":{"repo":repo,"issue":issue}},
                    "body":{"action":"landed","state":"applied","trigger":0}});
                let place = hgl_ai_kit::Place::new("EVT", 2);
                let end = Message::decode(end.to_string().as_bytes(), place).unwrap();
                let (first, second) = if landed_first {
                    (&landing, &end)
                } else {
                    (&end, &landing)
                };
                site.worker.handle(site.h.clone(), first).await.unwrap();
                assert!(!root.join("removed").exists());
                if restart {
                    let mut lane = Lane::for_shell(site.worker.lane.cfg.clone()).await.unwrap();
                    lane.exec = site.worker.lane.exec.clone();
                    site.worker = Worker::new(lane);
                    site.worker.reconcile_runs(site.h.clone()).await.unwrap();
                    assert!(!root.join("removed").exists());
                }
                // The hub gives an event again whose answer was lost.
                for event in [second, second, first] {
                    site.worker.handle(site.h.clone(), event).await.unwrap();
                }
                assert_eq!(
                    fs::read_to_string(root.join("removed")).unwrap(),
                    format!("{LINUX}={repo}={issue}\n"),
                    "{units} {landed_first} {restart}"
                );
                assert!(records(site.h.as_ref()).await.unwrap().is_empty());
                let claims = site.h.doc_keys(landing::CLAIMS).await.unwrap();
                assert!(claims.is_empty(), "{claims:?}");
            }
        }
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
        landing.body["units"] = json!(
            ["kit", "demo", "contracts"].map(|unit| json!({"unit":unit,"platforms":platforms}))
        );
        site.worker.handle(site.h.clone(), &landing).await.unwrap();
        let mut claims = site.h.doc_keys(landing::CLAIMS).await.unwrap();
        claims.sort();
        let ids = platforms.map(|p| next_id(&landing, &format!("demo-{p}")));
        let mut expected = ids.map(|id| landing::claim_doc(&id));
        expected.sort();
        assert_eq!(claims, expected);
    }
}
