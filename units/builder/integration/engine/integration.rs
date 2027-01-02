//! One real local run against played neighbours.
use crate::{
    lane::Lane,
    program::executable,
    service::{Builder, Worker},
};
use hgl_ai_kit::{
    Reply, State,
    testing::player::{Contracts, Player},
};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
pub(crate) mod sdk;

const POOLED: &str = "host-a=hgl-ai=9300000000000000000";

pub(crate) fn git(src: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Example",
            "-c",
            "user.email=example@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(src)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

pub(crate) fn mkfifo(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// Do `work`, whose command writes a line to the new pipe `path` and then waits: `then`
/// gets the line and must let it end, and checks nothing before that. The line, and what
/// `work` gave.
pub(crate) fn during<T: std::fmt::Debug + Send>(
    path: &Path,
    work: impl FnOnce() -> T + Send,
    then: impl FnOnce(&str),
) -> (String, T) {
    use std::io::{BufRead as _, Write as _};
    mkfifo(path);
    // Both ends are open before the work starts. If it ends without its command, also by a
    // panic, the reader gets its result or the end of the file.
    let hold = fs::File::options().read(true).write(true).open(path);
    let hold = hold.unwrap();
    let events = fs::File::open(path).unwrap();
    let mut end = fs::File::options().write(true).open(path).unwrap();
    drop(hold);
    std::thread::scope(|s| {
        let work = s.spawn(move || {
            let done = work();
            let _ = writeln!(end, "no command: {:.4000}", format!("{done:?}"));
            done
        });
        let mut line = String::new();
        std::io::BufReader::new(&events)
            .read_line(&mut line)
            .unwrap();
        line.truncate(line.trim_end().len());
        then(&line);
        (line, work.join().unwrap())
    })
}

async fn ask(player: &mut Player, example: &Value) -> Value {
    let (id, _) = player.give(example, false).unwrap();
    player.hub.until(|_| player.reply(&id).is_some()).await;
    let (_, reply) = Reply::of(&player.reply(&id).unwrap().body).unwrap();
    assert_ne!(reply.state, State::Refused, "{reply:?}");
    reply.value.unwrap()
}
#[tokio::test]
async fn builds_packs_and_hands_off_without_testing() {
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let src = root.join("src");
    let unit = src.join("units/demo");
    fs::create_dir_all(unit.join("src")).unwrap();
    fs::create_dir_all(unit.join("tests/proof")).unwrap();
    fs::write(
        unit.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        unit.join("Cargo.lock"),
        "version=3\n[[package]]\nname='demo'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(unit.join("src/lib.rs"), "").unwrap();
    fs::write(unit.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        unit.join("tests/proof/main.rs"),
        r#"#[test]
fn never_executed() {
    std::fs::write("TESTED", b"ran").unwrap();
    panic!("the builder ran a test");
}
"#,
    )
    .unwrap();
    fs::write(
        unit.join("unit.toml"),
        "name='demo'\nconsumes=['note.build.v1']\n",
    )
    .unwrap();
    for owner in ["roles", "bridge"] {
        fs::create_dir_all(src.join("contracts").join(owner)).unwrap();
    }
    fs::write(
        src.join("contracts/roles/note.build.v1.schema.json"),
        r#"{"$ref":"../bridge/shared.v1.schema.json#/properties"}"#,
    )
    .unwrap();
    let imported = src.join("contracts/bridge/shared.v1.schema.json");
    fs::write(&imported, "{}").unwrap();
    fs::write(
        unit.join("recipe.toml"),
        r#"
repo="hgl-ai"
unit="demo"
[[step]]
name="lint"
run="true"
[[step]]
name="compile"
needs=["step:lint"]
parser="cargo"
run="cargo build --offline --locked --bins --tests --message-format=json && printf demo > $HGL_AI_BUILD_DIR/demo && chmod +x $HGL_AI_BUILD_DIR/demo"
artifacts=["$HGL_AI_BUILD_DIR/demo"]
"#,
    )
    .unwrap();
    fs::write(
        unit.join("tests.toml"),
        "[[step]]\nname='test'\nrun='touch TESTED; exit 1'\n",
    )
    .unwrap();
    fs::create_dir_all(unit.join("scripts")).unwrap();
    for i in 0..=crate::exec::ARTIFACT_FILES {
        fs::write(unit.join(format!("scripts/fixture {i}")), i.to_string()).unwrap();
    }
    std::os::unix::fs::symlink("fixture 100", unit.join("scripts/link")).unwrap();
    git(&src, &["init", "-b", "main"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-m", "demo"]);
    git(&src, &["remote", "add", "origin", "."]);
    git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    git(&src, &["switch", "-c", "topic"]);
    fs::write(unit.join("src/lib.rs"), "// A change of the unit.\n").unwrap();
    git(&src, &["commit", "-am", "change"]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    let support = Path::new("tests/support").canonicalize().unwrap();
    let tree = root.join("tree");
    std::os::unix::fs::symlink(support.join("tree"), &tree).unwrap();
    let checks = support.join("checks");
    let play_tree = |key: &str| {
        fs::write(
            root.join("response.json"),
            json!({"key":key,"dir":root}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join("free.json"),
            json!({"key":key,"freed":true}).to_string(),
        )
        .unwrap();
    };
    play_tree("host-a=hgl-ai=12");
    fs::write(root.join("list.json"),json!([{"key":"host-a=hgl-ai=12","host":"host-a","kind":"task","task":{"repo":"hgl-ai","issue":12}}]).to_string()).unwrap();
    let examples = examples::Examples::new();
    let roots = examples.roots();
    assert!(examples.manifest().is_file());
    let mut p = Player::new(&roots).unwrap();
    let hub = p.connect("builder");
    let cfg: crate::lane::Settings = serde_json::from_value(json!({
        "host": "host-a",
        "root": root.join("service"),
        "tree": tree,
        "checks": checks,
        "toolchain": "example",
        "judge_repository": "hgl-ai"
    }))
    .unwrap();
    let worker = Worker::new(Lane::new(cfg).await.unwrap());
    let ownership = worker.start(hub.clone()).await.unwrap();
    let service = Builder::service(hub.clone())
        .start(Builder::new(
            Contracts::open(&roots).unwrap(),
            worker.clone(),
        ))
        .await
        .unwrap();
    let mut req: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/req.builder.run.v2.examples/ok/ready.json"
    ))
    .unwrap();
    for key in ["repo", "head"] {
        let value = if key == "repo" { "hgl-ai" } else { &head };
        req["env"]["about"][key] = value.into();
        req["body"][key] = value.into();
    }
    let id = ask(&mut p, &req).await["id"].clone();
    p.hub
        .until(|h| {
            h.stored().iter().any(|s| {
                matches!(
                    s.subject.as_str(),
                    "evt.builder.built" | "evt.builder.not_run"
                )
            })
        })
        .await;
    let events: Vec<_> = p
        .hub
        .stored()
        .into_iter()
        .filter(|s| s.subject.starts_with("evt.builder.") && s.subject != "evt.builder.up")
        .map(|s| s.decode().unwrap())
        .collect();
    let result = events.last().unwrap();
    assert_eq!(result.body["status"], "pass", "{}", result.body);
    assert_eq!(result.body["id"], id);
    assert_eq!(result.body["head"], head);
    assert_eq!(result.body["test"], json!({"release":true}));
    let first = events.first().unwrap();
    assert_eq!(first.env.kind, "evt.builder.progress");
    assert_eq!(
        first.body["fields"][0],
        json!({"name":"steps","value":0,"total":7})
    );
    assert!(
        first.body["fields"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["name"] != "step")
    );
    assert!(!root.join("tmp").join(id.as_str().unwrap()).exists());
    assert_eq!(
        events
            .iter()
            .filter(|m| m.env.kind == "evt.builder.built")
            .count(),
        1
    );
    for event in events {
        let errors = p
            .contracts
            .check(&format!("{}.v1", event.env.kind), &event.to_json());
        assert!(errors.is_empty(), "{errors:?} {}", event.body);
    }
    assert!(!unit.join("TESTED").exists());
    let packed = root
        .join("service/artifacts")
        .join(id.as_str().unwrap())
        .join("pack");
    for name in [
        "scripts/fixture 100",
        "scripts/link",
        "bin/demo",
        "tests/proof",
        "tests.toml",
        "test-sources/proof/main.rs",
        "tests/demo",
        "tests/demo.bin",
    ] {
        assert!(packed.join(name).is_file(), "missing {name}");
    }
    assert_eq!(
        fs::read_to_string(root.join("build/checked")).unwrap(),
        "change\ncontracts\nunits\nliterals\n"
    );
    let mut read = p
        .contracts
        .examples("req.builder.artifact.v1")
        .unwrap()
        .0
        .remove(0)
        .value;
    read["body"] = json!({"id":id,"step":"artifacts/compile/demo"});
    let got = ask(&mut p, &read).await;
    assert_eq!(got["data"], "ZGVtbw==");
    assert_ne!(got["mode"].as_u64().unwrap() & 0o111, 0);
    // Another request gets its own result and points to the original
    // work. A superseding fresh build invalidates both answers. A worker
    // asks here, by the envelope that the bridge gave (hgl-ai#2652).
    let bridge: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/bridge-asks.json")).unwrap();
    let mut req = bridge[0].clone();
    for part in ["about", "seat_parts"] {
        req["env"][part]["repo"] = "hgl-ai".into();
        req["env"][part]["issue"] = 12.into();
    }
    req["env"]["about"]["head"] = head.clone().into();
    req["body"]["repo"] = "hgl-ai".into();
    req["body"]["issue"] = 12.into();
    req["body"]["head"] = head.clone().into();
    req["body"]["id"] = "20261218-163500-4c2a20".into();
    let second = ask(&mut p, &req).await["id"].clone();
    wait_result(&p, &second).await;
    let doc = hub
        .doc_get(&format!("doc.builder.build.{}", second.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["reused"]["from"], id);
    let built = p.hub.stored().last().unwrap().decode().unwrap();
    assert_eq!(built.body["notify_parts"], req["env"]["seat_parts"]);
    let errors = p.contracts.check("evt.builder.built.v2", &built.to_json());
    assert!(built.env.v == 2 && errors.is_empty(), "{errors:?}");
    assert!(
        p.contracts
            .check("doc.builder.build.v2", &doc.value)
            .is_empty()
    );
    let mut fresh = p
        .contracts
        .examples("override.builder.v2")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.value["body"]["way"] == "fresh")
        .unwrap()
        .value;
    fresh["body"]["item"]["id"] = second.clone();
    let (ask_id, _) = p.give(&fresh, false).unwrap();
    p.hub.until(|_| p.reply(&ask_id).is_some()).await;
    let (_, outcome) = Reply::of(&p.reply(&ask_id).unwrap().body).unwrap();
    assert_ne!(outcome.state, State::Refused, "{outcome:?}");
    // The first request had another asker, whose answer is replaced too (hgl-ai#3847).
    let record = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
        let sent = hub.stored();
        let mut sent = sent.iter().filter(|s| s.subject == "evt.builder.override");
        sent.next().map(|s| s.decode().unwrap().body)
    };
    p.hub.until(|hub| record(hub).is_some()).await;
    let changed = record(&p.hub).unwrap();
    let answer = &changed["after"]["answers"][0];
    assert!(answer.is_string(), "{changed}");
    wait_result(&p, answer).await;
    let original = hub
        .doc_get(&format!("doc.builder.build.{}", id.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    let new = &original.value["replaced"]["by"];
    assert!(new.is_string());
    wait_result(&p, new).await;
    let mut again = p
        .contracts
        .examples("req.builder.again.v2")
        .unwrap()
        .0
        .remove(0)
        .value;
    again["body"]["id"] = second;
    let third = ask(&mut p, &again).await["id"].clone();
    wait_result(&p, &third).await;
    let last = hub
        .doc_get(&format!("doc.builder.build.{}", third.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&last.value["reused"]["from"], new);
    worker.drained().await;
    let released: Vec<Value> = fs::read_to_string(root.join("freed"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        released,
        [&id, &doc.value["id"], new, answer, &third]
            .map(|id| json!({"key":"host-a=hgl-ai=12","user":{"kind":"build","build":id}}))
    );
    // The gate states the same work under its own commit, and may not point to
    // the intermediate statement. The build of main has a stamp, so it is new work.
    let examples = p.contracts.examples("req.builder.run.v2").unwrap().0;
    let mut artifact_id = Value::Null;
    for (purpose, key) in [("gate", "host-a=hgl-ai=12=gate"), ("artifact", POOLED)] {
        play_tree(key);
        let mut next = examples
            .iter()
            .find(|e| {
                e.value["body"]["purpose"] == purpose
                    && (purpose != "gate" || e.value["env"]["about"]["issue"].is_null())
            })
            .unwrap()
            .value
            .clone();
        next["body"]["unit"] = "demo".into();
        next["body"]["head"] = head.clone().into();
        next["body"]["platform"] = std::env::consts::OS.into();
        next["body"]["arch"] = std::env::consts::ARCH.into();
        if purpose == "gate" {
            next["env"]["about"]["repo"] = "hgl-ai".into();
            next["body"]["repo"] = "hgl-ai".into();
            next["env"]["about"]["head"] = head.clone().into();
            next["env"]["about"]["pr"] = 12.into();
            next["body"]["issue"] = 12.into();
            next["body"]["base"] = base.clone().into();
        } else {
            // An artifact is of main.
            git(&src, &["update-ref", "refs/heads/main", &head]);
            git(&src, &["update-ref", "refs/remotes/origin/main", &head]);
            next["body"]["cold"] = false.into();
        }
        let asked = ask(&mut p, &next).await["id"].clone();
        wait_result(&p, &asked).await;
        worker.drained().await;
        let d = hub
            .doc_get(&format!("doc.builder.build.{}", asked.as_str().unwrap()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.value["status"], "pass", "{}", d.value);
        let expected = if purpose == "gate" { &base } else { &head };
        assert_eq!(&d.value["base_sha"], expected);
        assert_eq!(d.value["head"], head);
        assert_eq!(d.value["purpose"], purpose);
        if purpose == "gate" {
            assert_eq!(&d.value["reused"]["from"], new);
            assert!(!root.join("copy.json").exists(), "Ready covered the merge");
        } else {
            assert!(d.value["reused"].is_null(), "{}", d.value);
            assert_eq!(d.value["version"], head);
            artifact_id = asked;
        }
    }
    assert_eq!(
        fs::read_to_string(root.join("build/checked")).unwrap(),
        "change\ncontracts\nunits\nliterals\ncontracts\nunits\nliterals\n"
    );
    let example = p
        .contracts
        .examples("override.builder.v2")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.value["body"]["way"] == "without")
        .unwrap()
        .value;
    for omitted in ["lint", "checks-units", "pack"] {
        let mut request = example.clone();
        request["env"]["id"] = format!("omit-{omitted}").into();
        request["body"]["item"]["id"] = artifact_id.clone();
        request["body"]["value"] = omitted.into();
        let (ask_id, _) = p.give(&request, false).unwrap();
        p.hub.until(|_| p.reply(&ask_id).is_some()).await;
        let (_, outcome) = Reply::of(&p.reply(&ask_id).unwrap().body).unwrap();
        assert_ne!(outcome.state, State::Refused, "{outcome:?}");
        worker.drained().await;
        let events = p.hub.stored();
        let result = events
            .iter()
            .filter(|s| s.subject == "evt.builder.built")
            .map(|s| s.decode().unwrap())
            .find(|m| m.body["without"] == omitted)
            .unwrap();
        assert_eq!(result.body["status"], "pass", "{}", result.body);
        let rows = result.body["steps"].as_array().unwrap();
        let skipped = rows.iter().find(|r| r["name"] == omitted).unwrap();
        assert_eq!(skipped["status"], "skipped");
        assert_eq!(skipped["reason"], "left out by the override (without)");
        assert!(
            rows.iter()
                .any(|r| r["name"] == "compile" && r["status"] == "pass")
        );
    }
    // Use the contract's distinct task and PR numbers with this checkout.
    let mut gate = examples
        .iter()
        .find(|e| e.file.ends_with("gate-task.json"))
        .unwrap()
        .value
        .clone();
    gate["body"]["repo"] = "hgl-ai".into();
    gate["env"]["about"]["repo"] = "hgl-ai".into();
    gate["body"]["unit"] = "demo".into();
    gate["body"]["base"] = base.clone().into();
    gate["body"]["head"] = head.clone().into();
    gate["body"]["platform"] = std::env::consts::OS.into();
    gate["body"]["arch"] = std::env::consts::ARCH.into();
    gate["env"]["about"]["head"] = head.clone().into();
    assert_eq!(gate["env"]["about"]["issue"], 12);
    assert_eq!(gate["env"]["about"]["pr"], 34);
    assert_eq!(gate["body"]["issue"], 34);
    gate["body"]["cold"] = true.into();
    play_tree("host-a=hgl-ai=12=gate");
    let gate_id = ask(&mut p, &gate).await["id"].clone();
    wait_result(&p, &gate_id).await;
    worker.drained().await;
    let copy: Value = serde_json::from_slice(&fs::read(root.join("copy.json")).unwrap()).unwrap();
    assert_eq!(copy["purpose"], "gate");
    assert_eq!(copy["task"]["issue"], 12);
    assert_eq!(copy["merge"], json!({"head":head,"base":base}));
    let events: Vec<_> = p
        .hub
        .stored()
        .into_iter()
        .filter(|s| {
            matches!(
                s.subject.as_str(),
                "evt.builder.progress" | "evt.builder.built" | "evt.builder.not_run"
            )
        })
        .map(|s| s.decode().unwrap())
        .filter(|m| m.body["id"] == gate_id || m.body["work"]["id"] == gate_id)
        .collect();
    let (built, progress) = events.split_last().unwrap();
    assert_eq!(built.env.kind, "evt.builder.built", "{}", built.body);
    assert_eq!(built.body["status"], "pass", "{}", built.body);
    let about = built.env.about.as_ref().unwrap();
    assert_eq!(about.issue, Some(12));
    assert_eq!(about.pr, Some(34));
    assert!(!progress.is_empty());
    for event in progress {
        assert_eq!(event.env.kind, "evt.builder.progress");
        assert_eq!(event.body["task"], copy["task"]);
    }
    play_tree("host-a=hgl-ai=12");
    let mut probe = req.clone();
    probe["body"]["id"] = "20261218-163500-4c2a23".into();
    probe["body"]["purpose"] = "custom".into();
    probe["body"]["for"] = artifact_id;
    probe["body"]["steps"] = json!(["compile"]);
    probe["body"]["worktree_trigger"] = "manual".into();
    probe["body"]["test"] = json!({"steps":["probe-recipe"]});
    let custom = ask(&mut p, &probe).await["id"].clone();
    wait_result(&p, &custom).await;
    worker.drained().await;
    let result = hub
        .doc_get(&format!("doc.builder.build.{}", custom.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(result["status"], "pass", "{result}");
    assert_eq!(result["test"], probe["body"]["test"]);
    let rows = result["steps"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["name"] == "compile" && r["status"] == "pass")
    );
    assert!(
        !rows
            .iter()
            .any(|r| r["name"] == "lint" || r["name"].as_str().unwrap().starts_with("checks-"))
    );
    // No change to the unit or to its directly named contract. A
    // transitive input did change on main, so it must do new work. Here main has the
    // contract and not yet the unit's change.
    git(&src, &["switch", "-C", "main", &base]);
    fs::write(imported, r#"{"title":"other"}"#).unwrap();
    git(&src, &["commit", "-am", "new contract"]);
    git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(&src, &["switch", "topic"]);
    git(&src, &["merge", "-m", "main", "main"]);
    let changed = git(&src, &["rev-parse", "HEAD"]);
    req["body"]["head"] = changed.clone().into();
    req["env"]["about"]["head"] = changed.into();
    req["body"]["id"] = "20261218-163500-4c2a22".into();
    let fourth = ask(&mut p, &req).await["id"].clone();
    wait_result(&p, &fourth).await;
    worker.drained().await;
    let different = hub
        .doc_get(&format!("doc.builder.build.{}", fourth.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(different.value["status"], "pass", "{}", different.value);
    assert!(different.value["reused"].is_null());
    service.stop().await.unwrap();
    ownership.abort();
}

async fn wait_result(p: &Player, id: &Value) {
    p.hub
        .until(|h| {
            h.stored().iter().any(|s| {
                matches!(
                    s.subject.as_str(),
                    "evt.builder.built" | "evt.builder.not_run"
                ) && s.decode().unwrap().body["id"] == *id
            })
        })
        .await;
}
pub(crate) use crate::examples;

#[tokio::test]
async fn unit_version_follows_the_first_parent_of_a_landing() {
    let place = tempfile::tempdir().unwrap();
    let src = place.path().canonicalize().unwrap();
    let cfg=serde_json::from_value(json!({"host":"host-a","root":src.join("service"),"tree":"unused","checks":"unused","toolchain":"example"})).unwrap();
    let lane = Lane::new(cfg).await.unwrap();
    git(&src, &["init", "-b", "main"]);
    git(&src, &["commit", "--allow-empty", "-m", "base"]);
    git(&src, &["checkout", "-b", "change"]);
    fs::create_dir_all(src.join("units/demo")).unwrap();
    fs::write(src.join("units/demo/file"), "changed").unwrap();
    git(&src, &["add", "units/demo"]);
    git(&src, &["commit", "-m", "demo"]);
    git(&src, &["checkout", "main"]);
    git(&src, &["merge", "--no-ff", "-m", "land", "change"]);
    let landed = git(&src, &["rev-parse", "HEAD"]);
    git(&src, &["commit", "--allow-empty", "-m", "later"]);
    assert_eq!(
        lane.version(src.to_str().unwrap(), "units/demo").unwrap(),
        landed
    );
}

/// A kit change that refreshes the units' locks builds no artifact, so no release may ask
/// for one of that commit (hgl-ai#2689).
#[tokio::test]
async fn a_lock_refresh_of_the_kit_makes_no_version_of_a_unit() {
    let place = tempfile::tempdir().unwrap();
    let src = place.path().canonicalize().unwrap();
    let cfg = json!({"host":"host-a","root":src.join("service"),"tree":"unused",
        "checks":"unused","toolchain":"example"});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    git(&src, &["init", "-b", "main"]);
    let list = "[[release]]\n[[release.platform]]\nname='linux-x86_64'\nunits=['demo','release']\n";
    // Each lands as a merge of its branch, as the lander does it.
    let mut n = 0;
    let mut land = |files: &[&str]| {
        n += 1;
        git(&src, &["switch", "-q", "-C", "change"]);
        for file in files {
            let path = src.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let text = match file.ends_with("release.toml") {
                true => list.to_owned(),
                false => n.to_string(),
            };
            fs::write(path, text).unwrap();
        }
        git(&src, &["add", "units", "kit"]);
        git(&src, &["commit", "-m", "change"]);
        git(&src, &["switch", "-q", "main"]);
        git(&src, &["merge", "-q", "--no-ff", "-m", "land", "change"]);
        let head = git(&src, &["rev-parse", "HEAD"]);
        let dir = src.to_str().unwrap();
        let version = lane.version(dir, "units/demo").unwrap();
        let packages = lane.package_versions(dir, &head).unwrap();
        assert_eq!(packages["linux-x86_64"]["demo"], version);
        (head, version)
    };
    git(&src, &["commit", "--allow-empty", "-m", "base"]);
    let lock = "units/demo/Cargo.lock";
    let kit = ["kit/Cargo.toml", "kit/Cargo.lock", lock];
    let (first, version) = land(&["units/demo/a", lock, "kit/a", "units/release/release.toml"]);
    assert_eq!(version, first);
    assert_eq!(land(&kit).1, first);
    assert_eq!(land(&kit).1, first);
    // The unit's own change of its lock is a landing of the unit.
    let (own, version) = land(&[lock]);
    assert_eq!(version, own);
    assert_eq!(land(&kit).1, own);
    let (next, version) = land(&["units/demo/a"]);
    assert_eq!(version, next);
    // Where the kit's version is asked for, it is as ever.
    let (last, _) = land(&kit);
    assert_eq!(lane.version(src.to_str().unwrap(), "kit").unwrap(), last);
}

#[tokio::test]
async fn restart_releases_only_the_tree_owned_by_the_interrupted_build() {
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let tree = root.join("tree");
    std::os::unix::fs::symlink(
        Path::new("tests/support/tree").canonicalize().unwrap(),
        &tree,
    )
    .unwrap();
    let cfg = serde_json::from_value(
        json!({"host":"host-a","root":root,"tree":tree,"checks":"unused","toolchain":"example"}),
    )
    .unwrap();
    let lane = Lane::new(cfg).await.unwrap();
    let id = "20261218-163500-4c2a19";
    let user = json!({"kind":"build","build":id});
    let key = "host-a=demo=12=debug";
    fs::write(
        root.join("response.json"),
        json!({"key":key,"dir":root}).to_string(),
    )
    .unwrap();
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-b", "main"]);
    git(&src, &["commit", "--allow-empty", "-m", "debug"]);
    git(&src, &["remote", "add", "origin", "."]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    let mut record = json!({"id":id,"host":"host-a","repo":"demo","issue":12,"head":head,"purpose":"iterate","asked":{"request":{"body":{"tree":key}}},"status":"running","taking_tree":true,"unit":"demo","platform":"linux","arch":"x86_64","executor":"local","started_at":"20261218T163500Z","steps":[],"log_dir":"","v":1});
    lane.take(&record, &Default::default()).unwrap();
    let copy: Value = serde_json::from_slice(&fs::read(root.join("copy.json")).unwrap()).unwrap();
    assert_eq!(
        copy,
        json!({"task":{"repo":"demo","issue":12},"purpose":"debug","user":user,"at":head})
    );
    fs::write(
        root.join("free.json"),
        json!({"key":key,"freed":true}).to_string(),
    )
    .unwrap();
    fs::write(root.join("list.json"),json!([
        {"key":"host-a=demo=12","host":"host-a","user":{"kind":"build","build":"20261218-163500-4c2a20"}},
        {"key":"host-b=demo=12=debug","host":"host-b","user":user},
        {"key":key,"host":"host-a","user":user}
    ]).to_string()).unwrap();
    let fixtures = examples::Examples::new();
    let p = Player::new(&fixtures.roots()).unwrap();
    let h = p.connect("builder");
    let name = format!("doc.builder.build.{id}");
    record["asked"]["request"]["body"]["head"] = head.into();
    h.doc_create(&name, record).await.unwrap();
    let worker = Worker::new(lane);
    worker.reconcile_runs(h.clone()).await.unwrap();
    worker.reconcile_runs(h.clone()).await.unwrap();
    assert_eq!(
        h.doc_get(&name).await.unwrap().unwrap().value["status"],
        "not-run"
    );
    let free: Value = serde_json::from_slice(&fs::read(root.join("freed")).unwrap()).unwrap();
    assert_eq!(free, json!({"key":key,"user":user}));
}

#[tokio::test]
async fn tree_free_names_the_build_and_handles_replay_and_refusal() {
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let tree = root.join("tree");
    std::os::unix::fs::symlink(
        Path::new("tests/support/tree").canonicalize().unwrap(),
        &tree,
    )
    .unwrap();
    let fixtures = examples::Examples::new();
    let mut contracts = Contracts::open(&fixtures.roots()).unwrap();
    let (examples, _) = contracts.examples("cmd.tree.free.v1").unwrap();
    let mut in_use = std::collections::BTreeSet::new();
    for ex in examples {
        let mut case = ex.value;
        let request = &mut case["request"];
        let key = request["key"].as_str().unwrap().to_owned();
        let host = key.split_once('=').unwrap().0;
        let cfg = serde_json::from_value(
            json!({"host":host,"root":root,"tree":tree,"checks":"unused","toolchain":"example"}),
        )
        .unwrap();
        let lane = Lane::new(cfg).await.unwrap();
        // The already-free and in-use examples use other kinds of
        // caller. This unit only releases a build's claim.
        let id = request["user"]["build"]
            .as_str()
            .unwrap_or("20261219-090500-ab12cd")
            .to_owned();
        request["user"] = json!({"kind":"build","build":id});
        assert!(contracts.check("cmd.tree.free.v1", &case).is_empty());
        fs::write(root.join("free.json"), case["result"].to_string()).unwrap();
        fs::write(root.join("free.exit"), case["exit"].to_string()).unwrap();
        let result = lane.free(&key, &id);
        let actual: Value = serde_json::from_slice(&fs::read(root.join("freed")).unwrap()).unwrap();
        fs::remove_file(root.join("freed")).unwrap();
        assert_eq!(actual, case["request"]);
        if case["exit"] == 0 {
            assert!(result.unwrap(), "{case}");
        } else if case["result"]["code"] == "in-use" {
            // Without a holder this build can still have the tree.
            let named = case["result"]["holder"].is_object();
            assert_eq!(result.unwrap(), named, "{case}");
            in_use.insert(named);
        } else {
            assert_eq!(result.unwrap_err().to_string(), case["result"]["error"]);
        }
    }
    assert_eq!(in_use.len(), 2, "an example with a holder and one without");

    let (key, id) = ("host-a=demo=12", "20261219-090500-ab12cd");
    let request = json!({"key":key,"user":{"kind":"build","build":id}});
    let cfg =
        json!({"host":"host-a","root":root,"tree":tree,"checks":"unused","toolchain":"example"});
    let lane = Lane::new(serde_json::from_value(cfg).unwrap())
        .await
        .unwrap();
    let held = |holder: Value| json!({"code":"in-use","error":"held","holder":holder});
    let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
    let turn = "20261219T090000Z-host-a-impl-demo-12-1-1";
    let busy = json!({"code":"in-use","error":"another command holds the place lock"});
    let other = json!({"kind":"build","build":"20261219-085000-4c2a19"});
    for (exit, reply, freed) in [
        (1, busy, false),
        (1, held(json!({"kind":"build","build":id})), false),
        (1, held(json!({"kind":"build"})), false),
        // The release was kept, so a retry asks tree again.
        (0, json!({"key":key,"freed":true}), true),
        (1, held(other), true),
        (
            1,
            held(json!({"kind":"turn","seat":seat,"turn":turn})),
            true,
        ),
    ] {
        fs::write(root.join("free.json"), reply.to_string()).unwrap();
        fs::write(root.join("free.exit"), exit.to_string()).unwrap();
        assert_eq!(lane.free(key, id).unwrap(), freed, "{reply}");
        let asked: Value = serde_json::from_slice(&fs::read(root.join("freed")).unwrap()).unwrap();
        fs::remove_file(root.join("freed")).unwrap();
        assert_eq!(asked, request);
    }
}

pub(crate) struct LinkedFixture {
    _temp: tempfile::TempDir,
    pub root: std::path::PathBuf,
    store: std::path::PathBuf,
    pub common: std::path::PathBuf,
    pub lane: Lane,
    pub head: String,
    empty: String,
}

impl LinkedFixture {
    async fn new() -> Self {
        Self::with_recipe("repo='hgl-ai'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\n").await
    }

    pub async fn with_recipe(recipe: &str) -> Self {
        Self::rooted("tree root: shared", recipe).await
    }

    /// `store` names tree's root.
    async fn rooted(store: &str, recipe: &str) -> Self {
        Self::configured(store, recipe, Default::default()).await
    }

    async fn configured(
        store: &str,
        recipe: &str,
        sdk: std::collections::BTreeMap<String, String>,
    ) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let origin = root.join("origin");
        let store = root.join(store);
        let common = store.join("clones/hgl-ai");
        fs::create_dir_all(origin.join("units/demo")).unwrap();
        fs::write(origin.join("units/demo/unit.toml"), "name='demo'\n").unwrap();
        fs::write(origin.join("units/demo/tests.toml"), "").unwrap();
        fs::write(origin.join("units/demo/recipe.toml"), recipe).unwrap();
        git(&origin, &["init", "-b", "main"]);
        git(&origin, &["commit", "--allow-empty", "-m", "empty"]);
        let empty = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "first"]);
        let head = git(&origin, &["rev-parse", "HEAD"]);
        fs::create_dir_all(&common).unwrap();
        git(&common, &["init", "--bare", "-b", "main"]);
        git(
            &common,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&common, &["-c", "fetch.unpackLimit=100", "fetch", "origin"]);
        // Only this disposable clone opts in to the cap stub's permission changes.
        fs::write(common.join("protect-objects"), common.to_str().unwrap()).unwrap();
        let locks = store.join("clones/.locks");
        fs::create_dir(&locks).unwrap();
        fs::write(locks.join("hgl-ai.lock"), "").unwrap();
        let tree = root.join("tree");
        std::os::unix::fs::symlink(
            Path::new("tests/support/tree").canonicalize().unwrap(),
            &tree,
        )
        .unwrap();
        fs::write(root.join("list.json"), "[]").unwrap();
        let checks = Path::new("tests/support/checks").canonicalize().unwrap();
        let mut cfg: crate::lane::Settings = serde_json::from_value(
            json!({"host":"host-a","root":root.join("service"),"tree":tree,"checks":checks,"toolchain":"fixture","sdk":sdk,"judge_repository":"hgl-ai"}),
        )
        .unwrap();
        let file = root.join("host.toml");
        fs::write(&file, "[builder]\n").unwrap();
        cfg.waits = crate::waits::Live::of(file);
        let lane = Lane::new(cfg).await.unwrap();
        Self {
            _temp: temp,
            root,
            store,
            common,
            lane,
            head,
            empty,
        }
    }

    /// The head becomes a branch with a change of the unit, which a Ready build needs.
    pub fn change(&mut self) {
        let origin = self.root.join("origin");
        git(&origin, &["switch", "-c", "topic"]);
        fs::write(origin.join("units/demo/change"), "a").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "change"]);
        self.head = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["switch", "main"]);
        let fetch = ["-c", "fetch.unpackLimit=100", "fetch", "origin"];
        git(&self.common, &fetch);
    }

    // Register a detached worktree of the fixture's bare repository.
    // Git reads the backlinks and shares objects and remote-tracking refs.
    pub fn linked(&self, name: &str, dir: &str, head: &str) -> std::path::PathBuf {
        let common = &self.common;
        let src = self.store.join(dir).join("src");
        let registration = common.join("worktrees").join(name);
        fs::create_dir_all(&registration).unwrap();
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join(".git"),
            format!("gitdir: {}\n", registration.display()),
        )
        .unwrap();
        fs::write(
            registration.join("gitdir"),
            format!("{}/.git\n", src.display()),
        )
        .unwrap();
        fs::write(registration.join("commondir"), "../..\n").unwrap();
        fs::write(registration.join("HEAD"), format!("{head}\n")).unwrap();
        git(&src, &["read-tree", "--reset", "-u", "HEAD"]);
        assert_eq!(
            git(&src, &["rev-parse", "--git-common-dir"]),
            common.to_str().unwrap()
        );
        src
    }

    /// Make the server of the shared clone hang in the first fetch. The two pipes tell
    /// when it has started, and let it go on.
    pub fn hang_fetch(&self) -> (std::path::PathBuf, fs::File) {
        let pipe = |name: &str| {
            let path = self.root.join(name);
            assert!(
                Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            path
        };
        let (reached, release) = (pipe("reached"), pipe("release"));
        let server = self.root.join("upload-pack");
        let script = format!(
            "#!/bin/sh\nif mkdir '{0}/hung'; then echo reached > '{0}/reached'; read -r _ < '{0}/release'; fi\n\
             exec git-upload-pack \"$@\"\n",
            self.root.display()
        );
        executable(&server, &script);
        let key = "remote.origin.uploadpack";
        git(&self.common, &["config", key, server.to_str().unwrap()]);
        // Open for both, so that neither end waits for the other.
        let release = fs::File::options()
            .read(true)
            .write(true)
            .open(release)
            .unwrap();
        (reached, release)
    }

    /// The locks of a fetch: the builder's own and tree's.
    pub fn fetch_locks(&self) -> [std::path::PathBuf; 2] {
        [
            self.root.join("service/tree-fetch/hgl-ai.lock"),
            self.store.join("clones/.locks/hgl-ai.lock"),
        ]
    }

    /// Run every command under this tree's cap from here on. The upstream is a
    /// directory, so a copy of it goes inside the fetch's one grant.
    #[cfg(target_os = "linux")]
    fn use_real_cap(&self, cap: &str) {
        let (from, to) = (self.root.join("origin"), self.common.join("upstream"));
        let [from, to] = [&from, &to].map(|p| p.to_str().unwrap());
        git(&self.root, &["clone", "--quiet", "--bare", from, to]);
        git(&self.common, &["remote", "set-url", "origin", to]);
        fs::write(self.common.join("real-cap"), cap).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn resource_build(
        &self,
        issue: u64,
        head: &str,
        expected: crate::build::BuildStatus,
    ) -> (std::path::PathBuf, crate::build::Summary) {
        let id = format!("20261218-163500-4c2a{issue}");
        let task = self.linked(
            &format!("task{issue}"),
            &format!(".tasks/hgl-ai#{issue}"),
            head,
        );
        self.play("make", &format!("host-a=hgl-ai={issue}"), &task);
        let record = json!({"id":id,"repo":"hgl-ai","issue":issue,"head":head,
            "unit":"demo","purpose":"iterate","asked":{"request":{"body":{"issue":issue,
            "repo":"hgl-ai","head":head,"unit":"demo","purpose":"iterate"}}}});
        let cancel = crate::exec::Cancel::default();
        let job = self.lane.prepare(&record, &[], &cancel).unwrap();
        let mut starts = Vec::new();
        let summary = self
            .lane
            .execute_job(&job, &cancel, &mut |s| starts.push(s.started_at.clone()))
            .unwrap();
        assert!(!starts.is_empty() && starts.iter().all(|stamp| stamp == &summary.started_at));
        let log = |name: &str| fs::read_to_string(job.opts.log_dir.join(name)).unwrap_or_default();
        assert_eq!(
            summary.status,
            expected,
            "{summary:?}\n{}\n{}\n{}",
            log("@fetch-compiler-plain.log"),
            format_args!(
                "{}{}",
                log("@resource-compiler-plain.log"),
                log("@resource-lib-plain.log")
            ),
            log("use.log")
        );
        (task, summary)
    }

    pub fn play(&self, command: &str, key: &str, src: &Path) {
        fs::write(
            self.root.join(format!("{command}-response.json")),
            json!({"key":key,"dir":src.parent().unwrap()}).to_string(),
        )
        .unwrap();
    }
}

fn assert_proofs(src: &Path, expected: &[&str]) {
    let proofs = fs::read_to_string(src.parent().unwrap().join("proofs")).unwrap();
    let ops: Vec<_> = proofs
        .lines()
        .map(|line| {
            let (op, dir) = line.split_once(' ').unwrap();
            assert!(!Path::new(dir).try_exists().unwrap());
            op
        })
        .collect();
    assert_eq!(ops, expected);
}

#[tokio::test]
async fn task_and_recipe_fetch_share_a_capped_tree_clone() {
    use std::sync::Barrier;
    let fixture = LinkedFixture::new().await;
    let LinkedFixture {
        common, head, lane, ..
    } = &fixture;
    let origin = fixture.root.join("origin");
    let task = fixture.linked("task", ".tasks/hgl-ai#12/hgl-ai#12-debug", head);
    let main = fixture.linked("main", ".main/hgl-ai", head);
    git(&origin, &["commit", "--allow-empty", "-m", "advance main"]);
    let expected = git(&origin, &["rev-parse", "HEAD"]);
    let key = "host-a=hgl-ai=12=debug";
    fixture.play("make", "host-a=hgl-ai", &main);
    fixture.play("copy", key, &task);
    let record = json!({"id":"20261218-163500-4c2a19","repo":"hgl-ai","issue":12,"head":head,
        "unit":"demo","purpose":"iterate","asked":{"request":{"body":{"tree":key,
        "issue":12,"repo":"hgl-ai","head":head,"unit":"demo","purpose":"iterate"}}}});
    let registration = common.join("worktrees/task");
    // Rebuild the index from paths without read-tree's cached TREE extension.
    // Fetch left the tree loose, so write-tree must use a writable object store.
    fs::remove_file(registration.join("index")).unwrap();
    git(
        &task,
        &[
            "update-index",
            "--add",
            "units/demo/recipe.toml",
            "units/demo/tests.toml",
            "units/demo/unit.toml",
        ],
    );
    let tree = git(&task, &["rev-parse", "HEAD^{tree}"]);
    assert!(
        common
            .join("objects")
            .join(&tree[..2])
            .join(&tree[2..])
            .is_file()
    );
    // Even a clean write-tree needs an exclusive index lock. Keep the live
    // one unavailable for both checkout proofs, including when running as root.
    let original = fs::read(registration.join("index")).unwrap();
    fs::write(registration.join("index.lock"), "held").unwrap();
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        let activate = scope.spawn(|| {
            start.wait();
            lane.refresh_recipe("hgl-ai", "demo").unwrap();
        });
        start.wait();
        lane.take(&record, &Default::default()).unwrap();
        activate.join().unwrap();
    });
    assert_eq!(git(&task, &["rev-parse", "origin/main"]), expected);
    let fetches = fs::read_to_string(common.join("fetches")).unwrap();
    assert_eq!(fetches.lines().count(), 2);
    // Each runs in the clone, and needs no grant of its checkout.
    assert!(fetches.lines().all(|line| Path::new(line) == common));
    // The cap stub can now protect the shared objects without racing fetch.
    let job = lane.prepare(&record, &[], &Default::default()).unwrap();
    let summary = lane
        .execute_job(&job, &crate::exec::Cancel::default(), &mut |_| {})
        .unwrap();
    assert_eq!(
        summary.status,
        crate::build::BuildStatus::Pass,
        "{summary:?}"
    );
    assert_proofs(&task, &["write-tree", "write-tree"]);
    assert_eq!(fs::read(registration.join("index")).unwrap(), original);
    assert_eq!(fs::read(registration.join("index.lock")).unwrap(), b"held");
    // Neither a foreign checkout nor a redirected common directory may
    // cause a writable grant.
    assert!(
        lane.fetch_main(task.to_str().unwrap(), "other", &Default::default())
            .is_err()
    );
    fs::write(
        common.join("worktrees/task/commondir"),
        origin.to_str().unwrap(),
    )
    .unwrap();
    assert!(
        lane.fetch_main(task.to_str().unwrap(), "hgl-ai", &Default::default())
            .is_err()
    );
}

#[tokio::test]
async fn standalone_gate_proofs_leave_the_live_index_locked_and_unchanged() {
    let fixture = LinkedFixture::new().await;
    let src = fixture.root.join("origin");
    let index = src.join(".git/index");
    let lock = src.join(".git/index.lock");
    let original = fs::read(&index).unwrap();
    let expected = git(&src, &["rev-parse", "HEAD^{tree}"]);
    fs::write(&lock, "held").unwrap();
    let exec = &fixture.lane.exec;
    let path = src.to_str().unwrap();
    let merged = exec
        .merge_tree(path, "hgl-ai", &fixture.empty, &fixture.head)
        .unwrap();
    let indexed = exec.index_tree(path, "hgl-ai").unwrap();
    for proof in [merged, indexed] {
        assert!(proof.ok, "{proof:?}");
        assert_eq!(proof.stdout.trim(), expected);
    }
    assert_eq!(fs::read(index).unwrap(), original);
    assert_eq!(fs::read(lock).unwrap(), b"held");
}

#[tokio::test]
async fn linked_gate_verifies_merge_with_read_only_objects() {
    let fixture = LinkedFixture::new().await;
    let origin = fixture.root.join("origin");
    git(&origin, &["switch", "-c", "candidate"]);
    fs::write(origin.join("units/demo/candidate"), "new file").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "candidate"]);
    let head = git(&origin, &["rev-parse", "HEAD"]);
    git(&origin, &["switch", "main"]);
    fs::write(origin.join("landed"), "another file").unwrap();
    git(&origin, &["add", "landed"]);
    git(&origin, &["commit", "-m", "landed"]);
    let base = git(&origin, &["rev-parse", "HEAD"]);
    git(&origin, &["merge", "-m", "gate", "candidate"]);
    let merged = git(&origin, &["rev-parse", "HEAD"]);
    git(&fixture.common, &["fetch", "origin"]);
    let gate = fixture.linked("gate", ".tasks/hgl-ai#12", &merged);
    fixture.play("make", "host-a=hgl-ai=12", &gate);
    let record = json!({"id":"20261218-163500-4c2a20","repo":"hgl-ai","issue":34,"head":head,
        "base":base,"unit":"demo","purpose":"gate","asked":{"request":{
        "env":{"about":{"issue":12,"pr":34}},"body":{"issue":34,"repo":"hgl-ai",
        "base":base,"head":head,"unit":"demo","purpose":"gate"}}}});
    let job = fixture
        .lane
        .prepare(&record, &[], &Default::default())
        .unwrap();
    assert_eq!(job.tree, git(&origin, &["rev-parse", "HEAD^{tree}"]));
    assert_proofs(&gate, &["merge-tree", "write-tree"]);
}

#[tokio::test]
async fn linked_empty_commit_without_index_uses_private_objects() {
    let fixture = LinkedFixture::new().await;
    let src = fixture.linked("empty", ".tasks/hgl-ai#13", &fixture.empty);
    let index = fixture.common.join("worktrees/empty/index");
    fs::remove_file(&index).unwrap();
    fixture.play("make", "host-a=hgl-ai=13", &src);
    let record = json!({"id":"20261218-163500-4c2a21","repo":"hgl-ai","issue":13,
        "head":fixture.empty,"purpose":"iterate"});
    let (ws, _) = fixture.lane.take(&record, &Default::default()).unwrap();
    let meta = crate::driver::Meta {
        repo: "hgl-ai".into(),
        head: Some(fixture.empty.clone()),
        ..Default::default()
    };
    let tree = git(&src, &["rev-parse", "HEAD^{tree}"]);
    crate::driver::verify_input(
        fixture.lane.exec.as_ref(),
        &ws,
        &meta,
        &fixture.empty,
        &tree,
    )
    .unwrap();
    assert!(!index.try_exists().unwrap());
    assert_proofs(&src, &["write-tree"]);
}

/// hgl-ai#5192: tree makes a removed place again only for a request that names a later life.
#[tokio::test]
async fn each_checkout_of_a_task_is_asked_for_in_the_life_of_its_build() {
    let mut fixture = LinkedFixture::new().await;
    let landed = fixture.head.clone();
    fixture.change();
    let head = fixture.head.clone();
    let task = fixture.linked("task", ".tasks/hgl-ai#12", &head);
    let main = fixture.linked("main", ".main/hgl-ai", &landed);
    let place = "host-a=hgl-ai=12";
    let mut number = 0;
    let mut asked = |purpose: &str, command: &str, key: &str, rows: &Value, life: Option<u64>| {
        let (src, at) = match purpose {
            "artifact" => (&main, &landed),
            _ => (&task, &head),
        };
        let mut body = json!({"repo":"hgl-ai","issue":12,"head":at,"unit":"demo",
            "purpose":purpose});
        if let Some(life) = life {
            body["life"] = life.into();
        }
        if key.ends_with("=debug") {
            body["tree"] = key.into();
        }
        // A custom build is of a commit on top of the one that its note names.
        let about = json!({"repo":"hgl-ai","issue":12,"head":landed});
        number += 1;
        let mut record = json!({"id":format!("20261218-163500-{number:06x}"),"repo":"hgl-ai",
            "issue":12,"head":at,"unit":"demo","purpose":purpose,
            "asked":{"request":{"env":{"about":about},"body":body}}});
        if purpose == "gate" {
            record["base"] = landed.clone().into();
        }
        fs::write(fixture.root.join("list.json"), rows.to_string()).unwrap();
        fixture.play(command, key, src);
        let request = fixture.root.join(format!("{command}.json"));
        let _ = fs::remove_file(&request);
        fixture.lane.take(&record, &Default::default()).unwrap();
        serde_json::from_slice::<Value>(&fs::read(request).unwrap()).unwrap()
    };
    let none = json!([]);
    let worked = json!([{"host":"host-a","key":place,"path":task.parent().unwrap(),
        "kind":"task","user":null}]);
    let [debug, test, gate] = ["debug", "test", "gate"].map(|p| format!("{place}={p}"));
    for (purpose, command, key, rows) in [
        ("ready", "make", place, &none),
        ("iterate", "copy", debug.as_str(), &none),
        ("custom", "copy", test.as_str(), &none),
        ("gate", "make", place, &none),
        ("gate", "copy", gate.as_str(), &worked),
    ] {
        let named = asked(purpose, command, key, rows, Some(118204));
        assert_eq!(named["life"], 118204, "{purpose} {command}");
        let first = asked(purpose, command, key, rows, None);
        assert!(first.get("life").is_none(), "{purpose} {command}");
    }
    // The checkout of main is of no task.
    let of_main = asked("artifact", "make", POOLED, &none, Some(118204));
    assert_eq!(of_main["task"]["issue"], crate::lane::FIRST_POOL_TREE);
    assert!(of_main.get("life").is_none());
}

/// hgl-ai#2913: an unbased fallback reads the shared `origin/main` while
/// it runs, and the ref can move after preparation. Two jobs prepared at
/// one head, tree and main must not share an admission, so a follower
/// never receives a comparison made against a later main.
#[tokio::test]
async fn an_unbased_fallback_shares_no_admission_across_a_moving_main() {
    let fixture = LinkedFixture::with_recipe(
        "repo='hgl-ai'\nunit='demo'\n[[step]]\nname='compare'\nrun='true'\nenv={HGL_AI_REQUIRES_BASE='fallback'}\n",
    )
    .await;
    let head = fixture.head.clone();
    let src = fixture.linked("task", ".tasks/hgl-ai#12", &head);
    fixture.play("make", "host-a=hgl-ai=12", &src);
    let record = |id: &str| {
        json!({"id":id,"repo":"hgl-ai","issue":12,"head":head,"unit":"demo","purpose":"iterate",
            "asked":{"request":{"body":{"issue":12,"repo":"hgl-ai","head":head,"unit":"demo",
            "purpose":"iterate"}}}})
    };
    let (one, two) = ("20261218-163500-4c2a30", "20261218-163500-4c2a31");
    let first = fixture
        .lane
        .prepare(&record(one), &[], &Default::default())
        .unwrap();
    let second = fixture
        .lane
        .prepare(&record(two), &[], &Default::default())
        .unwrap();
    assert!(first.ws.base_sha.is_none());
    assert_eq!(
        (&first.tree, &first.checked_base),
        (&second.tree, &second.checked_base)
    );
    assert_ne!(first.identity.key(), second.identity.key());
    assert_ne!(first.work_key, second.work_key);
    // The ref moves before either runs; nothing pinned it for them.
    let origin = fixture.root.join("origin");
    git(&origin, &["commit", "--allow-empty", "-m", "advance main"]);
    git(&fixture.common, &["fetch", "origin"]);
    let moved = git(&fixture.common, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(moved, first.checked_base);
}

/// hgl-ai#3007: tree changes no checkout that a former builder's command may still write,
/// also where only tree knows the place.
#[tokio::test]
async fn tree_is_not_asked_to_change_a_checkout_that_is_not_proven_free() {
    use crate::exec::record::{Container, Record, Records};
    let fixture = LinkedFixture::new().await;
    let (root, head) = (fixture.root.clone(), fixture.head.clone());
    let store = root.join("tree root: shared");
    let records = Records::new(root.join("service/records"));
    let leave = |nonce: char, roots: Vec<String>| {
        for root in &roots {
            fs::create_dir_all(root).unwrap();
        }
        let record = Record {
            nonce: nonce.to_string().repeat(32),
            what: "step".into(),
            owner: 1,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            roots,
            boot: crate::procs::boot_id(),
            slice: None,
        };
        drop(records.create(record).unwrap());
        records
            .dir()
            .join(format!("{}.json", nonce.to_string().repeat(32)))
    };
    let build = |src: &Path| src.parent().unwrap().join("build").display().to_string();
    let row = |key: &str, src: &Path| json!({"host":"host-a","key":key,"path":src.parent().unwrap(),"kind":"task","user":null});
    let list = |rows: Value| fs::write(root.join("list.json"), rows.to_string()).unwrap();
    let asked = |command: &str| root.join(format!("{command}.json")).exists();
    let record = json!({"id":"20261218-163500-4c2a50","repo":"hgl-ai","issue":12,"head":head,
        "unit":"demo","purpose":"iterate","asked":{"request":{"body":{"issue":12,
        "repo":"hgl-ai","head":head,"unit":"demo","purpose":"iterate"}}}});
    let mut merge = record.clone();
    merge["base"] = head.clone().into();
    let mut copy = record.clone();
    copy["asked"]["request"]["body"]["tree"] = "host-a=hgl-ai=12=test".into();
    let task = fixture.linked("task", ".tasks/hgl-ai#12", &head);
    let other = fixture.linked("other", ".tasks/hgl-ai#13", &head);
    fixture.play("make", "host-a=hgl-ai=12", &task);

    // The command wrote in the task's checkout and in no other.
    leave('a', vec![build(&task)]);
    let cancel = crate::exec::Cancel::default();
    fixture.lane.exec.take_over(&cancel).unwrap();
    assert!(fixture.lane.exec.unsettled());
    let lane = &fixture.lane;
    let remove = |lane: &Lane, key: &str| {
        let removed = lane.remove_opening(key, "first", "end", || Ok(true));
        removed.map(|_| ())
    };
    let refused = |outcome: anyhow::Result<()>| {
        let why = outcome.unwrap_err().to_string();
        assert!(why.starts_with("the checkout is not free"), "{why}");
        assert!(!asked("make") && !asked("copy") && !root.join("removed").exists());
    };
    let take = |record: &Value| {
        lane.take(record, &crate::exec::Cancel::default())
            .map(|_| ())
    };
    let (key, at) = ("host-a=hgl-ai=12", row("host-a=hgl-ai=12", &task));
    for rows in [
        // It has no row, or another host's: the command may be in the new place.
        json!([]),
        json!([row("host-a=hgl-ai=13", &other)]),
        json!([{"host":"host-b","key":key,"path":task.parent().unwrap()}]),
    ] {
        list(rows);
        refused(take(&record));
        refused(take(&merge));
    }
    list(json!([at]));
    refused(take(&record));
    // The directory of its row is not known.
    list(json!([{"host":"host-a","key":key,"path":store.join("lost")}]));
    assert!(take(&record).is_err() && !asked("make"));
    list(json!([]));
    refused(take(&copy));
    // A record confined to `.tasks/hgl-ai#12` does not block `.main/hgl-ai` (hgl-ai#8919).
    list(json!([at]));
    refused(remove(lane, key));
    refused(crate::service::Admin::remove_place(lane, key, "override", Some(0)).map(|_| ()));

    // It writes in a listed checkout alone, so any other can change.
    remove(lane, "host-a=hgl-ai=13").unwrap();
    fs::remove_file(root.join("removed")).unwrap();
    fixture.play("make", "host-a=hgl-ai=13", &other);
    let mut thirteen = record.clone();
    thirteen["id"] = "20261218-163500-4c2a51".into();
    thirteen["issue"] = 13.into();
    lane.take(&thirteen, &crate::exec::Cancel::default())
        .unwrap();
    assert!(asked("make"));
    fs::remove_file(root.join("make.json")).unwrap();
    // tree gives a directory of the command under another key.
    fixture.play("make", "host-a=hgl-ai=13", &task);
    let why = lane
        .take(&thirteen, &crate::exec::Cancel::default())
        .unwrap_err()
        .to_string();
    assert!(why.starts_with("the checkout is not free"), "{why}");
    fs::remove_file(root.join("make.json")).unwrap();

    // One that cannot be read may write anywhere.
    let torn = leave('b', vec![build(&task)]);
    fs::write(torn, "torn").unwrap();
    fixture.lane.exec.take_over(&cancel).unwrap();
    let lane = &fixture.lane;
    refused(
        lane.take(&thirteen, &crate::exec::Cancel::default())
            .map(|_| ()),
    );
    list(json!([at, row("host-a=hgl-ai=13", &other)]));
    refused(
        lane.take(&thirteen, &crate::exec::Cancel::default())
            .map(|_| ()),
    );
    refused(remove(lane, "host-a=hgl-ai=13"));
}

/// hgl-ai#3219: the service root is configured through a link, and `build shell` has the
/// fence of the builder beside it.
#[tokio::test]
async fn a_former_command_below_a_linked_root_keeps_no_new_checkout() {
    use crate::exec::record::{Container, Record, Records};
    let fixture = LinkedFixture::new().await;
    let root = &fixture.root;
    std::os::unix::fs::symlink(root, root.join("link")).unwrap();
    let mut cfg = fixture.lane.cfg.clone();
    cfg.root = root.join("link/service");
    let records = Records::new(cfg.root.join("records"));
    let leave = |nonce: &str, place: std::path::PathBuf| {
        fs::create_dir_all(&place).unwrap();
        let record = Record {
            nonce: nonce.repeat(32),
            what: "step".into(),
            owner: 1,
            container: Container::Session {
                sid: Some(std::process::id()),
                leader: Some(1),
            },
            roots: vec![place.display().to_string()],
            boot: crate::procs::boot_id(),
            slice: None,
        };
        drop(records.create(record).unwrap());
    };
    let cancel = crate::exec::Cancel::default();
    let lane = Lane::new(cfg.clone()).await.unwrap();
    leave("a", cfg.root.join("cargo/slot"));
    lane.exec.take_over(&cancel).unwrap();
    lane.look_new();
    assert!(lane.exec.unsettled() && !lane.refuses());

    leave("b", root.join("elsewhere"));
    lane.exec.take_over(&cancel).unwrap();
    lane.look_new();
    assert!(lane.refuses());
    let shell = Lane::for_shell(cfg).await.unwrap();
    let record = json!({"id":"20261224-163500-4c2a50","repo":"hgl-ai","issue":12,
        "head":fixture.head,"unit":"demo","purpose":"iterate","asked":{"request":{"body":{}}}});
    let why = shell.take(&record, &cancel).unwrap_err().to_string();
    assert!(why.starts_with("the checkout is not free"), "{why}");
    assert!(!root.join("make.json").exists());
    lane.exec.set_aside(&"b".repeat(32)).unwrap();
    // The other record is still kept, so only the next look (`waits.kept_retry`) tells.
    lane.look_new();
    assert!(lane.exec.unsettled() && !lane.refuses());
}

/// The cap of this tree, for the grants that the stub cannot apply. It has a build
/// directory of its own, kept beside this test program's. Cargo sets `CARGO_PKG_NAME`
/// and more for a test, and ring's build script depends on them: in the shared
/// directory this build would replace ring and all that uses it, async-nats included,
/// while another unit's doc tests read those files (hgl-ai#3474). `units/cli` also builds
/// a program named `hgl-ai`, and there it would take this one's place (hgl-ai#3445).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn real_cap() -> String {
    real_program("cap", "hgl-ai")
}

/// What the command itself printed into `log`, which a launch ends with cap's own notices.
/// On a host short of memory those say that cap waited (hgl-ai#6098).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn printed(log: &str) -> &str {
    let mut text = log;
    while let Some(rest) = text.strip_suffix('\n') {
        let last = rest.rfind('\n').map_or(0, |end| end + 1);
        if !rest[last..].starts_with("hgl-ai cap: ") {
            break;
        }
        text = &text[..last];
    }
    text
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn only_the_notices_after_the_output_are_caps() {
    let waited = "hgl-ai cap: waiting for memory for 0s: full\nhgl-ai cap: the host has room\n";
    for own in ["", "done\n", "\n", "no end", "hgl-ai cap: quoted\ndone\n"] {
        assert_eq!(printed(own), own);
    }
    for own in ["", "done\n", "hgl-ai cap: quoted\ndone\n"] {
        assert_eq!(printed(&format!("{own}{waited}")), own);
    }
}

/// The program `bin` of `units/<unit>` of this tree, built apart as the cap is.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn real_program(unit: &str, bin: &str) -> String {
    let test = std::env::current_exe().unwrap();
    let own = test.parent().unwrap().join(format!("real-{unit}"));
    let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["build", "--locked", "--bin", bin, "--message-format=json"])
        .arg("--manifest-path")
        .arg(format!("../{unit}/Cargo.toml"))
        .env("CARGO_TARGET_DIR", &own)
        .env("CARGO_BUILD_BUILD_DIR", &own)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cap = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| Some(v["executable"].as_str()?.to_owned()))
        .unwrap();
    assert!(Path::new(&cap).starts_with(&own), "{cap}");
    cap
}

/// hgl-ai#2999: under the real cap a linked checkout fetches main and is
/// proven, and a step reads its source and the clone's objects but writes
/// only its build directory.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cap_fetches_main_and_confines_a_step_to_its_build_directory() {
    let fixture = LinkedFixture::with_recipe(
        r#"repo='hgl-ai'
unit='demo'
[[step]]
name='confined'
run="""
set -eu
cd "$(git rev-parse --show-toplevel)"
grep -q demo units/demo/unit.toml
git diff --quiet HEAD
common=$(git rev-parse --path-format=absolute --git-common-dir)
git cat-file -e origin/main
echo built > "$HGL_AI_BUILD_DIR/out"
echo scratch > "$TMPDIR/out"
denied() { if (eval "$1") 2>/dev/null; then echo "allowed: $1"; exit 11; fi; }
denied 'echo no > units/demo/new'
denied 'echo no > units/demo/unit.toml'
denied 'echo no > "$common/new"'
denied 'echo no > "$common/objects/new"'
denied 'git update-ref refs/heads/planted HEAD'
denied 'cat "$common/../../../secret"'
"""
"#,
    )
    .await;
    let LinkedFixture {
        root, common, head, ..
    } = &fixture;
    fs::write(root.join("secret"), "private").unwrap();
    let origin = root.join("origin");
    git(&origin, &["commit", "--allow-empty", "-m", "advance main"]);
    fixture.use_real_cap(&real_cap());
    let task = fixture.linked("task", ".tasks/hgl-ai#12", head);
    fixture.play("make", "host-a=hgl-ai=12", &task);
    let record = json!({"id":"20261218-163500-4c2a40","repo":"hgl-ai","issue":12,"head":head,
        "unit":"demo","purpose":"iterate","asked":{"request":{"body":{"issue":12,
        "repo":"hgl-ai","head":head,"unit":"demo","purpose":"iterate"}}}});
    let job = fixture
        .lane
        .prepare(&record, &[], &Default::default())
        .unwrap();
    assert_eq!(
        git(&task, &["rev-parse", "origin/main"]),
        git(&origin, &["rev-parse", "main"])
    );
    let summary = fixture
        .lane
        .execute_job(&job, &crate::exec::Cancel::default(), &mut |_| {})
        .unwrap();
    let logs = || -> String {
        let steps = summary.steps.iter();
        let log = |name: &str| Path::new(&summary.log_dir).join(format!("{name}.log"));
        steps
            .map(|step| fs::read_to_string(log(&step.name)).unwrap_or_default())
            .collect()
    };
    assert_eq!(
        summary.status,
        crate::build::BuildStatus::Pass,
        "{summary:?}\n{}",
        logs()
    );
    let built = Path::new(&job.ws.build).join("out");
    assert_eq!(fs::read_to_string(built).unwrap(), "built\n");
    assert!(!task.join("units/demo/new").exists() && !common.join("new").exists());
}

