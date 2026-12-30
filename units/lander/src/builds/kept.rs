//! A compile event is never an ordinary gate. Only the admitted run on
//! its original event can complete this proof.
use super::*;
use crate::ahead::Job;
use hgl_ai_kit::Doc;

fn rows(d: &Value, plan: &[Value], passing: bool) -> bool {
    let Some(actual) = d["steps"].as_array() else {
        return false;
    };
    actual.len() == plan.len()
        && plan.iter().all(|want| {
            let mut found = actual.iter().filter(|r| r["name"] == want["name"]);
            found.next().is_some_and(|r| {
                r["trigger_skip"] == want["trigger_skip"]
                    && r["selection"] == want["selection"]
                    && r.get("left_for").is_none()
                    && r.get("changed_paths").is_none()
                    && if want["trigger_skip"].is_string() {
                        r["status"] == "skipped" && r.get("reason").is_none()
                    } else {
                        r["status"] == "pass" || (!passing && r["status"] == "fail")
                    }
            }) && found.next().is_none()
        })
}

fn same(a: &Value, b: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|k| a[*k] == b[*k])
}

fn event(m: &Message, doc: &Value, job: &Job, build: bool) -> bool {
    let (sender, kind, v, contract) = if build {
        ("builder", "evt.builder.built", 3, "evt.builder.built.v3")
    } else {
        ("tester", "evt.tester.verdict", 1, "evt.tester.verdict.v1")
    };
    let e = &m.body;
    m.place.stream == hub::EVENTS
        && m.env.check().is_ok()
        && m.env.from_seat().is_none()
        && stated_by(m, sender)
        && m.env.kind == kind
        && m.env.v == v
        && m.env.about.as_ref().is_some_and(|a| {
            a.repo == job.about.repo && a.pr == job.about.pr && a.head == job.about.head
        })
        && accepts(contract, e)
        && targets::absent(e)
        && same(
            e,
            doc,
            &[
                "id",
                "repo",
                "unit",
                "host",
                "purpose",
                "platform",
                "arch",
                "tree",
                "head",
                "base_sha",
                "recipe_rev",
                "status",
                "compile_only",
                "proof",
                "compared",
                "tests",
                "build",
                "builder",
                "kind",
                "full",
                "reused",
                "checkout_sha",
            ],
        )
        && e["steps"] == doc["steps"]
}

pub(crate) fn outcome(job: &Job, b: &Value, m: &Message) -> bool {
    event(m, b, job, true)
        && accepts("doc.builder.build.v4", b)
        && b["asked"]["request"]["body"] == job.body
        && b["asked"]["request"]["env"]["id"] == job.id
        && b["asked"]["request"]["env"]["sender"] == "lander"
        && b["id"] == job.build()
        && b["base_sha"] == job.body["base"]
        && same(
            b,
            &job.body,
            &[
                "repo",
                "unit",
                "head",
                "platform",
                "arch",
                "purpose",
                "compile_only",
            ],
        )
}

pub(crate) fn compiled(job: &Job, b: &Value, tree: &str) -> bool {
    let req = &b["asked"]["request"];
    b["id"] == job.build()
        && b["tree"] == tree
        && b["purpose"] == "gate"
        && b["base_sha"] == job.body["base"]
        && b["replaced"].is_null()
        && same(
            b,
            &job.body,
            &["repo", "unit", "head", "platform", "arch", "compile_only"],
        )
        && job.body["full"] == true
        && job.body["requester"] == "lander"
        && job.body.get("test").is_none()
        && job.body.get("steps").is_none()
        && job.body["issue"].as_u64() == job.about.pr
        && job.about.pr.is_some()
        && req["body"] == job.body
        && req["env"]["id"] == job.id
        && req["env"]["sender"] == "lander"
        && req["env"]["kind"] == "req.builder.run"
        && req["env"]["v"] == 3
        && req["env"]["about"] == serde_json::json!(job.about)
        && accepts("doc.builder.build.v4", b)
        && b["proof"] == "compiled"
        && targets::absent(b)
        && complete(BUILD, b)
}

