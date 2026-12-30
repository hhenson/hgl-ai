use super::*;
use crate::receiver::train::{
    plan::tests::{KEPT_BUILD, KEPT_TESTS, kept, kept_rev},
    scope::RepositoryGate,
};

macro_rules! kept_fixture {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../../../../../contracts/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

fn example(repository: bool) -> Example {
    let mut e = Example::gate();
    let (mut build, mut run, built, verdict) = if repository {
        (
            kept_fixture!("builder/doc.builder.build.v4.examples/ok/kept-repository"),
            kept_fixture!("tester/doc.tester.run.v2.examples/ok/kept-repository"),
            kept_fixture!("builder/evt.builder.built.v3.examples/ok/kept-repository"),
            kept_fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-repository"),
        )
    } else {
        (
            kept_fixture!("builder/doc.builder.build.v4.examples/ok/gate-accepted"),
            kept_fixture!("tester/doc.tester.run.v2.examples/ok/kept-gate"),
            kept_fixture!("builder/evt.builder.built.v3.examples/ok/compiled-kept"),
            kept_fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-gate"),
        )
    };
    e.train.tip = build["head"].as_str().unwrap().into();
    e.train.tree = build["tree"].as_str().unwrap().into();
    e.train.base = build["base_sha"].as_str().unwrap().into();
    e.train.members[0].pr = built["env"]["about"]["pr"].as_u64().unwrap();
    e.pass.unit = build["unit"].as_str().unwrap().into();
    *e.at(101) = built;
    *e.at(102) = verdict;
    let rev = json!(kept_rev(repository));
    build["gate"]["request"]["body"]["test_rev"] = rev.clone();
    run["recipe_rev"] = rev.clone();
    e.at(102)["body"]["recipe_rev"] = rev;
    e.train.evidence.hub.clear();
    e.save(11, Build, build);
    e.save(12, Run, run);
    e
}

async fn check(e: &Example) -> Result<()> {
    let repository = e.pass.unit == "repository";
    let plans = kept(repository);
    verify_all(
        e,
        if repository { "demo-whole" } else { "demo" },
        &e.train,
        std::slice::from_ref(&e.pass),
        gate_parallelism(),
        &plans,
    )
    .await
}

#[tokio::test(start_paused = true)]
async fn only_the_admitted_run_at_the_bound_revision_proves_a_kept_gate() {
    let mut e = example(false);
    check(&e).await.unwrap();
    for (seq, path, value) in [
        (101, "/env/v", json!(2)),
        (101, "/body/compile_only/keep/stack", json!("stack-43")),
        (11, "/asked/request/env/v", json!(2)),
        (
            11,
            "/asked/request/body/compile_only/keep/stack",
            json!("stack-43"),
        ),
        (11, "/gate/event", json!("different")),
        (11, "/gate/run", json!("20261220-070200-cd0006")),
        (11, "/gate/request/env/host", json!("other")),
        (11, "/gate/request/env/about/pr", json!(12)),
        (
            11,
            "/gate/request/body/build",
            json!("20261220-070100-ab0006"),
        ),
        (11, "/gate/request/body/tree", json!("a".repeat(40))),
        (11, "/gate/request/body/base_sha", json!("a".repeat(40))),
        (11, "/gate/request/body/stack", json!("stack-43")),
        (11, "/gate/request/body/arch", json!("aarch64")),
        (11, "/gate/request/body/unit", json!("other")),
        (11, "/gate/request/body/recipe_rev", json!(42)),
        (11, "/gate/request/body/test_rev", json!(1)),
        (11, "/gate/request/body/plan", json!([])),
        (11, "/gate/request/body/plan/0/name", json!("other")),
    ] {
        let old = e.at(seq).clone();
        *e.at(seq).pointer_mut(path).unwrap() = value;
        assert!(check(&e).await.is_err(), "accepted {seq}{path}");
        *e.at(seq) = old;
    }
    e.at(12)["replaced"] = json!({"by":"20261220-070200-cd0006"});
    assert!(check(&e).await.is_err());
    e.at(12).as_object_mut().unwrap().remove("replaced");
    e.at(11).as_object_mut().unwrap().remove("gate");
    assert!(check(&e).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn repository_keeps_recipe_order_exact_skips_and_all_results() {
    let mut e = example(true);
    check(&e).await.unwrap();
    e.at(12).as_object_mut().unwrap().remove("test_plan");
    assert!(check(&e).await.is_err());
    let mut e = example(true);
    e.at(12)["test_plan"][1]["trigger_skip"] = json!("main-only");
    assert!(check(&e).await.is_err());
    let mut e = example(true);
    e.at(11)["gate"]["request"]["body"]["plan"]
        .as_array_mut()
        .unwrap()
        .reverse();
    e.at(12)["test_plan"].as_array_mut().unwrap().reverse();
    assert!(check(&e).await.is_err());
    for repository in [true, false] {
        for (doc, event) in [(11, 101), (12, 102)] {
            let mut e = example(repository);
            e.at(doc)["steps"].as_array_mut().unwrap().remove(0);
            e.at(event)["body"]["steps"]
                .as_array_mut()
                .unwrap()
                .remove(0);
            assert!(check(&e).await.is_err());
        }
    }
}

async fn cited(e: &Example) -> Result<()> {
    let mut root = Root::repository(KEPT_TESTS, false)?;
    root.observe(&Default::default())?;
    let gate = RepositoryGate {
        platforms: ["linux-x86_64".to_string()].into(),
        recipes_changed: false,
        root,
    };
    let proof = Proof::new(
        e,
        "demo-whole",
        Target::train(&e.train)?,
        None,
        None,
        Contracts::built().unwrap(),
    );
    let places = [101, 102].map(|seq| {
        let (_, subject, event) = &e.data[&seq];
        (
            (
                subject.clone(),
                event["body"]["id"].as_str().unwrap().to_owned(),
            ),
            seq,
        )
    });
    proof
        .repository_cited(&gate, Some(places.into()), || {
            gate.root.full_repository("demo-whole", KEPT_BUILD, false)
        })
        .await
}

#[tokio::test(start_paused = true)]
async fn cited_repository_reconstructs_the_plan_even_when_all_records_agree() {
    let mut e = example(true);
    cited(&e).await.unwrap();
    e.at(11)["gate"]["request"]["body"]["plan"]
        .as_array_mut()
        .unwrap()
        .pop();
    e.at(12)["test_plan"].as_array_mut().unwrap().pop();
    e.at(12)["steps"].as_array_mut().unwrap().pop();
    e.at(102)["body"]["steps"].as_array_mut().unwrap().pop();
    assert!(cited(&e).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_reused_pack_needs_its_producer_but_only_the_cited_build_needs_admission() {
    let mut e = example(false);
    e.at(11)["fingerprint"] = json!("build-inputs");
    e.at(11)["work_key"] = json!("batch-work");
    let mut producer = e.at(11).clone();
    producer.as_object_mut().unwrap().remove("gate");
    producer["id"] = json!("20261218-164100-ab0006");
    producer["asked"]["request"]["env"]["id"] = json!("original-compile");
    producer["asked"]["request"]["body"]["id"] = producer["id"].clone();
    let reuse = json!({"from":producer["id"],"host":producer["host"],"how":"pass"});
    e.at(11)["reused"] = reuse.clone();
    e.at(101)["body"]["reused"] = reuse;
    assert!(check(&e).await.is_err());
    e.save(21, Build, producer);
    check(&e).await.unwrap();
    e.at(21)["tree"] = json!("a".repeat(40));
    assert!(check(&e).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_later_release_preserves_admission_but_an_earlier_revision_cannot_prove_it() {
    let mut e = example(false);
    e.at(11)["reservation_ended"] = json!({"reason":"release","at":"20261218T164600Z"});
    check(&e).await.unwrap();
    let mut earlier = e.at(11).clone();
    earlier.as_object_mut().unwrap().remove("gate");
    earlier.as_object_mut().unwrap().remove("reservation_ended");
    let (stream, subject, _) = e.data[&11].clone();
    e.data.insert(10, (stream, subject, earlier));
    e.train.evidence.hub[0].after = 10;
    assert!(check(&e).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_quick_list_must_cover_runnable_extras_and_leave_trigger_skips_out() {
    for quick in [
        json!([]),
        json!(["lint", "publish"]),
        json!(["lint", "lint"]),
    ] {
        let mut e = example(true);
        e.at(11)["compile_only"]["quick_steps"] = quick.clone();
        e.at(11)["asked"]["request"]["body"]["compile_only"]["quick_steps"] = quick.clone();
        e.at(101)["body"]["compile_only"]["quick_steps"] = quick;
        assert!(check(&e).await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_v3_event_keeps_the_v2_request_and_release_handoff() {
    let mut e = Example::gate();
    e.at(101)["env"]["v"] = json!(3);
    e.verify().await.unwrap();
    e.at(11)["asked"]["request"]["env"]["v"] = json!(3);
    assert_eq!(
        e.verify().await.unwrap_err().to_string(),
        "wrong gate request"
    );
}
