//! The played peers: what the bridge, the builder and the tester say. None of
//! it is between the lander and the forge.
use futures::StreamExt;
use hgl_ai_kit::{About, Draft, Hub, Reply, hub::nats::NatsHub};
use serde_json::{Value, json};

macro_rules! example {
    ($path:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!("../../../../contracts/", $path)))
            .unwrap()
    };
}

pub fn rules() -> Value {
    example!("rules/doc.rules.v2.examples/ok/review-2026-12-14.json")
}

/// A turn that wrote the change from `main` to the head of `about`.
pub fn turn(about: &About, main: &str) -> Draft {
    let mut body = example!("bridge/evt.bridge.turn.v2.examples/ok/ended.json")["body"].take();
    let task = json!({"repo": about.repo, "issue": about.issue});
    let seat = json!({"kind": "worker", "role": "impl", "repo": about.repo, "issue": about.issue});
    body["seat"] = seat;
    body["task"] = task.clone();
    body["target"] = task;
    body["target"]["kind"] = json!("tree");
    body["trigger"] = json!([]);
    body["family"] = json!("gpt");
    body["model"] = json!("gpt-6.2-sol");
    body["runtime"] = json!("codex");
    body["start_head"] = json!(main);
    body["end_head"] = json!(about.head);
    let about = About {
        repo: about.repo.clone(),
        issue: about.issue,
        ..Default::default()
    };
    Draft::new("evt.bridge.turn", body).v(2).about(about)
}

/// A clean review of the change by another family.
pub fn review(about: &About, main: &str) -> Draft {
    let seat =
        json!({"kind": "worker", "role": "review", "repo": about.repo, "issue": about.issue});
    let body = json!({
        "repo": about.repo, "pr": about.pr, "head": about.head, "main": main,
        "reviewer": seat, "family": "gemini", "model": "gemini-4-neon",
        "verdict": "clean", "evidence": "reviewed merge",
        "receipt_checkout": {"base": "main", "request": 20, "main": main},
    });
    let mut review = Draft::new("evt.roles.receipt", body)
        .v(2)
        .about(about.clone());
    review.seat_parts = Some(serde_json::from_value(seat).unwrap());
    review.role = Some("reviewer".into());
    review.account = Some("review-a".into());
    review.model = Some("gemini-4-neon".into());
    review
}

pub fn ready(about: &About, branch: &str) -> Draft {
    let seat = json!({"kind": "worker", "role": "impl", "repo": about.repo, "issue": about.issue});
    let about = About {
        pr: None,
        ..about.clone()
    };
    let body = json!({"branch": branch, "text": "Ready"});
    let mut ready = Draft::new("evt.roles.ready", body).about(about);
    ready.seat_parts = Some(serde_json::from_value(seat).unwrap());
    ready.role = Some("implementor".into());
    ready
}

/// The forge's read of the open pull request, which the lander needs. The adaptor
/// does not publish it yet (hgl-ai#3378): drop this once it does.
pub fn read(about: &About) -> Draft {
    let body = json!({
        "kind": "pull-request-read", "draft": false, "bot": "none",
        "unresolved": 0, "checks": "none",
    });
    Draft::new("evt.forge.pr", body).about(about.clone())
}

/// Answer each gate request with a build and a test run that pass. `tree`: of
/// the merge that is gated.
pub async fn gate(builder: NatsHub, tester: NatsHub, tree: String, recipe: u64) {
    let mut requests = builder.requests("builder").await.unwrap();
    while let Some(delivery) = requests.next().await {
        let delivery = delivery.unwrap();
        let m = delivery.message.clone().unwrap();
        let id = m.body["id"].as_str().unwrap().to_owned();
        let mut reply = Reply::accepted();
        reply.value = Some(json!({"id": id}));
        let key = format!("doc.builder.build.{id}");
        let known = builder.doc_get(&key).await.unwrap().is_some();
        builder.answer(&m, reply.body(&m.env.id)).await.unwrap();
        delivery.ack().await.unwrap();
        if known {
            continue;
        }
        let about = m.env.about.clone().unwrap();
        let mut built =
            example!("builder/evt.builder.built.v2.examples/ok/gate.json")["body"].take();
        for k in ["id", "repo", "head", "unit"] {
            built[k] = m.body[k].clone();
        }
        built["base_sha"] = m.body["base"].clone();
        built["tree"] = json!(tree);
        let mut build = built.clone();
        build["asked"] = json!({"request": m.to_json()});
        builder.doc_create(&key, build).await.unwrap();
        let event = Draft::new("evt.builder.built", built.clone()).v(2);
        let event = event.id(format!("built-{id}")).about(about.clone());
        builder.publish(event).await.unwrap();

        let mut run = example!("tester/doc.tester.run.v2.examples/ok/gate.json");
        let last = 0xffffff ^ u32::from_str_radix(&id[16..], 16).unwrap();
        let run_id = format!("{}-{last:06x}", &id[..15]);
        run["id"] = json!(run_id);
        run["build"] = json!(id);
        run["asked"]["event"]["build"] = json!(id);
        run["asked"]["event"]["id"] = json!(format!("built-{id}"));
        run["asked"]["event"]["unit"] = built["unit"].clone();
        for k in ["repo", "head", "unit", "base_sha", "tree"] {
            run[k] = built[k].clone();
        }
        run["recipe_rev"] = json!(recipe);
        let mut verdict = run.clone();
        verdict.as_object_mut().unwrap().remove("asked");
        verdict["word"] = run["status"].clone();
        let key = format!("doc.tester.run.{run_id}");
        tester.doc_create(&key, run).await.unwrap();
        let event = Draft::new("evt.tester.verdict", verdict);
        let event = event.id(format!("verdict-{run_id}")).about(about);
        tester.publish(event).await.unwrap();
    }
}