pub(crate) async fn verdict(
    h: &dyn Hub,
    job: &Job,
    build: &Doc,
    run: &Doc,
    events: &[&Message],
    expected: &[Value],
) -> Result<DispatchPass> {
    let (b, r) = (&build.value, &run.value);
    let gate = &b["gate"];
    let admission = job.gate.as_ref().context("missing saved admission")?;
    let scope = &admission.body;
    let env = &gate["request"]["env"];
    let stamp: hub::Envelope = serde_json::from_value(env.clone())?;
    let whole = b["unit"] == crate::plan::REPOSITORY;
    let built = events
        .iter()
        .copied()
        .find(|m| m.env.id == gate["event"].as_str().unwrap_or_default())
        .context("waiting for compiled event")?;
    let tested = events
        .iter()
        .copied()
        .find(|m| {
            m.env.kind == "evt.tester.verdict" && m.body["id"] == r["id"] && stated_by(m, "tester")
        })
        .context("waiting for release verdict")?;
    ensure!(
        compiled(job, b, string(&scope["tree"]))
            && admission.host == b["host"]
            && stamp.check().is_ok()
            && stamp.from_seat().is_none()
            && stamp.sender == "lander"
            && stamp.kind == "req.builder.gate"
            && stamp.v == 1
            && env["host"] == b["host"]
            && env["about"] == b["asked"]["request"]["env"]["about"]
            && gate["request"]["body"] == *scope
            && scope["build"] == b["id"]
            && scope["stack"] == b["compile_only"]["keep"]["stack"]
            && same(
                scope,
                b,
                &["tree", "base_sha", "unit", "platform", "arch", "recipe_rev"]
            )
            && gate["run"] == r["id"]
            && gate["event"] == r["asked"]["event"]["id"]
            && r["build"] == b["id"]
            && r["builder"] == b["host"]
            && r["full"] == true
            && r["recipe_rev"] == scope["test_rev"]
            && same(
                b,
                r,
                &[
                    "repo", "unit", "purpose", "tree", "head", "base_sha", "platform", "arch"
                ]
            )
            && if whole {
                b["compared"] == b["base_sha"] && r["test_plan"] == scope["plan"]
            } else {
                r.get("test_plan").is_none() && b.get("compared").is_none()
            },
        "wrong kept gate handoff"
    );
    check_run_scope(r, true)?;
    ensure!(
        event(built, b, job, true)
            && event(tested, r, job, false)
            && built.place.seq < tested.place.seq
            && tested.body["word"] == r["status"]
            && tested.body.get("test_plan").is_none()
            && r.get("replaced").is_none()
            && rows(b, expected, true)
            && targets::absent(r),
        "different kept gate evidence"
    );
    let passing = r["status"] == "pass";
    ensure!(
        if passing {
            complete(RUN, r)
                && complete(RUN, &tested.body)
                && rows(
                    r,
                    scope["plan"].as_array().context("missing test plan")?,
                    true,
                )
        } else {
            r["status"] == "fail" && r["tests"]["failed"].as_u64().is_some_and(|n| n > 0)
        },
        "incomplete kept verdict"
    );
    let mut pass = DispatchPass {
        build: built.place.seq,
        verdict: tested.place.seq,
        ..Default::default()
    };
    for (kind, doc) in [(BUILD, build), (RUN, run)] {
        let d = &doc.value;
        pass.records
            .insert(format!("{kind}.{}", string(&d["id"])), doc.revision);
        if let Some(id) = d["reused"]["from"].as_str() {
            ensure!(valid_id(id), "invalid producer");
            let key = format!("{kind}.{id}");
            let source = h.doc_get(&key).await?.context("missing producer")?;
            let p = &source.value;
            ensure!(
                p["id"] == id
                    && p["reused"].is_null()
                    && p["host"] == d["reused"]["host"]
                    && complete(kind, p)
                    && steps(p).eq(steps(d))
                    && same(
                        p,
                        d,
                        &[
                            "repo",
                            "unit",
                            "head",
                            "tree",
                            "base_sha",
                            "purpose",
                            "recipe_rev",
                            "platform",
                            "arch",
                            "fingerprint",
                            "work_key",
                            "tests",
                            "kind",
                            "full",
                            "compared",
                            "test_plan"
                        ]
                    )
                    && p["fingerprint"].is_string()
                    && if kind == BUILD {
                        accepts("doc.builder.build.v4", p)
                            && p["proof"] == "compiled"
                            && p["work_key"].is_string()
                            && p["asked"]["request"]["body"]["full"] == true
                            && p["asked"]["request"]["env"]["sender"] == "lander"
                    } else {
                        check_run_scope(p, true).is_ok()
                            && p["build"] == b["id"]
                            && p["asked"]["event"]["id"] == gate["event"]
                    },
                "different producer behind kept work"
            );
            pass.records.insert(key, source.revision);
        }
    }
    pass.triggers
        .insert(built.env.id.clone(), job.build().into());
    Ok(pass)
}
