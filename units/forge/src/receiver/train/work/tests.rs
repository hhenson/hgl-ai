use super::*;
use crate::receiver::gate_parallelism;
use crate::receiver::train::plan::{
    Root,
    tests::{RELEASE, demo, test_rev},
};
use crate::receiver::train::{Bounds, Member, scope::RepositoryGate};
use serde_json::json;
use std::collections::BTreeMap;

struct Example {
    train: Train,
    pass: Pass,
    data: BTreeMap<u64, (String, String, Value)>,
}

impl Source for Example {
    async fn read(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>> {
        let (s, key, value) = self.data.get(&seq).context("unknown position")?;
        ensure!(s == stream && key == subject, "different subject");
        Ok(serde_json::to_vec(value)?)
    }
}

macro_rules! fixture {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../contracts/",
            $name,
            ".json"
        )))
        .unwrap()
    };
}

impl Example {
    fn gate() -> Self {
        let mut built = fixture!("builder/evt.builder.built.v2.examples/ok/gate");
        let mut run = fixture!("tester/doc.tester.run.v2.examples/ok/gate");
        let mut request = fixture!("builder/req.builder.run.v2.examples/ok/gate");
        let tree = "f".repeat(40);
        built["body"]["tree"] = json!(tree);
        built["body"]["checkout_sha"] = built["body"]["head"].clone();
        run["tree"] = json!(tree);
        run["recipe_rev"] = json!(test_rev());
        built["body"]["steps"].as_array_mut().unwrap().extend([
            json!({"name":"nightly","status":"skipped","trigger_skip":"trigger-mismatch"}),
            json!({"name":"pack","status":"pass"}),
        ]);
        request["env"]["about"] = built["env"]["about"].clone();
        for key in ["id", "repo", "unit", "head"] {
            request["body"][key] = built["body"][key].clone();
        }
        request["body"]["issue"] = json!(11);
        request["body"]["base"] = built["body"]["base_sha"].clone();
        built["env"]["about"]["ask"] = request["env"]["id"].clone();
        built["env"]["sender"] = json!("builder.build-a");
        let mut verdict = built.clone();
        verdict["env"]["id"] = json!("test-gate");
        verdict["env"]["sender"] = json!("tester.test-a");
        verdict["env"]["kind"] = json!("evt.tester.verdict");
        verdict["env"]["v"] = json!(1);
        verdict["body"] = run.clone();
        verdict["body"].as_object_mut().unwrap().remove("asked");
        verdict["body"]["word"] = json!("pass");
        let mut build = built["body"].clone();
        build["asked"] = json!({"request":request});
        build["work_key"] = json!("batch-work");
        build["fingerprint"] = json!("build-inputs");
        run["fingerprint"] = json!("test-inputs");
        let tip = build["head"].as_str().unwrap().to_owned();
        let mut example = Self {
            train: Train {
                base: build["base_sha"].as_str().unwrap().to_owned(),
                tip: tip.clone(),
                tree,
                members: vec![Member {
                    issue: None,
                    pr: 11,
                    merge: tip,
                    visit: String::new(),
                    head: String::new(),
                    facts: String::new(),
                    issues: vec![7],
                }],
                evidence: Bounds {
                    settings: String::new(),
                    hub: vec![],
                },
            },
            pass: Pass {
                unit: "demo".into(),
                platform: "linux-x86_64".into(),
                build: 101,
                verdict: 102,
            },
            data: BTreeMap::from([
                (101, ("EVT".into(), "evt.builder.built".into(), built)),
                (102, ("EVT".into(), "evt.tester.verdict".into(), verdict)),
            ]),
        };
        example.save(11, Build, build);
        example.save(12, Run, run);
        example
    }