/// Check the host rights needed by Linux resource producers before running a fixture.
#[cfg(target_os = "linux")]
fn resource_cap(test: &str) -> Option<String> {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;

    let cap = real_cap();
    let result = Command::new(&cap)
        .args(["cap", "health", "--json", "--profile", "source"])
        .output()
        .unwrap();
    let health: Value = serde_json::from_slice(&result.stdout)
        .unwrap_or_else(|e| panic!("cannot read cap health: {e}: {result:?}"));
    let checks: Vec<hgl_ai_kit::way::Check> =
        serde_json::from_value(health["checks"].clone()).unwrap();
    let profile = checks.iter().find(|check| check.name == "profile").unwrap();
    let reason = if profile.level == hgl_ai_kit::way::Level::Fail {
        profile.detail.clone()
    } else {
        match UnixStream::pair() {
            Ok(_) => match probe_source_profile(&cap) {
                Some(reason) => reason,
                None => return Some(cap),
            },
            Err(e) if matches!(e.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
                format!("the host refuses the source profile's Unix socketpair: {e}")
            }
            Err(e) => panic!("cannot probe the source profile's Unix socketpair: {e}"),
        }
    };
    writeln!(std::io::stderr().lock(), "not run: {test}: {reason}").unwrap();
    None
}

/// Health can query Landlock even if the host denies applying a ruleset.
#[cfg(target_os = "linux")]
fn probe_source_profile(cap: &str) -> Option<String> {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().canonicalize().unwrap();
    let result = Command::new(cap)
        .current_dir(&dir)
        .env("HGL_AI_STEP_POOLED", "1")
        .args(["cap", "1G", "--profile", "source", "--writable"])
        .arg(&dir)
        .args(["--", "/bin/true"])
        .output()
        .unwrap();
    if result.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&result.stderr);
    for errno in [libc::EACCES, libc::EPERM] {
        let error = std::io::Error::from_raw_os_error(errno);
        let refusal = format!("hgl-ai cap: cannot apply the sandbox: {error}");
        if result.status.code() == Some(1) && stderr.lines().any(|line| line == refusal) {
            return Some(refusal);
        }
    }
    panic!("source profile probe failed: {}", stderr.trim());
}

