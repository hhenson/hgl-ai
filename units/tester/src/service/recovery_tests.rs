//! Crash boundaries after the tree claim and before the outcome commits.
use super::*;
use crate::examples::Examples;
use futures::StreamExt;
use hgl_ai_kit::testing::player::Player;
use std::path::Path;

fn worker(root: &Path) -> Worker {
    let cfg = serde_json::from_value(json!({
        "host":"test-a", "root":root, "contracts":"unused",
        "tree":Path::new("tests/support/tree").canonicalize().unwrap()
    }))
    .unwrap();
    Worker::new(Lane::new(cfg).unwrap())
}

async fn running(p: &Player, h: &dyn Hub) -> (Value, Summary) {
    let mut ready = p
        .contracts
        .examples("doc.tester.run.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("ready-from-built.json"))
        .unwrap()
        .value;
    ready["repo"] = "demo".into();
    ready["about"] = json!({"repo":"demo","issue":12});
    let id = field(&ready, "id").unwrap();
    let mut run = plan::repeat(h, id, &ready);
    run["status"] = "running".into();
    run["taking"] = true.into();
    run["sent_start"] = true.into();
    run["recipe_rev"] = ready["recipe_rev"].clone();
    h.doc_create(&key(id), run.clone()).await.unwrap();
    (run, serde_json::from_value(ready).unwrap())
}

async fn check_ended(p: &Player, h: &dyn Hub, id: &str, root: &Path) {
    let r = get(h, id).await.unwrap().value;
    assert_eq!(r["status"], "not-run");
    assert_eq!(r["not_run_cause"], "ended");
    assert_eq!(r["freed"], true);
    assert_eq!(r["published"], true);
    assert!(root.join("free-succeeded").exists());
    let messages: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0].env.kind, "evt.tester.run");
    assert_eq!(messages[0].body["event"], "ended");
    assert_eq!(messages[0].body["passed"], false);
    assert_eq!(messages[1].env.kind, "evt.tester.not_run");
}

#[tokio::test]
async fn closure_wins_over_saved_pass_on_restart_and_background_retry() {
    let examples = Examples::new();
    for restart in [true, false] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let w = worker(root.path());
        let (run, summary) = running(&p, h.as_ref()).await;
        let id = field(&run, "id").unwrap();
        let dir = w.lane.take(&run).unwrap();
        crate::store::write_final(&dir, &summary).unwrap();
        let t = task(&run).unwrap();
        if !restart {
            p.hub.cut(&key(id), 0);
            p.hub.cut(&key(id), 0);
            w.finish_job(h.clone(), id, Ok(summary)).await;
            assert_eq!(
                get(h.as_ref(), id).await.unwrap().value["status"],
                "running"
            );
        }
        h.doc_create(&closed(&t), t).await.unwrap();
        if restart {
            drop(w);
            worker(root.path()).start(h.clone()).await.unwrap();
        } else {
            let writes = h.doc_watch(&key(id)).await.unwrap();
            p.clock.advance(chrono::Duration::seconds(1));
            writes
                .filter(|r| std::future::ready(r.as_ref().unwrap().value["published"] == true))
                .next()
                .await
                .unwrap()
                .unwrap();
        }
        check_ended(&p, h.as_ref(), id, root.path()).await;
        assert_eq!(get(h.as_ref(), id).await.unwrap().value["reason"], "ended");
    }
}

#[tokio::test]
async fn restart_releases_claim_when_owner_died_publishing_index() {
    let examples = Examples::new();
    for legacy in [false, true] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let (run, _) = running(&p, h.as_ref()).await;
        let id = field(&run, "id").unwrap();
        worker(root.path()).lane.take(&run).unwrap();
        // Recreate the disk state immediately before rename. Older owners
        // instead left an empty destination after create and before write.
        let index = root.path().join("index").join(id);
        std::fs::rename(&index, index.with_extension("tmp")).unwrap();
        if legacy {
            std::fs::write(&index, []).unwrap();
        }
        worker(root.path()).start(h.clone()).await.unwrap();
        check_ended(&p, h.as_ref(), id, root.path()).await;
    }
}