    fn save(&mut self, seq: u64, kind: Kind, value: Value) {
        let (stream, prefix) = match kind {
            Build => ("KV_doc_builder", "$KV.doc_builder.build."),
            Run => ("KV_doc_tester", "$KV.doc_tester.run."),
        };
        let subject = format!("{prefix}{}", value["id"].as_str().unwrap());
        self.train.evidence.hub.push(hub::Bound {
            stream: stream.into(),
            subject: subject.clone(),
            after: seq,
            created: "2026-12-21T04:15:30Z".parse().unwrap(),
        });
        self.data.insert(seq, (stream.into(), subject, value));
    }

    fn at(&mut self, seq: u64) -> &mut Value {
        &mut self.data.get_mut(&seq).unwrap().2
    }

    fn reused() -> Self {
        let mut example = Self::gate();
        let producer = "20261219-120000-a10001";
        for (kind, seq, evt, from) in [
            (Build, 11, 101, producer),
            (Run, 12, 102, "20261219-130000-c00002"),
        ] {
            let mut maker = example.at(seq).clone();
            maker["id"] = json!(from);
            if kind == Build {
                maker["asked"]["request"]["env"]["id"] = json!("original-request");
                maker["asked"]["request"]["body"]["id"] = json!(from);
            } else {
                maker["build"] = json!(producer);
                maker["asked"]["event"]["build"] = json!(producer);
                maker["asked"]["event"]["id"] = json!("original");
            }
            let reuse = json!({"from":from, "host":maker["host"], "how":"pass"});
            example.at(seq)["reused"] = reuse.clone();
            example.at(evt)["body"]["reused"] = reuse;
            example.save(seq + 10, kind, maker);
        }
        example
    }

    async fn verify(&self) -> Result<()> {
        verify_all(
            self,
            "demo",
            &self.train,
            std::slice::from_ref(&self.pass),
            gate_parallelism(),
            &demo(),
        )
        .await
    }