/// The producer sees only the selected source. A test may read the
/// extracted tar, but cannot write to it or reach the supervisor's copy.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cap_keeps_the_resource_outside_author_writes() {
    let Some(cap) = resource_cap("real_cap_keeps_the_resource_outside_author_writes") else {
        return;
    };
    let sdk = tempfile::tempdir().unwrap();
    fs::write(sdk.path().join("version"), "installed").unwrap();
    let fixture = LinkedFixture::configured(
        "tree root: shared",
        r#"repo='hgl-ai'
unit='demo'
env={LABEL='demo', VERSION_FILE='$HGL_SDK_EXAMPLE/version'}
[[step]]
name='compile'
run='true'
[[resource]]
name='lib'
mode='plain'
output='out'
platforms=['linux']
paths=['units/demo/unit.toml']
run="""
set -eu
grep -q "$LABEL" unit.toml
grep -q installed "$VERSION_FILE"
if (echo no > "$HGL_SDK_EXAMPLE/version") 2>/dev/null; then exit 12; fi
test ! -f recipe.toml
if (echo no > new) 2>/dev/null; then exit 11; fi
mkdir "$HGL_AI_BUILD_DIR/out"
cp unit.toml "$HGL_AI_BUILD_DIR/out/data"
"""
"#,
        [(
            "example".into(),
            sdk.path().canonicalize().unwrap().display().to_string(),
        )]
        .into(),
    )
    .await;
    fixture.use_real_cap(&cap);
    let lane = &fixture.lane;
    fs::copy(
        fixture.common.join("real-cap"),
        lane.cfg.root.join("real-cap"),
    )
    .unwrap();
    let (task, summary) =
        fixture.resource_build(12, &fixture.head, crate::build::BuildStatus::Pass);
    let id = &summary.id;
    let row = &summary.resources[0];
    assert!(
        matches!(&row.result, crate::build::ResourceResult::Made { .. }),
        "{summary:?}\n{}",
        fs::read_to_string(Path::new(&summary.log_dir).join("@resource-lib-plain.log"))
            .unwrap_or_default()
    );
    let tar = lane
        .cfg
        .root
        .join("artifacts")
        .join(id)
        .join("@resource/lib/plain.tar");
    let kept = lane
        .cfg
        .root
        .join("resource-store")
        .join(&row.key)
        .join("payload");
    let bytes = fs::read(&tar).unwrap();
    let extracted = fixture.root.join("extracted");
    fs::create_dir(&extracted).unwrap();
    assert!(
        Command::new("tar")
            .current_dir(&extracted)
            .arg("-xf")
            .arg(&tar)
            .status()
            .unwrap()
            .success()
    );
    let scratch = fixture.root.join("private");
    fs::create_dir(&scratch).unwrap();
    let result = Command::new(&cap)
        .current_dir(&scratch)
        .args(["cap", "1G", "--profile", "test", "--writable"])
        .arg(&scratch)
        .arg("--readable")
        .arg(&extracted)
        .args([
            "--",
            "/bin/sh",
            "-c",
            r#"
            grep -q demo "$1/data" || exit 1
            echo private > fallback || exit 2
            if (echo no > "$1/data") 2>/dev/null; then exit 3; fi
            if (echo no > "$1/new") 2>/dev/null; then exit 4; fi
            if (echo no > "$2") 2>/dev/null; then exit 5; fi
            exit 0
        "#,
            "test",
        ])
        .arg(&extracted)
        .arg(&kept)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read(&kept).unwrap(), bytes);
    assert_eq!(
        fs::read(extracted.join("data")).unwrap(),
        fs::read(task.join("units/demo/unit.toml")).unwrap()
    );
}

