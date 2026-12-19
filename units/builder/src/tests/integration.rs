//! One real local run against played neighbours.
use crate::{
    lane::Lane,
    service::{Builder, Worker},
};
use hgl_ai_kit::{
    Reply, State,
    testing::player::{Contracts, Player},
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
fn script(file: &Path, run: &str) {
    fs::write(file, format!("#!/bin/sh\nset -eu\n{run}\n")).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}
fn git(src: &Path, args: &[&str]) -> String {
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
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("unit.toml"), "name='demo'\n").unwrap();
    fs::write(
        unit.join("recipe.toml"),
        r#"
repo="hgl-ai"
unit="demo"
[[step]]
name="compile"
run="printf demo > $HGL_AI_BUILD_DIR/demo && chmod +x $HGL_AI_BUILD_DIR/demo"
artifacts=["$HGL_AI_BUILD_DIR/demo"]
"#,
    )
    .unwrap();
    fs::write(
        unit.join("tests.toml"),
        "[[step]]\nname='test'\nrun='touch TESTED; exit 1'\n",
    )
    .unwrap();
    git(&src, &["init", "-b", "main"]);
    git(&src, &["add", "."]);
    git(&src, &["commit", "-m", "demo"]);
    git(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let head = git(&src, &["rev-parse", "HEAD"]);
    let tree = root.join("tree");
    let checks = root.join("checks");
    script(
        &tree,
        &format!(
            "test \"$1\" = make\necho '{}'",
            json!({"key":"host-a=hgl-ai=12","dir":root})
        ),
    );
    script(&checks, "echo \"$1\" >> \"$HGL_AI_BUILD_DIR/checked\"");
    let examples = examples::Examples::new();
    let roots = examples.roots();
    assert!(examples.manifest().is_file());
    let mut p = Player::new(&roots).unwrap();
    let hub = p.connect("builder");
    let cfg:crate::lane::Settings=serde_json::from_value(json!({"host":"host-a","root":root.join("service"),"contracts":roots[0],"tree":tree,"checks":checks,"toolchain":"example"})).unwrap();
    let mut peer_cfg = cfg.clone();
    peer_cfg.host = "host-b".into();
    peer_cfg.root = root.join("peer");
    let peer = Worker::new(Lane::new(peer_cfg).unwrap());
    let worker = Worker::new(Lane::new(cfg).unwrap());
    let routing = worker.start(hub.clone()).await.unwrap();
    let peer_routing = peer.start(hub.clone()).await.unwrap();
    // The kit gave this ask to host-b. Only the role's host-a has
    // the task tree and may run it. Fetch through host-b too.
    let service = Builder::<Worker>::service(hub.clone())
        .start(Builder::new(Contracts::open(&roots).unwrap(), peer.clone()))
        .await
        .unwrap();
    let mut req: Value = serde_json::from_str(include_str!(
        "../../../../contracts/builder/req.builder.run.v1.examples/ok/ready.json"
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
    assert_eq!(events.first().unwrap().env.kind, "evt.builder.progress");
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
    // work. A superseding fresh build invalidates both answers.
    req["body"]["id"] = "20261218-163500-4c2a20".into();
    let second = ask(&mut p, &req).await["id"].clone();
    wait_result(&p, &second).await;
    let doc = hub
        .doc_get(&format!("doc.builder.build.{}", second.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["reused"]["from"], id);
    assert!(
        p.contracts
            .check("doc.builder.build.v1", &doc.value)
            .is_empty()
    );
    let mut fresh = p
        .contracts
        .examples("override.builder.v1")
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
        .examples("req.builder.again.v1")
        .unwrap()
        .0
        .remove(0)
        .value;
    again["body"]["id"] = second;
    let third = ask(&mut p, &again).await["id"].clone();
    wait_result(&p, &third).await;
    let answer = hub
        .doc_get(&format!("doc.builder.build.{}", third.as_str().unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&answer.value["reused"]["from"], new);
    worker.drained().await;
    service.stop().await.unwrap();
    peer_routing.abort();
    routing.abort();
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
#[path = "../../tests/support/examples.rs"]
mod examples;