    async fn reject(&mut self, changes: &[(u64, &str, Value)]) {
        for (seq, path, value) in changes {
            let old = self.at(*seq).clone();
            *self.at(*seq).pointer_mut(path).unwrap() = value.clone();
            assert!(self.verify().await.is_err(), "accepted {seq}{path}");
            *self.at(*seq) = old;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn require_both_original_events_for_the_last_pr_and_exact_tree() {
    let mut e = Example::gate();
    e.verify().await.unwrap();
    e.reject(&[
        (101, "/env/sender", json!("builder.other")),
        (102, "/env/sender", json!("builder")),
        (101, "/env/about/pr", json!(10)),
        (102, "/env/about/head", json!("c".repeat(40))),
        (101, "/env/about/repo", json!("other")),
        (102, "/env/about/ask", json!("other")),
        (101, "/body/head", json!("b".repeat(40))),
        (101, "/body/base_sha", json!("b".repeat(40))),
        (102, "/body/tree", json!("e".repeat(40))),
        (101, "/body/unit", json!("other")),
        (102, "/body/arch", json!("aarch64")),
        (101, "/body/purpose", json!("ready")),
        (102, "/body/word", json!("fail")),
        (102, "/body/tests/failed", json!(1)),
        (101, "/body/steps/0/name", json!("other")),
        (102, "/body/recipe_rev", json!(99)),
    ])
    .await;
    e.pass.build = 103;
    assert!(e.verify().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn the_two_bound_records_must_agree_with_the_request_and_trigger() {
    let mut e = Example::gate();
    e.verify().await.unwrap();
    e.reject(&[
        (11, "/asked/request/env/sender", json!("operator")),
        (11, "/asked/request/body/requester", json!("operator")),
        (11, "/asked/request/body/issue", json!(12)),
        (11, "/asked/request/body/base", json!("b".repeat(40))),
        (12, "/asked/event/id", json!("other")),
        (12, "/asked/event/build", json!("20261219-120000-a10001")),
        (12, "/asked/event/worktree_trigger", json!("nightly")),
        (12, "/steps/0/status", json!("fail")),
        (11, "/id", json!("20261219-120000-a10001")),
    ])
    .await;
    e.train.evidence.hub[0].after += 1;
    assert!(e.verify().await.is_err());
    e.train.evidence.hub[0].after -= 1;
    e.train.evidence.hub[1].subject = "$KV.doc_tester.run.>".into();
    assert!(e.verify().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_restatement_needs_the_producing_build_and_the_run_on_that_artifact() {
    let mut e = Example::reused();
    e.verify().await.unwrap();
    e.reject(&[
        (21, "/work_key", json!("other")),
        (21, "/purpose", json!("ready")),
        (21, "/head", json!("b".repeat(40))),
        (21, "/steps/0/name", json!("other")),
        (22, "/fingerprint", json!("different")),
        (22, "/asked/event/id", json!("built-gate")),
        (22, "/recipe_rev", json!(999)),
        (22, "/tests/passed", json!(2)),
    ])
    .await;
    e.at(21)["replaced"] = json!({"by":"20261221-120000-ff1111"});
    assert!(e.verify().await.is_err());
    e.at(21).as_object_mut().unwrap().remove("replaced");
    let mut other = e.at(21).clone();
    let id = json!("20261219-120000-ab9999");
    other["id"] = id.clone();
    other["asked"]["request"]["env"]["id"] = json!("another-request");
    other["asked"]["request"]["body"]["id"] = id.clone();
    e.save(31, Build, other);
    e.at(22)["build"] = id.clone();
    e.at(22)["asked"]["event"]["build"] = id;
    assert!(
        e.verify()
            .await
            .unwrap_err()
            .to_string()
            .contains("different artifact")
    );
    let mut e = Example::reused();
    e.train.evidence.hub.pop();
    assert!(e.verify().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn both_platforms_must_prove_the_last_pr_even_if_the_first_passes() {
    let mut e = Example::gate();
    e.train.members.insert(
        0,
        Member {
            issue: None,
            pr: 9,
            head: "a".repeat(40),
            merge: "b".repeat(40),
            visit: String::new(),
            facts: String::new(),
            issues: vec![5],
        },
    );
    let mut mac = Example::gate();
    let build = json!("20261220-070101-ab0006");
    let run = json!("20261220-070202-cd0006");
    for seq in [101, 102, 11, 12] {
        let row = if seq > 100 {
            &mut mac.at(seq)["body"]
        } else {
            mac.at(seq)
        };
        row["platform"] = json!("macos");
        row["arch"] = json!("aarch64");
        if seq == 101 || seq == 11 {
            row["id"] = build.clone();
        } else {
            row["id"] = run.clone();
            row["build"] = build.clone();
        }
    }
    let env = &mut mac.at(11)["asked"]["request"];
    env["body"]["platform"] = json!("macos");
    env["body"]["arch"] = json!("aarch64");
    env["body"]["id"] = build.clone();
    env["env"]["id"] = json!("ask-mac");
    mac.at(12)["asked"]["event"]["build"] = build;
    mac.at(12)["asked"]["event"]["id"] = json!("built-mac");
    for (seq, event) in [(101, "built-mac"), (102, "tested-mac")] {
        let (stream, subject, mut data) = mac.data.remove(&seq).unwrap();
        data["env"]["id"] = json!(event);
        data["env"]["about"]["ask"] = json!("ask-mac");
        e.data.insert(seq + 2, (stream, subject, data));
    }
    e.save(13, Build, mac.at(11).take());
    e.save(14, Run, mac.at(12).take());
    let gate = [
        Pass {
            unit: "demo".into(),
            platform: "linux-x86_64".into(),
            build: 101,
            verdict: 102,
        },
        Pass {
            unit: "demo".into(),
            platform: "macos-arm64".into(),
            build: 103,
            verdict: 104,
        },
    ];
    verify_all(&e, "demo", &e.train, &gate, gate_parallelism(), &demo())
        .await
        .unwrap();
    for rev in [42, 41] {
        e.at(103)["body"]["recipe_rev"] = json!(rev);
        e.at(13)["recipe_rev"] = json!(rev);
        assert_eq!(
            verify_all(&e, "demo", &e.train, &gate, gate_parallelism(), &demo())
                .await
                .is_ok(),
            rev == 41
        );
    }
    for issue in [5, 7] {
        for seq in [103, 104] {
            e.at(seq)["env"]["about"]["issue"] = json!(issue);
        }
        e.at(13)["asked"]["request"]["env"]["about"]["issue"] = json!(issue);
        assert_eq!(
            verify_all(&e, "demo", &e.train, &gate, gate_parallelism(), &demo())
                .await
                .is_ok(),
            issue == 7
        );
    }
    e.at(104)["env"]["about"]["pr"] = json!(9);
    assert!(
        verify_all(&e, "demo", &e.train, &gate, gate_parallelism(), &demo())
            .await
            .is_err()
    );
    e.data.remove(&104);
    assert!(
        verify_all(&e, "demo", &e.train, &gate, gate_parallelism(), &demo())
            .await
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn matching_but_wrong_checkout_is_not_the_gated_tip() {
    let mut e = Example::gate();
    e.verify().await.unwrap();
    e.at(101)["body"]["checkout_sha"] = json!("a".repeat(40));
    e.at(11)["checkout_sha"] = json!("a".repeat(40));
    assert!(e.verify().await.is_err());
}

#[tokio::test(start_paused = true)]
async fn no_unit_test_skip_or_unexplained_build_skip_counts_even_if_repeated() {
    let mut valid = Example::gate();
    valid.verify().await.unwrap();
    for reason in [Some("main-only"), None] {
        for (seq, prefix) in [(101, "/body"), (11, "")] {
            let step = valid
                .at(seq)
                .pointer_mut(&format!("{prefix}/steps/1"))
                .unwrap();
            if let Some(reason) = reason {
                step["trigger_skip"] = json!(reason);
            } else {
                step.as_object_mut().unwrap().remove("trigger_skip");
            }
        }
        assert!(valid.verify().await.is_err());
    }
    for (event, record) in [(101, 11), (102, 12)] {
        let mut e = Example::gate();
        let index = e.at(record)["steps"].as_array().unwrap().len();
        let skipped = json!({"name":"omitted","status":"skipped"});
        e.at(event)["body"]["steps"]
            .as_array_mut()
            .unwrap()
            .push(skipped.clone());
        e.at(record)["steps"].as_array_mut().unwrap().push(skipped);
        assert!(
            e.verify()
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete gate steps")
        );
        e.at(event)["body"]["steps"][index]["trigger_skip"] = json!("trigger-mismatch");
        e.at(record)["steps"][index]["trigger_skip"] = json!("trigger-mismatch");
        // A trigger can account for a skipped build, but the plan must still name the step.
        let kind = if record == 11 { Build } else { Run };
        assert_eq!(
            step(kind, false, &e.at(record)["steps"][index]),
            record == 11
        );
        assert!(e.verify().await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn an_explicit_host_binds_the_build_and_its_producer() {
    let mut e = Example::reused();
    for seq in [11, 21] {
        e.at(seq)["asked"]["request"]["body"]["host"] = json!("build-b");
        assert!(
            e.verify()
                .await
                .unwrap_err()
                .to_string()
                .contains("wrong gate request")
        );
        e.at(seq)["asked"]["request"]["body"]["host"] = json!("build-a");
        e.verify().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn the_pr_is_the_default_task_and_the_kit_checks_integer_fields() {
    let mut e = Example::gate();
    for seq in [101, 102] {
        e.at(seq)["env"]["about"]
            .as_object_mut()
            .unwrap()
            .remove("issue");
    }
    e.at(11)["asked"]["request"]["env"]["about"]
        .as_object_mut()
        .unwrap()
        .remove("issue");
    for value in [1.0, 1.5] {
        e.at(101)["body"]["steps"][0]["wall_ms"] = json!(value);
        e.at(11)["steps"][0]["wall_ms"] = json!(value);
        assert_eq!(e.verify().await.is_ok(), value == 1.0);
    }
}

#[tokio::test(start_paused = true)]
async fn agreeing_events_and_documents_cannot_drop_an_actual_step_or_change_the_test_recipe() {
    let mut e = Example::gate();
    e.verify().await.unwrap();
    for (event, doc) in [(101, 11), (102, 12)] {
        let mut e = Example::gate();
        e.at(event)["body"]["steps"][0]["name"] = json!("something-else");
        e.at(doc)["steps"][0]["name"] = json!("something-else");
        assert!(
            e.verify()
                .await
                .unwrap_err()
                .to_string()
                .contains("unexpected step")
        );
    }
    e.at(102)["body"]["recipe_rev"] = json!(1999);
    e.at(12)["recipe_rev"] = json!(1999);
    assert!(
        e.verify()
            .await
            .unwrap_err()
            .to_string()
            .contains("wrong release test recipe")
    );
}

#[tokio::test(start_paused = true)]
async fn consistent_work_still_has_to_name_the_scoped_routing_task() {
    let mut e = Example::gate();
    e.train.members[0].issue = Some(7);
    e.verify().await.unwrap();
    e.train.members[0].issue = Some(8);
    assert!(e.verify().await.is_err());
}

impl Example {
    async fn repository(&self, platforms: &[&str]) -> Result<()> {
        self.repository_for(platforms, true).await
    }

    async fn repository_for(&self, platforms: &[&str], train: bool) -> Result<()> {
        self.repository_gate(platforms, train, false).await
    }

    async fn repository_gate(
        &self,
        platforms: &[&str],
        train: bool,
        recipes_changed: bool,
    ) -> Result<()> {
        let root = Root::repository(
            "repo='demo'\nunit='repository'\n[[step]]\nname='unit'\nrun='true'",
            false,
        )?;
        self.with_root(platforms, train, recipes_changed, root)
            .await
    }

    async fn release_single(&self, path: &str) -> Result<()> {
        let mut root = Root::repository(RELEASE, false)?;
        root.observe(&std::collections::BTreeSet::from([path.into()]))?;
        self.with_root(LINUX, false, false, root).await
    }

    async fn with_root(
        &self,
        platforms: &[&str],
        train: bool,
        recipes_changed: bool,
        root: Root,
    ) -> Result<()> {
        let gate = RepositoryGate {
            platforms: platforms.iter().map(|p| p.to_string()).collect(),
            recipes_changed,
            one_run: false,
            root,
        };
        self.prove(train, &gate).await
    }

    /// The proof of a v9 mark.
    async fn group_of_one(&self) -> Result<()> {
        let gate = RepositoryGate {
            platforms: LINUX.iter().map(|p| p.to_string()).collect(),
            recipes_changed: false,
            one_run: true,
            root: Root::repository(
                "repo='demo'\nunit='repository'\n[[step]]\nname='unit'\nrun='true'",
                false,
            )?,
        };
        self.prove(true, &gate).await
    }

    async fn prove(&self, train: bool, gate: &RepositoryGate) -> Result<()> {
        let mut target = Target::train(&self.train)?;
        target.train = train;
        let proof = Proof::new(
            self,
            "demo",
            target,
            None,
            Some(7),
            Contracts::built().unwrap(),
        );
        proof.repository(gate).await
    }
}

fn whole() -> Example {
    let mut e = Example::reused();
    for seq in [11, 12, 21, 22] {
        let row = e.at(seq);
        row["unit"] = json!("repository");
        if row["asked"].get("request").is_some() {
            row["compared"] = row["base_sha"].clone();
            row["asked"]["request"]["body"]["unit"] = json!("repository");
        } else {
            row["asked"]["event"]["unit"] = json!("repository");
        }
    }
    e
}

#[tokio::test(start_paused = true)]
async fn repository_proof_requires_every_platform_and_the_exact_producers() {
    let mut e = whole();
    let linux = &["linux-x86_64"];
    e.repository(linux).await.unwrap();
    assert!(
        e.repository(&["linux-x86_64", "macos-arm64"])
            .await
            .is_err()
    );
    for index in 0..e.train.evidence.hub.len() {
        let bound = e.train.evidence.hub.remove(index);
        // A producer alone can be valid proof. The statement's own build
        // must still be accounted for whenever the statement is present.
        assert!(e.repository(linux).await.is_err());
        e.train.evidence.hub.insert(index, bound);
    }
    e.train.evidence.hub[0].after = 99;
    assert!(e.repository(linux).await.is_err());
}

const LINUX: &[&str] = &["linux-x86_64"];

/// The gate of a group of one ran on its staged merge. The same tree at the head
/// of the PR is other work, and nothing may be left over.
#[tokio::test(start_paused = true)]
async fn a_group_of_one_is_proved_on_its_tip_alone() {
    let mut e = whole();
    assert_eq!(e.train.members.len(), 1);
    e.group_of_one().await.unwrap();
    let tip = e.train.tip.clone();
    for (seqs, head) in [([11, 21], false), ([11, 21], true), ([12, 22], true)] {
        let mut e = whole();
        for seq in seqs {
            let row = e.at(seq);
            row["checkout_sha"] = json!("b".repeat(40));
            if head {
                row["head"] = json!("b".repeat(40));
            }
            if let Some(request) = row["asked"].get_mut("request").filter(|_| head) {
                request["env"]["about"]["head"] = json!("b".repeat(40));
                request["body"]["head"] = json!("b".repeat(40));
            }
        }
        let err = e.group_of_one().await.unwrap_err().to_string();
        assert_eq!(err, "incomplete or different gate work", "{seqs:?} {head}");
    }
    // The whole gate on the head of the PR, each record true to the others.
    for seq in [11, 12, 21, 22] {
        let text = e.at(seq).to_string().replace(&tip, &"b".repeat(40));
        *e.at(seq) = serde_json::from_str(&text).unwrap();
    }
    assert!(e.group_of_one().await.is_err());
    e.train.tip = "b".repeat(40);
    e.group_of_one().await.unwrap();

    let mut extra = e.at(11).clone();
    extra["id"] = json!("20261219-120000-ab9999");
    e.save(31, Build, extra);
    let err = e.group_of_one().await.unwrap_err().to_string();
    assert_eq!(err, "incomplete repository work");
}

/// A second whole run on the same build is extra work, whether it ran itself or
/// restates the same producer. A v7 mark may still bind it.
#[tokio::test(start_paused = true)]
async fn a_group_of_one_binds_one_run_for_each_platform() {
    for reused in [false, true] {
        let mut e = whole();
        e.group_of_one().await.unwrap();
        let mut second = e.at(12).clone();
        second["id"] = json!("20261219-130000-c09999");
        if !reused {
            second.as_object_mut().unwrap().remove("reused");
        }
        e.save(32, Run, second);
        e.repository(LINUX).await.unwrap();
        let err = e.group_of_one().await.unwrap_err().to_string();
        assert_eq!(err, "more than one release run for a platform", "{reused}");
    }
}

#[tokio::test(start_paused = true)]
async fn repository_comparisons_cover_the_statement_and_the_maker() {
    for seq in [11, 21] {
        let mut e = whole();
        e.at(seq).as_object_mut().unwrap().remove("compared");
        assert!(e.repository(LINUX).await.is_err());
        e.repository_for(LINUX, false).await.unwrap();
        e.at(seq)["compared"] = json!("b".repeat(40));
        assert!(e.repository(LINUX).await.is_err());
        for build in [11, 21] {
            e.at(build)["steps"]
                .as_array_mut()
                .unwrap()
                .push(json!({"name":"docs","status":"skipped","selection":"unrelated"}));
        }
        assert!(e.repository_for(LINUX, false).await.is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn every_planned_test_has_one_matching_result_even_under_reuse() {
    let mut e = whole();
    let plan = json!([{"name":"unit"},{"name":"docs","selection":"unrelated"},
        {"name":"nightly","trigger_skip":"trigger-mismatch"}]);
    for seq in [11, 21] {
        e.at(seq)["test_plan"] = plan.clone();
    }
    for seq in [12, 22] {
        let run = e.at(seq);
        run["full"] = json!(false);
        run["steps"] = json!([
            {"name":"docs","selection":"unrelated","status":"skipped"},
            {"name":"unit","status":"pass"},
            {"name":"nightly","trigger_skip":"trigger-mismatch","status":"skipped"}]);
    }
    e.at(12)["test_plan"] = plan.clone();
    e.repository(LINUX).await.unwrap();
    e.repository_for(LINUX, false).await.unwrap();
    assert!(e.repository_gate(LINUX, false, true).await.is_err());
    e.at(21)["compared"] = json!("a".repeat(40));
    assert!(e.repository_for(LINUX, false).await.is_err());
    let base = json!(e.train.base);
    e.at(21)["compared"] = base;
    e.at(22)["test_plan"] = json!([{"name":"unit"}]);
    assert!(e.repository(LINUX).await.is_err());
    e.at(22)["test_plan"] = plan;
    for seq in [12, 22] {
        e.at(seq)["full"] = json!(true);
    }
    assert!(e.repository(LINUX).await.is_err());
    for seq in [12, 22] {
        e.at(seq)["full"] = json!(false);
        e.at(seq)["steps"][2]["trigger_skip"] = json!("main-only");
    }
    assert!(e.repository(LINUX).await.is_err());
    for seq in [11, 12, 21, 22] {
        e.at(seq)["test_plan"] = json!([{"name":"unit"},{"name":"required"}]);
    }
    for seq in [12, 22] {
        e.at(seq)["full"] = json!(true);
        e.at(seq)["steps"] = json!([{"name":"unit","status":"pass"}]);
        e.at(seq)["total_steps"] = json!(1);
    }
    assert!(e.repository(LINUX).await.is_err());
}

#[test]
fn ready_request_binds_the_task_recipient_and_build_scope() {
    use super::repository::ready_request;

    let worker = fixture!("builder/doc.builder.build.v2.examples/ok/ready-worker");
    ready_request(&worker).unwrap();
    let mut other = worker.clone();
    other["asked"]["request"]["env"]["about"]["issue"] = json!(8);
    assert!(ready_request(&other).is_err());
    other["asked"]["request"]["body"]["issue"] = json!(8);
    assert!(ready_request(&other).is_err());

    for key in [
        "repo", "unit", "purpose", "head", "platform", "arch", "host",
    ] {
        let mut other = worker.clone();
        other["asked"]["request"]["body"][key] = json!("other");
        assert!(ready_request(&other).is_err(), "{key}");
    }

    let mut pin = worker.clone();
    let env = pin["asked"]["request"]["env"].as_object_mut().unwrap();
    env.remove("account");
    env.remove("model");
    assert!(ready_request(&pin).is_err());
    pin["asked"]["request"]["env"]["role"] = json!("pin-updater");
    pin["asked"]["request"]["env"]["seat_parts"]["role"] = json!("pin");
    pin["notify_parts"]["role"] = json!("pin");
    ready_request(&pin).unwrap();

    let mut control = worker;
    control["notify"] = json!("designer");
    assert!(ready_request(&control).is_err());
    let env = &mut control["asked"]["request"]["env"];
    env.as_object_mut().unwrap().remove("seat_parts");
    env["seat"] = json!("designer");
    env["role"] = json!("designer");
    assert!(ready_request(&control).is_err());
    control.as_object_mut().unwrap().remove("notify_parts");
    control["asked"]["request"]["body"]["notify"] = json!("designer");
    ready_request(&control).unwrap();
}

fn ready_whole() -> Example {
    let mut e = whole();
    let mut maker = fixture!("builder/doc.builder.build.v2.examples/ok/ready-worker");
    let mut actual = fixture!("tester/doc.tester.run.v2.examples/ok/ready-worker");
    let head = json!("c".repeat(40));
    for (seq, doc) in [(21, &mut maker), (22, &mut actual)] {
        doc["head"] = head.clone();
        doc["unit"] = json!("repository");
        doc["tree"] = json!(e.train.tree);
        doc["id"] = e.at(seq)["id"].clone();
        doc["steps"] = e.at(seq)["steps"].clone();
        doc["recipe_rev"] = e.at(seq)["recipe_rev"].clone();
    }
    maker["compared"] = json!(e.train.base);
    maker["asked"]["request"]["env"]["about"]["head"] = head;
    for key in ["id", "unit", "head"] {
        maker["asked"]["request"]["body"][key] = maker[key].clone();
    }
    actual["build"] = maker["id"].clone();
    actual["asked"]["event"]["build"] = maker["id"].clone();
    actual["asked"]["event"]["unit"] = json!("repository");
    *e.at(21) = maker;
    *e.at(22) = actual;
    e
}

#[tokio::test(start_paused = true)]
async fn a_gate_can_restate_same_tree_ready_work_from_another_head() {
    let mut e = ready_whole();
    e.repository(LINUX).await.unwrap();
    e.at(22)["asked"]["event"]["ask"] = json!("other");
    assert!(e.repository(LINUX).await.is_err());
    e.at(22)["asked"]["event"]["ask"] = json!("ask-ready-worker");
    e.at(21)["tree"] = json!("a".repeat(40));
    assert!(e.repository(LINUX).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn ordinary_change_needs_the_staged_comparison_for_each_trigger_mismatch() {
    for seq in [11, 21] {
        let mut e = ready_whole();
        e.release_single("cutsets/a").await.unwrap();
        e.at(seq)["compared"] = json!("b".repeat(40));
        // Only the build steps currently have a trigger mismatch.
        assert!(e.release_single("cutsets/a").await.is_err());
        for id in [11, 21] {
            e.at(id)["steps"] = json!([{"name":"compile","status":"pass"}]);
        }
        e.release_single("cutsets/a").await.unwrap();
        for id in [11, 21] {
            e.at(id)["test_plan"] =
                json!([{"name":"day"},{"name":"night","trigger_skip":"trigger-mismatch"}]);
        }
        for id in [12, 22] {
            e.at(id)["steps"] = json!([{"name":"day","status":"pass"},
                {"name":"night","status":"skipped","trigger_skip":"trigger-mismatch"}]);
        }
        assert!(e.release_single("cutsets/a").await.is_err());
        e.at(seq).as_object_mut().unwrap().remove("compared");
        assert!(e.release_single("cutsets/a").await.is_err());
        let base = json!(e.train.base);
        e.at(seq)["compared"] = base;
        e.release_single("cutsets/a").await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_release_cut_needs_the_nightly_step_in_the_plan_and_in_the_results() {
    let mut e = ready_whole();
    assert!(e.release_single("cuts/a").await.is_err());
    for id in [11, 21] {
        e.at(id)["test_plan"] = json!([{"name":"day"}]);
    }
    for id in [12, 22] {
        e.at(id)["steps"] = json!([{"name":"day","status":"pass"}]);
    }
    assert!(e.release_single("cuts/a").await.is_err());
    for id in [11, 21] {
        e.at(id)["test_plan"] = json!([{"name":"night","trigger_skip":"trigger-mismatch"}]);
    }
    for id in [12, 22] {
        e.at(id)["steps"] =
            json!([{"name":"night","status":"skipped","trigger_skip":"trigger-mismatch"}]);
    }
    assert!(e.release_single("cuts/a").await.is_err());
    for id in [11, 21] {
        e.at(id)["test_plan"] = json!([{"name":"night"}]);
    }
    for id in [12, 22] {
        e.at(id)["steps"] = json!([{"name":"night","status":"pass"}]);
    }
    e.release_single("cuts/a").await.unwrap();
}

mod kept;