/// hgl-ai#4453: under the real cap a step runs the program of `units/checks` that main has,
/// and not the installed one, and cannot write it. What the real rules find in main is
/// compared there, in a checkout that borrows the clone's objects.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cap_judges_by_the_program_of_main_and_excuses_the_faults_of_main() {
    let fixture = LinkedFixture::with_recipe(
        r#"repo='hgl-ai'
unit='demo'
[[step]]
name='confined'
env={HGL_AI_CHECKS='false'}
run="""
set -eu
"$HGL_AI_CHECKS" health > /dev/null
if (echo no > "$(dirname "$HGL_AI_CHECKS")/new") 2>/dev/null; then exit 11; fi
"""
"#,
    )
    .await;
    let LinkedFixture { root, common, .. } = &fixture;
    let origin = root.join("origin");
    let home = ["", "home", "someone", "key"].join("/");
    for (path, text) in [
        ("units/checks/src/rules.txt", "rules\n".to_owned()),
        ("units/next/notes.md", format!("see {home}\n")),
    ] {
        fs::create_dir_all(origin.join(path).parent().unwrap()).unwrap();
        fs::write(origin.join(path), text).unwrap();
    }
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "a fault of main"]);
    let version = git(&origin, &["rev-parse", "HEAD"]);
    let branch = git(&origin, &["branch", "--show-current"]);
    git(&origin, &["switch", "-c", "topic"]);
    let change = |path: &str, text: &str| {
        fs::write(origin.join(path), text).unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "change"]);
        git(&origin, &["rev-parse", "HEAD"])
    };
    let clean = change("units/demo/notes.md", "clean\n");
    let own = change("units/demo/notes.md", &format!("see {home}\n"));
    git(&origin, &["switch", &branch]);
    git(common, &["fetch", "origin", "topic"]);

    let build = "20261218-163500-4c2a60";
    let packed = root.join("service/artifacts").join(build).join("pack/bin");
    fs::create_dir_all(&packed).unwrap();
    // Not copied here, for the reason that `executable` gives.
    let copied = Command::new("cp")
        .arg(real_program("checks", "hgl-ai-checks"))
        .arg(packed.join("hgl-ai-checks"))
        .status();
    assert!(copied.unwrap().success());
    let row = json!({"repo":"hgl-ai","unit":"checks","version":version});
    let landed = [fixture.lane.landed_checks(&row, build).unwrap()];
    fixture.use_real_cap(&real_cap());
    for (n, head, passes) in [(1, clean, true), (2, own, false)] {
        let task = fixture.linked(&format!("task-{n}"), &format!(".tasks/hgl-ai#1{n}"), &head);
        fixture.play("make", &format!("host-a=hgl-ai=1{n}"), &task);
        let record = json!({"id":format!("20261218-163500-4c2a7{n}"),"repo":"hgl-ai",
            "issue":10 + n,"head":head,"unit":"demo","purpose":"iterate","asked":{"request":{
            "body":{"issue":10 + n,"repo":"hgl-ai","head":head,"unit":"demo","purpose":"iterate",
            "keep_going":true}}}});
        let lane = &fixture.lane;
        let job = lane.prepare(&record, &landed, &Default::default()).unwrap();
        let cancel = crate::exec::Cancel::default();
        let summary = lane.execute_job(&job, &cancel, &mut |_| {}).unwrap();
        let step = |name: &str| summary.steps.iter().find(|s| s.name == name).unwrap();
        assert_eq!(
            step("confined").status,
            crate::build::StepStatus::Pass,
            "{summary:?}"
        );
        let literals = step("checks-literals");
        assert_eq!(literals.exit, Some(3), "{literals:?}");
        assert_eq!(
            literals.status == crate::build::StepStatus::Pass,
            passes,
            "{literals:?}"
        );
        // The findings as `evt.builder.fault` tells them.
        let id = record["id"].as_str().unwrap();
        // Another check finds a fault of main in both.
        let met = lane.met(id).unwrap();
        let met: Vec<_> = met.iter().filter(|f| f.step == literals.name).collect();
        assert_eq!(met.len(), usize::from(passes));
        for finding in met.iter().flat_map(|fault| &fault.findings) {
            assert_eq!(finding["file"], "units/next/notes.md");
            assert!(finding["rule"].is_string() && finding["message"].is_string());
        }
        let why = literals.reason.clone().unwrap_or_default();
        assert_eq!(
            why.contains("units/next/notes.md") && why.contains(build),
            passes,
            "{why}"
        );
    }
}

