use super::*;
use hgl_ai_kit::testing::player::UnitToml;

const MAIN: &str = "1111111111111111111111111111111111111111";
const TREE: &str = "2222222222222222222222222222222222222222";

/// The event and the builder's record of a Ready with a test plan.
async fn ready(two: &Two, version: u32, merged: bool) -> Message {
    let mut event = two.example("evt.builder.built.v2", "ready-test-plan.json");
    event["env"]["v"] = version.into();
    if merged {
        event["body"]["base_sha"] = MAIN.into();
        event["body"]["tree"] = TREE.into();
    }
    let (env, body) = (&event["env"], &event["body"]);
    let mut build = body.clone();
    let asked = &mut build["asked"];
    *asked = two.example("doc.builder.build.v2", "ready-worker.json")["asked"].take();
    let request = &mut asked["request"];
    request["env"]["id"] = env["about"]["ask"].clone();
    request["env"]["about"] = env["about"].clone();
    request["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("ask");
    request["env"]["seat_parts"] = body["notify_parts"].clone();
    for k in ["id", "repo", "head", "unit"] {
        request["body"][k] = body[k].clone();
    }
    request["body"]["issue"] = env["about"]["issue"].clone();
    let name = format!("{}{}", lane::BUILDS, field(body, "id").unwrap());
    let builder = two.p.connect("builder");
    builder.doc_create(&name, build).await.unwrap();
    message(&event)
}

#[tokio::test(start_paused = true)]
async fn a_passing_ready_states_the_tree_that_its_build_merged() {
    for (version, merged) in [(2, false), (4, false), (4, true)] {
        let mut two = Two::new();
        let (h, t) = two.tester("test-a", linux(), &[]);
        let m = ready(&two, version, merged).await;
        t.check(&m).unwrap();
        t.jobs.handle(h.as_ref(), &m).await.unwrap();
        let id = next_id(&m, field(&m.body, "id").unwrap());
        let run = get(h.as_ref(), &id).await.unwrap().value;
        assert_eq!(run["test_plan"], m.body["test_plan"]);
        t.jobs.build_of(h.as_ref(), &run).await.unwrap();

        let mut done = run.clone();
        done["status"] = "pass".into();
        done["recipe_rev"] = 7.into();
        done["tests"] = json!({"passed":1,"failed":0,"skipped":0});
        done["steps"] = json!([
            {"name":"test","status":"pass"},
            {"name":"docs-links","status":"skipped","selection":"unrelated"},
            {"name":"test-full","status":"skipped","trigger_skip":"trigger-mismatch"}
        ]);
        amend(h.as_ref(), &id, |r| {
            r["status"] = "running".into();
            r["recipe_rev"] = 7.into();
            Ok(true)
        })
        .await
        .unwrap();
        let outcome = Ok(serde_json::from_value::<Summary>(done).unwrap());
        t.jobs.finish(h.as_ref(), &id, &outcome).await.unwrap();
        // The same event again changes nothing.
        t.jobs.handle(h.as_ref(), &m).await.unwrap();
        assert_eq!(records(h.as_ref()).await.unwrap().len(), 1);

        let verdict = h.fetch(&format!("run-{id}-v")).await.unwrap().unwrap();
        assert_eq!(verdict.env.v, if merged { 2 } else { 1 });
        assert_eq!(verdict.body["word"], "pass");
        for k in ["head", "base_sha", "tree"] {
            assert_eq!(verdict.body[k], m.body[k], "{k}");
        }
        assert_eq!(verdict.body["base_sha"].is_string(), merged);
        let manifest = UnitToml::load(&two.e.manifest()).unwrap();
        let errors = two.p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_merged_ready_is_refused_where_the_build_record_has_another_tree() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let mut m = ready(&two, 4, true).await;
    m.body["tree"] = MAIN.into();
    let why = t.jobs.handle(h.as_ref(), &m).await.unwrap_err();
    assert!(why.to_string().contains("another tree"), "{why}");
    assert!(records(h.as_ref()).await.unwrap().is_empty());
}
