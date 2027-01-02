//! The real lane makes a program of landed main, beside builds of changes with its tree.
use super::*;
use crate::lane::programs::{Ask, Maker, Row};

const RECIPE: &str = "[[step]]\nname='lint'\nrun='lint'\n\
    [[step]]\nname='generate'\nrun='generate'\n\
    [[step]]\nname='build'\nrun='build'\nneeds=['step:generate']\n\
    artifacts=['out/bin/*','out/lib/*']\n";

fn mode(file: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
}

async fn site() -> Site {
    site_of(RECIPE).await
}

async fn site_of(recipe: &str) -> Site {
    let site = Site::new(recipe).await;
    let unit = site.root.path().join("task/src/units/demo");
    fs::write(unit.join("tests.toml"), "repo='hgl-ai'\nstep=[]\n").unwrap();
    for file in ["out/bin/democ", "out/bin/other", "out/lib/core"] {
        let file = unit.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "bytes").unwrap();
    }
    mode(&unit.join("out/bin/democ"), 0o755);
    site
}

/// The name of its directory on the disk.
fn folder(of: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(of))
}

fn row() -> Row {
    serde_json::from_value(json!({"name":"democ","unit":"demo","step":"build",
        "file":"out/bin/democ","with":["out/lib"]}))
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn passes_of_unlanded_changes_give_no_program_and_main_is_built_anew() {
    let site = site().await;
    let rules = site.memory.connect("rules");
    let programs = json!({"turn_programs":{"hgl-ai":[{"name":"democ","unit":"demo",
        "step":"build","file":"out/bin/democ","with":["out/lib"],"for":"Compiles."}]}});
    rules.doc_create("doc.rules.rules", programs).await.unwrap();
    let steps = Arc::new(Mutex::new(Vec::new()));
    let seen = steps.clone();
    site.run(move |ws, step, _, _| {
        let env = |name: &str| {
            let found = step.env.iter().find(|(key, _)| key == name);
            found.map(|(_, value)| value.clone())
        };
        let cold = env("HGL_AI_BUILD_COLD").as_deref() == Some("1");
        seen.lock()
            .unwrap()
            .push((step.name.clone(), ws.build.clone(), cold));
        Script::pass()
    });
    let tests = [("hgl-ai".to_owned(), 1)].into();
    site.worker.slots.resize(1, tests);
    for (id, purpose) in [(FIRST, "ready"), (SECOND, "iterate"), (THIRD, "gate")] {
        let mut ask = site.ask(id);
        ask["purpose"] = purpose.into();
        ask["asked"]["request"]["body"]["purpose"] = purpose.into();
        if purpose == "gate" {
            ask["base"] = crate::lane::scripted::MAIN.into();
            ask["asked"]["request"]["body"]["base"] = ask["base"].clone();
            ask["asked"]["request"]["env"]["about"] = json!({"repo":"hgl-ai","issue":12});
        }
        site.worker.submit(site.h.clone(), ask).await.unwrap();
        let row = site.ended(id).await;
        assert_eq!(row["status"], "pass", "{row}");
        site.worker.drained().await;
    }
    let named = |w: &hgl_ai_kit::hub::memory::Write| w.name.starts_with("doc.builder.program.");
    assert!(!site.memory.writes().iter().any(named));
    steps.lock().unwrap().clear();

    // Main now has the same commit and the same tree.
    *site.script.main.lock().unwrap() = Some(HEAD);
    let follow = {
        let (worker, h) = (site.worker.clone(), site.h.clone());
        tokio::spawn(async move { worker.follow_programs(&h).await })
    };
    let of = crate::lane::programs::key("hgl-ai", &site.worker.lane.platform(), "democ").unwrap();
    let mut docs = site
        .h
        .doc_watch(&format!("doc.builder.program.{of}"))
        .await
        .unwrap();
    let doc = loop {
        let doc = docs.next().await.unwrap().unwrap().value;
        assert!(doc["failed"].is_null(), "{doc}");
        if !doc["kept"].is_null() {
            break doc;
        }
    };
    follow.abort();
    assert_eq!(doc["kept"]["main_sha"], HEAD);
    let steps = steps.lock().unwrap().clone();
    let names: Vec<_> = steps.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(names, ["generate", "build"]);
    let build = &steps[0].1;
    assert!(steps.iter().all(|(_, dir, cold)| dir == build && *cold));
    // A directory of this build alone, and no shared download.
    let (_, id) = build.rsplit_once("/build/").unwrap();
    assert!(![FIRST, SECOND, THIRD].contains(&id));
    assert_eq!(*site.script.apart.lock().unwrap(), [build.as_str()]);
    // It is no build for anyone else.
    assert!(site.h.doc_get(&key(id)).await.unwrap().is_none());
    let digest = doc["kept"]["digest"].as_str().unwrap();
    let tar = site.worker.lane.cfg.root.join("programs").join(folder(&of));
    let tar = fs::read(tar.join(digest)).unwrap();
    assert_eq!(doc["kept"]["size"], tar.len());
    let has = |name: &str| tar.windows(name.len()).any(|part| part == name.as_bytes());
    assert!(has("out/bin/democ") && has("out/lib/core") && !has("other"));
}

#[tokio::test(start_paused = true)]
async fn a_failed_step_is_the_reason_and_its_log_stays() {
    let site = site().await;
    *site.script.main.lock().unwrap() = Some(HEAD);
    site.run(|_, _, _, _| StepRun {
        exit: Some(1),
        ..Script::pass()
    });
    let lane = &site.worker.lane;
    let ask = Ask {
        id: FIRST.into(),
        repo: "hgl-ai".into(),
        main_sha: HEAD.into(),
        row: row(),
    };
    let error = lane.build(&ask, &Cancel::default()).err().unwrap();
    assert!(
        error.to_string().starts_with("step generate failed"),
        "{error}"
    );
    let of = crate::lane::programs::key("hgl-ai", &lane.platform(), "democ").unwrap();
    let log = lane
        .cfg
        .root
        .join("programs")
        .join(folder(&of))
        .join("failed-log");
    assert!(log.join("generate.log").is_file());
    assert!(!lane.cfg.root.join("logs").join(FIRST).exists());
}

#[tokio::test(start_paused = true)]
async fn a_look_finds_the_tip_and_which_commits_main_has() {
    let site = site().await;
    let main = crate::lane::scripted::MAIN;
    let gone = "0".repeat(40);
    site.script.gone.lock().unwrap().push(gone.clone());
    let commits = [HEAD.to_owned(), gone];
    let seen = site.worker.lane.look("hgl-ai", &commits, &[row()]).unwrap();
    assert_eq!(seen.tip, main);
    assert_eq!(seen.landed, [(HEAD.to_owned(), 1)].into());
    assert!(seen.elsewhere.is_empty());
}

/// The build of `row` at the tip of main.
fn build(site: &Site) -> Result<crate::lane::programs::Built> {
    *site.script.main.lock().unwrap() = Some(HEAD);
    let ask = Ask {
        id: FIRST.into(),
        repo: "hgl-ai".into(),
        main_sha: HEAD.into(),
        row: row(),
    };
    site.worker.lane.build(&ask, &Cancel::default())
}

#[tokio::test(start_paused = true)]
async fn two_artifacts_with_one_path_give_no_program() {
    let recipe = RECIPE.replace("'out/lib/*'", "'out/lib/*','$HGL_AI_BUILD_DIR/out/bin/*'");
    let site = site_of(&recipe).await;
    site.run(|ws, _, _, _| {
        let other = Path::new(&ws.build).join("out/bin/democ");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "another program").unwrap();
        mode(&other, 0o755);
        Script::pass()
    });
    let error = build(&site).err().expect("one of the two was taken");
    assert_eq!(
        error.to_string(),
        "step build failed: artifact left out: democ has the path of another artifact, out/bin/democ"
    );
}

#[tokio::test(start_paused = true)]
async fn a_file_that_cannot_be_run_is_no_program() {
    let site = site().await;
    build(&site).unwrap();
    let file = site.root.path().join("task/src/units/demo/out/bin/democ");
    mode(&file, 0o644);
    let error = build(&site).err().expect("it was taken");
    assert_eq!(
        error.to_string(),
        "out/bin/democ of step build is not executable"
    );
}