/// hgl-ai#3522: a script can set the stamp for its own children. Deploy could not verify
/// the service that this makes, so the artifact fails. A command has no commit to verify.
#[tokio::test]
async fn an_artifact_whose_script_replaced_the_stamp_of_a_service_fails() {
    use crate::build::{BuildStatus, StepStatus};
    // A script that has the name whole is refused before it runs.
    let other = format!("export HGL_AI_BUILD_\"\"COMMIT={}", "f".repeat(40));
    let other = other.as_str();
    let service = "unit = 'demo'\nidentity = 'demo'\n";
    // As Cargo's messages name the program, and as the step declares it.
    let cargo = "parser='cargo'";
    let declared = "artifacts=['$HGL_AI_BUILD_DIR/hgl-ai-demo']";
    for (made, script, hub, passes) in [
        (cargo, "", service, true),
        (cargo, other, service, false),
        (cargo, "unset HGL_AI_BUILD_\"\"COMMIT", service, false),
        (cargo, other, "unit = 'demo'\n", true),
        (declared, "", service, true),
        (declared, other, service, false),
        (declared, other, "unit = 'demo'\n", true),
    ] {
        let recipe = r#"repo='hgl-ai'
unit='demo'
[[step]]
name='compile'
MADE
run='''
SCRIPT
program="$HGL_AI_BUILD_DIR/hgl-ai-demo"
echo "program $(printenv HGL_AI_BUILD_""COMMIT) end" > "$program"
printf '{"reason":"compiler-artifact","target":{"name":"hgl-ai-demo","kind":["bin"]},"profile":{"test":false},"executable":"%s"}\n' "$program"
'''
"#
        .replace("MADE", made)
        .replace("SCRIPT", script);
        let fixture = LinkedFixture::with_recipe(&recipe).await;
        let origin = fixture.root.join("origin");
        fs::create_dir_all(origin.join("contracts/demo")).unwrap();
        fs::write(origin.join("contracts/demo/hub.toml"), hub).unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-m", "rights"]);
        let head = git(&origin, &["rev-parse", "HEAD"]);
        let fetch = ["-c", "fetch.unpackLimit=100", "fetch", "origin"];
        git(&fixture.common, &fetch);
        let main = fixture.linked("main", ".main/hgl-ai", &head);
        fixture.play("make", POOLED, &main);
        let id = "20261218-163500-4c2a42";
        let record = json!({"id":id,"repo":"hgl-ai","head":head,"unit":"demo",
            "purpose":"artifact","asked":{"request":{"body":{"id":id,"repo":"hgl-ai",
            "head":head,"unit":"demo","purpose":"artifact"}}}});
        let lane = &fixture.lane;
        let job = lane.prepare(&record, &[], &Default::default()).unwrap();
        assert!(job.stamp.is_some());
        let s = lane
            .execute_job(&job, &crate::exec::Cancel::default(), &mut |_| {})
            .unwrap();
        let kept = fixture.root.join("service/artifacts").join(id);
        assert_eq!(kept.exists(), passes, "{made} {script}: {s:?}");
        if passes {
            assert_eq!(s.status, BuildStatus::Pass, "{made} {script}: {s:?}");
            continue;
        }
        assert_eq!(s.status, BuildStatus::Fail, "{made} {script}: {s:?}");
        let pack = s.steps.iter().find(|s| s.name == "pack").unwrap();
        assert_eq!(pack.status, StepStatus::Fail, "{made} {script}: {s:?}");
        let why = pack.reason.as_deref().unwrap();
        let start = "hgl-ai-demo was not compiled with HGL_AI_BUILD_COMMIT=";
        assert!(why.starts_with(start), "{why}");
    }
}

/// hgl-ai#3522: whatever the program is called and whatever else is in it.
#[tokio::test]
async fn a_unit_whose_scripts_name_the_stamp_is_refused_before_it_runs() {
    let named = "HGL_AI_BUILD_COMMIT=1 cargo build";
    let head = "repo='hgl-ai'\nunit='demo'\n[[step]]\nname='compile'\n";
    let one = format!("{head}run='{named}'\n");
    let other = format!("{head}run={{default='true',windows='{named}'}}\n");
    let file = format!("{head}run='env -i sh tools/pack.sh'\n");
    let sourced = format!("{head}run='cd tools && ./pack.sh'\n");
    for (recipe, by) in [
        (&one, "the script of step compile"),
        (&other, "the script of step compile"),
        (&file, "units/demo/tools/pack.sh"),
        (&sourced, "units/demo/tools/include/settings"),
    ] {
        for purpose in ["artifact", "ready"] {
            let mut fixture = LinkedFixture::with_recipe(recipe).await;
            let origin = fixture.root.join("origin");
            let tools = origin.join("units/demo/tools");
            if recipe == &file {
                fs::create_dir_all(&tools).unwrap();
                fs::write(tools.join("pack.sh"), named).unwrap();
            }
            if recipe == &sourced {
                fs::create_dir_all(tools.join("include")).unwrap();
                executable(&tools.join("pack.sh"), "#!/bin/sh\n. './include/setup'\n");
                fs::write(tools.join("include/setup"), "cd include; . ./settings\n").unwrap();
                fs::write(tools.join("include/settings"), named).unwrap();
            }
            if recipe == &file || recipe == &sourced {
                git(&origin, &["add", "."]);
                git(&origin, &["commit", "-m", "script"]);
            }
            // The change is a branch from main, and an artifact is of main itself.
            let main = git(&origin, &["rev-parse", "HEAD"]);
            fixture.change();
            let (at, dir, key) = match purpose {
                "ready" => (&fixture.head, ".tasks/hgl-ai#12", "host-a=hgl-ai=12"),
                _ => (&main, ".main/hgl-ai", POOLED),
            };
            let src = fixture.linked("work", dir, at);
            fixture.play("make", key, &src);
            let id = "20261218-163500-4c2a43";
            let record = json!({"id":id,"repo":"hgl-ai","issue":12,"head":at,"unit":"demo",
                "purpose":purpose,"asked":{"request":{"body":{"id":id,"issue":12,
                "repo":"hgl-ai","head":at,"unit":"demo","purpose":purpose}}}});
            let job = fixture.lane.prepare(&record, &[], &Default::default());
            let error = job.err().expect("the unit is refused");
            assert!(error.is::<crate::lane::InvalidSteps>(), "{error}");
            let why = error.to_string();
            let says = format!("{by} names HGL_AI_BUILD_COMMIT");
            assert!(why.contains(&says), "{purpose}: {why}");
        }
    }
}

/// hgl-ai#6087: a repository Ready ignores a standalone macOS build script.
#[tokio::test]
async fn a_repository_ready_allows_the_standalone_macos_stamp() {
    let fixture = LinkedFixture::new().await;
    let origin = fixture.root.join("origin");
    let recipe = "repo='hgl-ai'\nunit='repository'\n";
    fs::write(
        origin.join("recipe.toml"),
        format!(
            "{recipe}[[step]]\nname='lint'\nrun='''\ncat ./notes.txt >/dev/null # see golive/account.sh\nsh tools/check.sh\n'''\n"
        ),
    )
    .unwrap();
    fs::write(
        origin.join("tests.toml"),
        format!("{recipe}[[step]]\nname='tests'\nrun='true'\n"),
    )
    .unwrap();
    fs::create_dir(origin.join("tools")).unwrap();
    fs::write(origin.join("tools/check.sh"), "true\n").unwrap();
    fs::create_dir(origin.join("golive")).unwrap();
    fs::write(origin.join("notes.txt"), "HGL_AI_BUILD_COMMIT=0\n").unwrap();
    let account = include_str!("../../../../golive/account.sh");
    assert!(account.contains("HGL_AI_BUILD_COMMIT="));
    fs::write(origin.join("golive/account.sh"), account).unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "repository recipe"]);
    git(&origin, &["switch", "-c", "topic"]);
    fs::write(origin.join("tools/check.sh"), "true # changed\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "change repository script"]);
    let head = git(&origin, &["rev-parse", "HEAD"]);
    git(
        &fixture.common,
        &["-c", "fetch.unpackLimit=100", "fetch", "origin"],
    );
    let src = fixture.linked("work", ".tasks/hgl-ai#12", &head);
    fixture.play("make", "host-a=hgl-ai=12", &src);
    let id = "20261218-163500-4c2a43";
    let record = json!({"id":id,"repo":"hgl-ai","issue":12,"head":head,"unit":"repository",
        "purpose":"ready","asked":{"request":{"body":{"id":id,"issue":12,
        "repo":"hgl-ai","head":head,"unit":"repository","purpose":"ready"}}}});
    if let Err(error) = fixture.lane.prepare(&record, &[], &Default::default()) {
        panic!("{error:#}");
    }
}

/// hgl-ai#3101: a compiler cache's server runs outside the sandbox and starts what its
/// client names. A step gets no wrapper, also where the former setting names one and a
/// server listens where the builder looked for it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cap_gives_a_step_no_compiler_wrapper() {
    use sha2::{Digest, Sha256};
    use std::os::fd::AsRawFd;
    let recipe = "repo='hgl-ai'\nunit='demo'\n[[step]]\nname='seen'\n\
                  run='env > \"$HGL_AI_BUILD_DIR/env\"'\n";
    let mut fixture = LinkedFixture::with_recipe(recipe).await;
    fixture.use_real_cap(&real_cap());
    let service = fixture.root.join("service");
    let cfg = serde_json::from_value(json!({"host":"host-a","root":service,"tree":fixture.root.join("tree"),"checks":fixture.lane.cfg.checks,"toolchain":"fixture",
        "sccache":"/usr/bin/true"}))
    .unwrap();
    fixture.lane = Lane::new(cfg).await.unwrap();
    // A socket's address is short, whatever the length of the test's directory.
    let open = fs::File::open(&service).unwrap();
    let short = format!("/proc/{}/fd/{}", std::process::id(), open.as_raw_fd());
    fixture.lane.cfg.root = short.into();
    let namespace = Sha256::digest(format!("{}\0fixture\0", fixture.lane.platform()));
    let cache = fixture.lane.cfg.root.join("sccache");
    let cache = cache.join(hex::encode(namespace));
    fs::create_dir_all(&cache).unwrap();
    let _server = std::os::unix::net::UnixListener::bind(cache.join("socket")).unwrap();

    let task = fixture.linked("task", ".tasks/hgl-ai#12", &fixture.head);
    fixture.play("make", "host-a=hgl-ai=12", &task);
    let record = json!({"id":"20261218-163500-4c2a41","repo":"hgl-ai","issue":12,
        "head":fixture.head,"unit":"demo","purpose":"iterate","asked":{"request":{"body":{
        "issue":12,"repo":"hgl-ai","head":fixture.head,"unit":"demo","purpose":"iterate"}}}});
    let lane = &fixture.lane;
    let job = lane.prepare(&record, &[], &Default::default()).unwrap();
    let summary = lane
        .execute_job(&job, &crate::exec::Cancel::default(), &mut |_| {})
        .unwrap();
    assert_eq!(
        summary.status,
        crate::build::BuildStatus::Pass,
        "{summary:?}"
    );
    let env = fs::read_to_string(Path::new(&job.ws.build).join("env")).unwrap();
    let names: Vec<_> = env
        .lines()
        .filter_map(|l| Some(l.split_once('=')?.0))
        .collect();
    assert!(names.contains(&"HGL_AI_BUILD_DIR"), "{names:?}");
    let wrapper = |name: &&str| crate::cache::sets_rust_wrapper(name);
    assert!(!names.iter().any(wrapper), "{names:?}");
}

/// A crate of a registry unpacks into the Cargo home. The account's is closed to a step,
/// so each checkout has its own, for an ordinary build and for the lander's gate.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_cap_lets_a_step_build_a_registry_crate_in_its_own_cargo_home() {
    // Cargo cannot build below a directory with a colon in its name.
    let fixture = LinkedFixture::rooted(
        "tree-root",
        r#"repo='hgl-ai'
unit='demo'
[[step]]
name='compile'
run='cargo build --locked --offline'
parser='cargo'
"#,
    )
    .await;
    let origin = fixture.root.join("origin");
    let base = fixture.head.as_str();
    git(&origin, &["switch", "--quiet", "-c", "candidate"]);
    registry_crate(&origin.join("units/demo"));
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-m", "candidate"]);
    let head = git(&origin, &["rev-parse", "HEAD"]);
    git(&origin, &["switch", "--quiet", "main"]);
    git(
        &origin,
        &["merge", "--quiet", "--no-ff", "-m", "gate", "candidate"],
    );
    let merged = git(&origin, &["rev-parse", "HEAD"]);
    git(&fixture.common, &["fetch", "--quiet", "origin"]);
    git(&origin, &["reset", "--quiet", "--hard", base]);
    fixture.use_real_cap(&real_cap());
    // As the service does before its first job: a lane can have a rustup home of its own.
    fixture.lane.exec.take_over(&Default::default()).unwrap();

    let mut homes = Vec::new();
    for (purpose, issue, at) in [("iterate", 12, &head), ("gate", 13, &merged)] {
        let src = fixture.linked(purpose, &format!(".tasks/hgl-ai#{issue}"), at);
        fixture.play("make", &format!("host-a=hgl-ai={issue}"), &src);
        let mut body = json!({"issue":issue,"repo":"hgl-ai","head":head,"unit":"demo",
            "purpose":purpose});
        if purpose == "gate" {
            body["base"] = base.into();
        }
        let mut record = body.clone();
        record["id"] = format!("20261223-070000-4c2a{issue}").into();
        record["asked"] = json!({"request":{"env":{"about":{"issue":issue}},"body":body}});
        let job = fixture
            .lane
            .prepare(&record, &[], &Default::default())
            .unwrap();
        let summary = fixture
            .lane
            .execute_job(&job, &crate::exec::Cancel::default(), &mut |_| {})
            .unwrap();
        let log = Path::new(&summary.log_dir).join("compile.log");
        assert_eq!(
            summary.status,
            crate::build::BuildStatus::Pass,
            "{purpose}: {summary:?}\n{}",
            fs::read_to_string(log).unwrap_or_default()
        );
        let home = Path::new(&job.ws.build).join("cargo-home");
        assert!(home.starts_with(src.parent().unwrap()));
        assert!(home.join("registry/src").is_dir(), "{purpose}");
        homes.push(home);
    }
    assert_ne!(homes[0], homes[1]);
}

/// hgl-ai#3563: what a step leaves in the Cargo home would change each later build of the
/// checkout, and no diff shows it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_next_build_of_a_checkout_uses_no_settings_or_sources_that_a_step_left() {
    let fixture = LinkedFixture::new().await;
    let head = fixture.head.clone();
    let src = fixture.linked("task", ".tasks/hgl-ai#12", &head);
    fixture.play("make", "host-a=hgl-ai=12", &src);
    let prepare = |id: &str| {
        let record = json!({"id":id,"repo":"hgl-ai","issue":12,"head":head,"unit":"demo",
            "purpose":"iterate","asked":{"request":{"body":{"issue":12,"repo":"hgl-ai",
            "head":head,"unit":"demo","purpose":"iterate"}}}});
        let lane = &fixture.lane;
        lane.prepare(&record, &[], &Default::default()).unwrap()
    };
    let first = prepare("20261218-163500-4c2a30");
    assert_eq!(first.meta.slot, Some(crate::build::SlotUse::Cold));
    let home = Path::new(&first.ws.build).join("cargo-home");
    let left = [
        "config.toml",
        "config",
        "bin/cargo",
        "registry/src/a/lib.rs",
    ];
    let kept = "registry/cache/a.crate";
    for path in left.iter().chain([&kept]) {
        let path = home.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "left").unwrap();
    }
    // The fixture writes the files a step would leave. Record the roots as the
    // executor would after launching that step.
    fixture
        .lane
        .exec
        .build_roots()
        .unwrap()
        .record(src.parent().unwrap())
        .unwrap();
    let second = prepare("20261218-163500-4c2a31");
    assert_eq!(second.meta.slot, Some(crate::build::SlotUse::Warm));
    assert_eq!(second.ws.build, first.ws.build);
    for path in left {
        assert!(!home.join(path).exists(), "{path}");
    }
    assert!(home.join(kept).is_file());
}

/// hgl-ai#3563: the approvals of a landed recipe count for the repository that it names.
#[tokio::test]
async fn a_landed_recipe_of_another_repository_approves_nothing() {
    let text = |repo: &str| {
        format!(
            "repo='{repo}'\nunit='demo'\n[[step]]\nname='lint'\nrun='true'\npackage='a'\n\
             [[left_out]]\nwhat='package'\npackage='a'\nby='a'\non='2026-12-23'\nwhy='a'\n"
        )
    };
    let fixture = LinkedFixture::with_recipe(&text("other")).await;
    let origin = fixture.root.join("origin");
    git(&origin, &["switch", "-q", "-c", "topic"]);
    fs::write(origin.join("units/demo/recipe.toml"), text("hgl-ai")).unwrap();
    git(&origin, &["commit", "-qam", "change"]);
    let head = git(&origin, &["rev-parse", "HEAD"]);
    git(&origin, &["switch", "-q", "main"]);
    git(&fixture.common, &["fetch", "-q", "origin"]);
    let src = fixture.linked("task", ".tasks/hgl-ai#12", &head);
    fixture.play("make", "host-a=hgl-ai=12", &src);
    // The second load has the recipe that the first one kept.
    for (n, purpose) in ["iterate", "custom"].into_iter().enumerate() {
        let id = format!("20261218-163500-4c2a3{n}");
        let record = json!({"id":id,"repo":"hgl-ai","issue":12,"head":head,"unit":"demo",
            "purpose":purpose,"asked":{"request":{"body":{"issue":12,"repo":"hgl-ai",
            "head":head,"unit":"demo","purpose":purpose}}}});
        let job = fixture.lane.prepare(&record, &[], &Default::default());
        let why = job
            .err()
            .expect("the landed recipe is another's")
            .to_string();
        assert_eq!(why, "recipe names another repository", "{purpose}");
    }
}

/// Make `unit` a package with one dependency, from a registry in its own directory.
#[cfg(target_os = "linux")]
fn registry_crate(unit: &Path) {
    use sha2::{Digest, Sha256};
    let put = |path: &str, text: &str| {
        let path = unit.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")
    };
    put("dep-0.1.0/Cargo.toml", &package("dep"));
    put("dep-0.1.0/src/lib.rs", "pub fn one() -> u8 { 1 }\n");
    fs::create_dir(unit.join("registry")).unwrap();
    let packed = Command::new("tar")
        .args(["-czf", "registry/dep-0.1.0.crate", "dep-0.1.0"])
        .current_dir(unit)
        .status()
        .unwrap();
    assert!(packed.success());
    fs::remove_dir_all(unit.join("dep-0.1.0")).unwrap();
    let sum = Sha256::digest(fs::read(unit.join("registry/dep-0.1.0.crate")).unwrap());
    let sum = hex::encode(sum);
    let row = json!({"name":"dep","vers":"0.1.0","deps":[],"features":{},"cksum":sum,
        "yanked":false});
    put("registry/index/3/d/dep", &format!("{row}\n"));
    put(
        ".cargo/config.toml",
        "[source.crates-io]\nreplace-with = 'near'\n[source.near]\nlocal-registry = 'registry'\n",
    );
    put(
        "Cargo.toml",
        &format!("{}[dependencies]\ndep = \"0.1\"\n", package("demo")),
    );
    put("src/lib.rs", "pub fn two() -> u8 { dep::one() * 2 }\n");
    put(
        "Cargo.lock",
        &format!(
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n\
             dependencies = [\n \"dep\",\n]\n\n[[package]]\nname = \"dep\"\n\
             version = \"0.1.0\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"{sum}\"\n"
        ),
    );
}

/// The account's configuration is in a home that cap grants no command. A fetch still
/// follows it, and a local query cannot see its credentials.
#[cfg(target_os = "linux")]
#[test]
fn real_cap_gives_a_fetch_the_accounts_git_configuration() {
    use crate::{cap::Method, exec::launch::Launcher};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let clone = root.join("clone");
    let upstream = clone.join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&clone, &["init", "--quiet", "--bare"]);
    git(&upstream, &["init", "--quiet", "--bare", "-b", "main"]);
    let empty = git(&upstream, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&upstream, &["commit-tree", "-m", "one", &empty]);
    git(&upstream, &["update-ref", "refs/heads/main", &commit]);
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    // Only for this repository, as an account can keep one forge's credential.
    fs::write(
        home.join("config"),
        format!(
            "[includeIf \"gitdir:{}\"]\n path = credentials\n",
            clone.display()
        ),
    )
    .unwrap();
    fs::write(
        home.join("credentials"),
        format!(
            "[http]\n extraHeader = secret\n[url \"{}\"]\n insteadOf = forge:demo\n",
            upstream.display()
        ),
    )
    .unwrap();
    fs::write(clone.join("real-cap"), real_cap()).unwrap();
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    let run = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&clone)
            .env("GIT_CONFIG_GLOBAL", home.join("config"))
            .env("GIT_CONFIG_NOSYSTEM", "1");
        let launch = launcher.start("git", &[&clone], &[]).unwrap();
        launch.capture(&cmd).unwrap()
    };
    let fetch = run(&["fetch", "forge:demo", "+main:refs/heads/input"]);
    assert!(
        fetch.status.success(),
        "{}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    let input = run(&["rev-parse", "refs/heads/input"]);
    assert_eq!(String::from_utf8_lossy(&input.stdout).trim(), commit);
    let header = run(&["config", "--get", "http.extraHeader"]);
    assert_eq!(header.status.code(), Some(1));
    assert!(header.stdout.is_empty());
}

/// hgl-ai#4539: a Mac build home has a plain Rust in `toolchain` and no rustup. Its Cargo
/// runs in the dependency fetch, which reads its `bin` and `lib` and nothing beside them, in
/// that directory or in the home.
#[cfg(target_os = "linux")]
#[test]
fn real_cap_lets_a_fetch_run_the_plain_rust_of_the_home() {
    use crate::{
        cap::Method,
        exec::local::{FetchChild, Local},
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = root.join("home");
    let toolchain = home.join("toolchain");
    for dir in ["toolchain/bin", "toolchain/lib/rustlib", "src"] {
        fs::create_dir_all(home.join(dir)).unwrap();
    }
    fs::write(home.join("src/real-cap"), real_cap()).unwrap();
    fs::write(toolchain.join("lib/library"), "library").unwrap();
    for dir in [&home, &toolchain] {
        fs::write(dir.join("private"), "private").unwrap();
    }
    let cargo = toolchain.join("bin/cargo");
    let script = format!(
        "#!/bin/sh\nset -eu\ncat '{0}/lib/library'\n\
         if cat '{1}/private'; then exit 11; fi\n\
         if cat '{0}/private'; then exit 13; fi\n\
         if echo no > '{0}/lib/new'; then exit 12; fi\necho; echo done\n",
        toolchain.display(),
        home.display()
    );
    executable(&cargo, &script);

    let local = Local::new(
        root.join("service"),
        Default::default(),
        crate::git::Git::isolated(&home.join("none")),
    )
    .recorded_with(Method::Rlimit)
    .unwrap();
    let layout = local.fetch_layout().unwrap();
    let run = layout.root.join("runs/one");
    fs::create_dir(&run).unwrap();
    let src = home.join("src");
    let log = root.join("fetch.log");
    let mut cmd = Command::new(&cargo);
    cmd.current_dir(&src);
    let ran = |cargo| {
        let fetch = FetchChild {
            home: &home,
            checkout: &src,
            layout: &layout,
            run: &run,
            rustup_home: None,
            cargo,
        };
        let ran = local.fetch_child(&fetch, &cmd, &log, &Default::default());
        (ran, fs::read_to_string(&log).unwrap_or_default())
    };
    let (with, text) = ran(Some(&*cargo));
    assert_eq!(with.exit, Some(0), "{with:?}\n{text}");
    assert!(
        text.contains("library") && printed(&text).ends_with("done\n"),
        "{text}"
    );
    assert!(!toolchain.join("lib/new").exists());
    // The control: it is this grant that lets it run.
    let (without, text) = ran(None);
    assert_ne!(without.exit, Some(0), "{without:?}\n{text}");
}

/// hgl-ai#4609: a unit is a Cargo workspace of its own whose manifest names a package beside
/// it. The dependency fetch reads the checkout that has both, and nothing beside that. On
/// macOS the rest of the way to a build runs under its profiles too. A builder step there is
/// under a profile already and profiles cannot nest, so in one the fetch must be refused
/// (hgl-ai#5198). GitHub's macOS `test` job runs the rest outside any profile (hgl-ai#5212).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn real_cap_lets_a_fetch_read_the_packages_beside_its_unit() {
    use crate::{
        cap::Method,
        exec::{
            Executor,
            local::{FetchChild, Local},
        },
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let checkout = root.join("tree/src");
    let put = |path: &str, text: &str| {
        let path = checkout.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    let package = "version = \"0.1.0\"\nedition = \"2024\"\n";
    let library = format!("[package]\nname = \"near\"\n{package}");
    put("near/Cargo.toml", &library);
    put("near/src/lib.rs", "pub fn one() -> u8 { 1 }\n");
    put(
        "units/demo/Cargo.toml",
        &format!(
            "[workspace]\n[package]\nname = \"demo\"\n{package}\
             [dependencies]\nnear = {{ path = \"../../near\" }}\n"
        ),
    );
    put(
        "units/demo/src/lib.rs",
        "pub fn two() -> u8 { near::one() * 2 }\n",
    );
    put(
        "units/demo/Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n\
         dependencies = [\n \"near\",\n]\n\n[[package]]\nname = \"near\"\nversion = \"0.1.0\"\n",
    );
    put("units/demo/main.c", "int main(void) { return 0; }\n");
    put(".git/config", "secret");
    put("near/.git", "secret");
    fs::write(root.join("tree/beside"), "beside").unwrap();

    let local = Local::new(
        root.join("service"),
        Default::default(),
        crate::git::Git::isolated(&root.join("none")),
    )
    .require_seatbelt(cfg!(target_os = "macos"))
    .recorded_with(Method::Rlimit)
    .unwrap();
    // As the service does before its first job: a lane can have a rustup home of its own.
    local.take_over(&Default::default()).unwrap();
    let layout = local.fetch_layout().unwrap();
    let cap = real_cap();
    fs::write(layout.root.join("real-cap"), &cap).unwrap();
    put("real-cap", &cap);
    let [build, tmp, logs] = ["build", "tmp", "logs"].map(|d| root.join("tree").join(d));
    for dir in [&build, &tmp, &logs] {
        fs::create_dir(dir).unwrap();
    }
    let ws = crate::exec::Workspace {
        src: checkout.display().to_string(),
        build: build.display().to_string(),
        tmp: tmp.display().to_string(),
        job: Some(root.join("tree").display().to_string()),
        clone: None,
        base_sha: None,
        slot: true,
    };
    let cancel = Default::default();
    let fetched = local.profiled_fetch(&ws, "units/demo", None, Default::default(), &logs, &cancel);
    #[cfg(target_os = "macos")]
    if crate::procs::macos::is_confined() {
        let why = "cargo: hgl-ai cap: cannot apply a nested Seatbelt profile (log fetch-cargo.log)";
        assert_eq!(fetched, Err(why.into()));
        return;
    }
    let text = fs::read_to_string(logs.join("fetch-cargo-offline.log")).unwrap_or_default();
    assert_eq!(fetched, Ok(Vec::new()), "{text}");

    // What a child of the fetch can read, by the words that it prints.
    let run = layout.root.join("runs/one");
    fs::create_dir(&run).unwrap();
    let read = |path: &Path| {
        let mut cmd = Command::new("/bin/cat");
        cmd.arg(path).current_dir(&run);
        let log = logs.join("read.log");
        let fetch = FetchChild {
            home: &root.join("home"),
            checkout: &checkout,
            layout: &layout,
            run: &run,
            rustup_home: None,
            cargo: None,
        };
        let ran = local.fetch_child(&fetch, &cmd, &log, &cancel);
        assert_eq!(ran.error, None, "{path:?}");
        (ran.exit == Some(0)).then(|| printed(&fs::read_to_string(&log).unwrap()).to_owned())
    };
    assert_eq!(read(&checkout.join("near/Cargo.toml")), Some(library));
    assert_eq!(read(&root.join("tree/beside")), None);
    // Linux has no rule that hides a part of a directory.
    #[cfg(target_os = "macos")]
    {
        for git in [".git/config", "near/.git"] {
            assert_eq!(read(&checkout.join(git)), None, "{git}");
        }
        let log = logs.join("cargo-preflight.log");
        let why = local.gate_preflight(&ws, "units/demo", &log, &cancel);
        let text = fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(why, None, "{text}");
        assert!(!text.contains("error"), "{text}");
        let indices = local.prepare_step_dirs(&ws, &[0]).unwrap();
        let step = crate::exec::StepSpec {
            cxx_seed: None,
            limit_slice: false,
            track_profile: false,
            slice: Default::default(),
            scratch: Some(crate::exec::step_tmp(&indices, 0)),
            cargo: None,
            name: "compile".into(),
            // Apple's `cc` cannot link in one call without the account's own temporary
            // directory, and `cat` looks at its stdout.
            script: "set -e\ncargo build --locked --offline\n\
                     cc main.c -o \"$CARGO_TARGET_DIR/main\"\n\"$CARGO_TARGET_DIR/main\"\n\
                     cat main.c\necho opened > /dev/fd/1"
                .into(),
            cwd: "units/demo".into(),
            env: vec![(
                "CARGO_TARGET_DIR".into(),
                build.join("target").display().to_string(),
            )],
            mem_bytes: 4 << 30,
            time: std::time::Duration::from_secs(300),
            address_limit: false,
            pooled: false,
            macos_debug: false,
        };
        let log = logs.join("compile.log");
        let ran = local.run_step(&ws, &step, &log, &cancel);
        let text = fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(ran.exit, Some(0), "{ran:?}\n{text}");
        assert!(text.ends_with("return 0; }\nopened\n"), "{text}");
        assert!(!text.contains("xcrun"), "{text}");
    }
}

/// The version check starts the real `rustc` of a plain Rust, which loads its libraries
/// from the directory above its `bin` (hgl-ai#4539).
#[cfg(target_os = "linux")]
#[test]
fn real_cap_runs_a_plain_rustc_for_its_version() {
    use crate::{
        cap::Method,
        exec::{
            launch::Launcher,
            toolchain::{Ensure, ensure},
        },
    };
    let says = |args: &[&str]| {
        let out = Command::new("rustc").args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let bin = Path::new(says(&["--print", "sysroot"]).trim()).join("bin");
    let version = says(&["-vV"]);
    let release = version.lines().find_map(|l| l.strip_prefix("release: "));
    let release = release.unwrap();
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    for dir in ["home", "src", "fetch"] {
        fs::create_dir(root.join(dir)).unwrap();
    }
    fs::write(root.join("fetch/real-cap"), real_cap()).unwrap();
    let launcher = Launcher::recorded(root.join("records"), Method::Rlimit);
    let check = |channel: &str| {
        let pin = format!("[toolchain]\nchannel = \"{channel}\"\n");
        fs::write(root.join("src/rust-toolchain.toml"), pin).unwrap();
        let e = Ensure {
            src: &root.join("src"),
            cargo: Some(&bin.join("cargo")),
            home: &root.join("home"),
            rustup_home: None,
            path: bin.as_os_str(),
            root: &root.join("fetch"),
            lock: &root.join("fetch/lock"),
            log_dir: &root,
            launcher: &launcher,
        };
        ensure(&e, &Default::default())
    };
    let log = || fs::read_to_string(root.join("rustc-version.log")).unwrap_or_default();
    assert_eq!(check(release), Ok(()), "{}", log());
    let err = check("1.1").unwrap_err();
    assert!(
        err.contains("names Rust 1.1,") && err.contains(&format!("is {release}.")),
        "{err}"
    );
}

/// The fetch of main runs in the shared clone. An account's settings for the checkout or
/// its branch (a credential, a rewritten URL) still reach it.
#[cfg(target_os = "linux")]
#[test]
fn real_cap_fetches_main_with_the_settings_of_the_linked_checkout() {
    use crate::{
        cap::Method,
        exec::{Executor, local::Local},
        git::Git,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let clone = root.join("clones/demo");
    let upstream = clone.join("upstream");
    fs::create_dir_all(&upstream).unwrap();
    git(&clone, &["init", "--quiet", "--bare", "-b", "main"]);
    // Without the account's settings there is nothing at this address.
    let url = root.join("nowhere");
    let url = url.to_str().unwrap();
    git(&clone, &["remote", "add", "origin", url]);
    git(&upstream, &["init", "--quiet", "--bare", "-b", "main"]);
    let empty = git(&upstream, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let start = git(&clone, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let start = git(&clone, &["commit-tree", "-m", "start", &start]);
    let src = root.join("task/src");
    let checkout = src.to_str().unwrap();
    git(
        &clone,
        &[
            "worktree", "add", "--quiet", "-b", "topic", checkout, &start,
        ],
    );
    let own = git(&src, &["rev-parse", "--absolute-git-dir"]);
    assert_eq!(Path::new(&own).parent(), Some(&*clone.join("worktrees")));
    fs::write(clone.join("real-cap"), real_cap()).unwrap();
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    fs::write(
        home.join("forge"),
        format!("[url \"{}\"]\n insteadOf = \"{url}\"\n", upstream.display()),
    )
    .unwrap();
    let config = home.join("config");
    let local = Local::new(
        root.join("service"),
        Default::default(),
        Git::isolated(&config),
    )
    .recorded_with(Method::Rlimit)
    .unwrap();
    for (condition, holds) in [
        (format!("gitdir:{own}"), true),
        ("onbranch:topic".to_owned(), true),
        ("onbranch:main".to_owned(), false),
    ] {
        let commit = git(&upstream, &["commit-tree", "-m", &condition, &empty]);
        git(&upstream, &["update-ref", "refs/heads/main", &commit]);
        let include = format!("[includeIf \"{condition}\"]\n path = forge\n");
        fs::write(&config, include).unwrap();
        let fetched = local.fetch_main(checkout, "demo", &Default::default());
        assert_eq!(fetched.is_ok(), holds, "{condition}: {fetched:?}");
        if holds {
            assert_eq!(git(&clone, &["rev-parse", "origin/main"]), commit);
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pinned_resource_is_reused_only_from_the_landed_producer() {
    use crate::build::ResourceResult::{Made, Taken};
    let Some(cap) = resource_cap("pinned_resource_is_reused_only_from_the_landed_producer") else {
        return;
    };
    let repos = tempfile::tempdir().unwrap();
    let tool = repos.path().join("tool");
    let data = repos.path().join("data");
    for dir in [&tool, &data] {
        fs::create_dir(dir).unwrap();
        git(dir, &["init", "-b", "main"]);
    }
    fs::write(data.join("value"), "one").unwrap();
    git(&data, &["add", "."]);
    git(&data, &["commit", "-m", "data"]);
    git(
        &tool,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "../data",
            "data",
        ],
    );
    // Build a real locked registry dependency without a public registry.
    registry_crate(&tool);
    fs::remove_dir_all(tool.join(".cargo")).unwrap();
    let registry = repos.path().join("registry");
    fs::rename(tool.join("registry"), &registry).unwrap();
    let manifest = tool.join("Cargo.toml");
    let package = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        format!("{package}\n[workspace]\nmembers=['member']\n"),
    )
    .unwrap();
    fs::create_dir_all(tool.join("member/src")).unwrap();
    fs::write(
        tool.join("member/Cargo.toml"),
        "[package]\nname='member'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(tool.join("member/src/lib.rs"), "").unwrap();
    let lock = tool.join("Cargo.lock");
    let mut text = fs::read_to_string(&lock).unwrap();
    text.push_str("\n[[package]]\nname='member'\nversion='0.1.0'\n");
    fs::write(&lock, &text).unwrap();
    fs::write(tool.join("member/Cargo.lock"), &text).unwrap();
    fs::write(
        tool.join("src/main.rs"),
        r#"fn main() {
            if std::env::args().nth(1).as_deref() == Some("offline") {
                let error = std::net::TcpListener::bind(("127.0.0.1",0)).unwrap_err();
                assert_eq!(error.kind(),std::io::ErrorKind::PermissionDenied);
            }
            assert_eq!(dep::one(),1);
            print!("{}",include_str!("../data/value"));
        }"#,
    )
    .unwrap();
    fs::write(
        tool.join("standalone.rs"),
        r#"fn main() { print!("{}", include_str!("data/value")); }"#,
    )
    .unwrap();
    git(&tool, &["add", "."]);
    git(&tool, &["commit", "-m", "tool"]);
    let first = git(&tool, &["rev-parse", "HEAD"]);
    let recipe = format!(
        r#"repo='hgl-ai'
unit='demo'
[[git]]
name='tool'
repo='tool'
rev='{first}'
[[resource]]
name='compiler'
mode='plain'
paths=[]
git='tool'
lock='Cargo.lock'
platforms=['linux']
output='bin'
run='''
set -eu
cd "$HGL_AI_RESOURCE_SRC"
test "$CARGO_NET_OFFLINE" = true
cargo build --offline --locked
"$CARGO_TARGET_DIR/debug/demo" offline
mkdir "$HGL_AI_BUILD_DIR/bin"
cp "$CARGO_TARGET_DIR/debug/demo" "$HGL_AI_BUILD_DIR/bin/tool"
'''
[[step]]
name='use'
needs=['resource:compiler/plain']
run='test "$("$HGL_AI_RESOURCE_COMPILER/tool")" = one'
"#
    );
    let mut fixture = LinkedFixture::with_recipe(&recipe).await;
    // A recorded lane provisions its own Rustup home at service startup.
    fixture.lane.exec.take_over(&Default::default()).unwrap();
    // The fetch fixture supplies the crate and its sparse index entry.
    let seed = fixture.lane.cfg.root.join("registry-seed");
    let entry = fs::read_to_string(registry.join("index/3/d/dep")).unwrap();
    fs::create_dir(&seed).unwrap();
    fs::write(seed.join("config.toml"), "[net]\noffline = true\n").unwrap();
    let registry_seed = seed.join("registry");
    let registry_id = crate::exec::fetch::tests::sparse_index(
        &registry_seed,
        "3/d/dep",
        "0.1.0",
        entry.trim(),
        "https://example.invalid",
    );
    let cache = registry_seed.join("cache").join(registry_id);
    fs::create_dir_all(&cache).unwrap();
    fs::copy(
        registry.join("dep-0.1.0.crate"),
        cache.join("dep-0.1.0.crate"),
    )
    .unwrap();
    // The producer runs under the real offline profile.
    fs::write(fixture.lane.cfg.root.join("real-cap"), cap).unwrap();
    fixture.lane.cfg.git_urls = [
        ("tool".into(), tool.display().to_string()),
        ("data".into(), data.display().to_string()),
    ]
    .into();
    let build = |issue, head: &str| {
        fixture
            .resource_build(issue, head, crate::build::BuildStatus::Pass)
            .1
            .resources[0]
            .clone()
    };
    let made = build(11, &fixture.head);
    assert!(matches!(made.result, Made { .. }));
    let taken = build(12, &fixture.head);
    assert!(matches!(taken.result, Taken { .. }));
    assert_eq!(taken.key, made.key);

    git(&tool, &["commit", "--allow-empty", "-m", "another pin"]);
    let next = recipe.replace(&first, &git(&tool, &["rev-parse", "HEAD"]));
    let origin = fixture.root.join("origin");
    let commit = |text: &str| {
        fs::write(origin.join("units/demo/recipe.toml"), text).unwrap();
        git(&origin, &["commit", "-am", "recipe"]);
        let head = git(&origin, &["rev-parse", "HEAD"]);
        git(&fixture.common, &["fetch", "origin"]);
        head
    };
    let landed = commit(&next);
    let changed = build(13, &landed);
    assert!(matches!(changed.result, Made { .. }));
    assert_ne!(changed.key, made.key);
    git(&origin, &["switch", "-c", "topic"]);
    let topic = commit(&next.replace("set -eu", "set -eu\necho private"));
    let private = build(14, &topic);
    assert!(matches!(private.result, Made { .. }));
    assert!(
        !fixture
            .lane
            .cfg
            .root
            .join("resource-store")
            .join(private.key)
            .exists()
    );
    assert!(matches!(build(15, &topic).result, Made { .. }));
    let again = build(16, &landed);
    assert_eq!(again.key, changed.key);
    assert!(matches!(again.result, Taken { .. }));

    let bad = commit(
        &next
            .replace("lock='Cargo.lock'", "lock='member/Cargo.lock'")
            .replace(
                "run='test",
                "run='test -z \"$HGL_AI_RESOURCE_COMPILER\" || test",
            ),
    );
    let (_, summary) = fixture.resource_build(17, &bad, crate::build::BuildStatus::Pass);
    assert!(matches!(
        summary.resources[0].result,
        crate::build::ResourceResult::Missing
    ));
    let log =
        fs::read_to_string(Path::new(&summary.log_dir).join("@fetch-compiler-plain.log")).unwrap();
    assert!(log.contains("not the workspace lock"), "{log}");

    // A standalone compiler invocation needs the lane's Rustup home without a fetch.
    let (before, rest) = next.split_once("run='''").unwrap();
    let (_, after) = rest.split_once("'''").unwrap();
    let before = before.replace("lock='Cargo.lock'\n", "");
    let head = commit(&format!(
        r#"{before}run='''
set -eu
cd "$HGL_AI_RESOURCE_SRC"
mkdir "$HGL_AI_BUILD_DIR/bin"
rustc standalone.rs -o "$HGL_AI_BUILD_DIR/bin/tool"
'''{after}"#
    ));
    let (_, summary) = fixture.resource_build(18, &head, crate::build::BuildStatus::Pass);
    assert!(matches!(summary.resources[0].result, Made { .. }));
    assert!(
        !Path::new(&summary.log_dir)
            .join("@fetch-compiler-plain.log")
            .exists()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn skipped_and_test_only_resources_wait_for_packing() {
    let recipe = r#"repo='hgl-ai'
unit='demo'
[[step]]
name='use'
needs=['resource:used/plain']
run='test -f "$HGL_AI_RESOURCE_USED/data"'
[[step]]
name='other'
on=['release']
needs=['resource:omitted/plain']
run='exit 2'
"#;
    let mut text = recipe.to_owned();
    for name in ["omitted", "used", "test_only"] {
        text.push_str(&format!(
            r#"
[[resource]]
name='{name}'
mode='plain'
output='out'
platforms=['linux']
paths=['units/demo/unit.toml']
run='mkdir "$HGL_AI_BUILD_DIR/out" && cp unit.toml "$HGL_AI_BUILD_DIR/out/data"'
"#
        ));
    }
    let failed = LinkedFixture::with_recipe(&text.replace("test -f", "false && test -f")).await;
    let (_, summary) = failed.resource_build(18, &failed.head, crate::build::BuildStatus::Fail);
    let log = |name: &str| Path::new(&summary.log_dir).join(format!("@resource-{name}-plain.log"));
    assert!(log("used").is_file());
    assert!(!log("omitted").exists());
    assert!(!log("test_only").exists());
    let passed = LinkedFixture::with_recipe(&text).await;
    let (_, summary) = passed.resource_build(19, &passed.head, crate::build::BuildStatus::Pass);
    assert_eq!(summary.resources.len(), 3);
    for row in summary.resources {
        let crate::build::ResourceResult::Made { .. } = row.result else {
            panic!("{row:?}")
        };
        assert!(
            passed
                .lane
                .cfg
                .root
                .join("artifacts")
                .join(&summary.id)
                .join(format!("@resource/{}/plain.tar", row.name))
                .is_file()
        );
    }
}
