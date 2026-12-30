use super::*;
use crate::ahead::{Book, Job, Status};
use hgl_ai_kit::clock::{Clock, ScriptedClock};

fn restart(book: &Book) -> Result<Book> {
    Ok(serde_json::from_value(json!(book))?)
}

#[test]
fn middle_failure_and_head_move_keep_the_good_prefix() -> Result<()> {
    let gate = formation::tests::whole(3)?;
    let mut book = Book::default();
    book.align(&gate.members[..1], false);
    let first = book.rows[0].clone();
    book.align(&gate.members, false);
    assert!(book.rows.iter().all(|p| p.stack == first.stack));
    book.rows[1].jobs.push(job());
    let mut moved = gate.members.clone();
    moved[1].staged.head = "f".repeat(40);
    let mut other = restart(&book)?;
    other.align(&moved, false);
    assert_eq!(other.rows[0], first);
    assert_ne!(other.rows[1].stack, first.stack);
    assert_eq!(other.rows[1].stack, other.rows[2].stack);
    assert_eq!(other.retired.len(), 1);
    let mut survivors = gate.members;
    survivors.remove(1);
    survivors[1]
        .staged
        .main
        .clone_from(&first.member.staged.merge);
    book.align(&survivors, false);
    assert_eq!(book.rows[0], first);
    assert_ne!(book.rows[1].stack, first.stack);
    assert_eq!(restart(&book)?.retired, vec![job()]);
    Ok(())
}

#[test]
fn landing_the_prediction_preserves_the_next_build_only_on_that_base() -> Result<()> {
    let gate = formation::tests::whole(3)?;
    let mut book = Book::default();
    book.align(&gate.members, false);
    book.rows[0].jobs.push(job());
    book.rows[1].jobs.push(job());
    let tail = book.rows[1..].to_vec();
    book.landed(&gate.members[0].staged.merge);
    let mut book = restart(&book)?;
    book.align(&gate.members[1..], false);
    assert_eq!(book.rows, tail);
    assert_eq!(book.retired.len(), 1);
    let mut changed = gate.members[1..].to_vec();
    changed[0].staged.main = "e".repeat(40);
    book.align(&changed, false);
    assert_ne!(book.rows[0].stack, tail[0].stack);
    assert_eq!(book.retired.len(), 2);
    Ok(())
}

fn job() -> Job {
    Job {
        id: "compile-1".into(),
        about: Default::default(),
        body: json!({"id":"20261218-164114-a70105","compile_only":{"keep":{"stack":"one"}}}),
        until: Time::UNIX_EPOCH + seconds(60),
        sent: Time::UNIX_EPOCH,
        retry: None,
        gate: None,
        accepted: false,
        declined: false,
    }
}

#[test]
fn no_pack_or_missing_builder_is_no_author_failure() -> Result<()> {
    let mut j = job();
    let clock = ScriptedClock::new(j.sent);
    assert_eq!(j.status(None, clock.now(), 30), Status::Send);
    j.accepted = true;
    assert_eq!(j.status(None, clock.now(), 30), Status::Wait);
    clock.advance(seconds(29));
    assert_eq!(j.status(None, clock.now(), 30), Status::Wait);
    clock.advance(seconds(1));
    assert_eq!(j.status(None, clock.now(), 30), Status::Retry);
    let bad = json!({"status":"fail","reservation_failed":true});
    assert_eq!(j.status(Some(&bad), clock.now(), 30), Status::Retry);
    assert_eq!(
        j.status(Some(&json!({"status":"fail"})), clock.now(), 30),
        Status::Failed
    );
    let compiled = json!({"status":"pass"});
    assert_eq!(j.status(Some(&compiled), clock.now(), 30), Status::Compiled);
    clock.advance(seconds(30));
    assert_eq!(j.status(Some(&compiled), clock.now(), 30), Status::Retry);
    let admitted = json!({"status":"pass","gate":{"run":"one"},"reservation_ended":{}});
    assert_eq!(j.status(Some(&admitted), clock.now(), 30), Status::Admitted);
    let mut book = Book::default();
    book.align(&formation::tests::whole(1)?.members, false);
    for phase in 0..3 {
        j.accepted = phase > 0;
        if phase == 2 {
            j.gate = Some(crate::ahead::Handoff {
                id: "gate-1".into(),
                host: "lab1".into(),
                body: json!({"build":j.body["id"]}),
            });
        }
        book.rows[0].jobs = vec![j.clone()];
        assert_eq!(restart(&book)?, book);
    }
    Ok(())
}

#[test]
fn merge_conflict_only_ends_the_conflicting_member() {
    assert!(
        conflict(true, "conflicts with #1")
            .downcast_ref::<Unmet>()
            .unwrap()
            .is_end()
    );
    assert!(
        !conflict(false, "conflicts with #1")
            .downcast_ref::<Unmet>()
            .unwrap()
            .is_end()
    );
}

#[test]
fn whole_plan_keeps_trigger_skips_and_checks() -> Result<()> {
    let build = r#"[[step]]
name="compile"
run="cargo build"
[[step]]
name="fmt"
run="cargo fmt"
[[step]]
name="publish"
on=["main"]
run="publish""#;
    let tests = r#"[[step]]
name="unit"
run="unit"
[[step]]
name="night"
run="night"
on=["nightly"]"#;
    let plan = RecipePlan::read(build, tests, "linux-x86_64", true, false, true)?;
    assert_eq!(plan.quick.len(), 5);
    assert!(plan.quick.contains(&"fmt".to_owned()));
    assert_eq!(
        plan.tests,
        json!([{"name":"unit"},{"name":"night","trigger_skip":"trigger-mismatch"}])
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_the_admitted_run_can_prove_the_gate_after_restart() -> Result<()> {
    use hgl_ai_kit::{Doc, hub::memory::MemoryHub};
    let (hub, clock) = MemoryHub::scripted();
    let h = hub.connect("lander");
    for (build, built, run, verdict) in [
        (
            fixture!("builder/doc.builder.build.v4.examples/ok/gate-accepted"),
            fixture!("builder/evt.builder.built.v3.examples/ok/compiled-kept"),
            fixture!("tester/doc.tester.run.v2.examples/ok/kept-gate"),
            fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-gate"),
        ),
        (
            fixture!("builder/doc.builder.build.v4.examples/ok/kept-repository"),
            fixture!("builder/evt.builder.built.v3.examples/ok/kept-repository"),
            fixture!("tester/doc.tester.run.v2.examples/ok/kept-repository"),
            fixture!("tester/evt.tester.verdict.v1.examples/ok/kept-repository"),
        ),
    ] {
        let mut j = job();
        let ask = &build["asked"]["request"];
        j.id = ask["env"]["id"].as_str().unwrap().to_owned();
        j.about = serde_json::from_value(ask["env"]["about"].clone())?;
        j.body = ask["body"].clone();
        j.gate = Some(Handoff {
            id: build["gate"]["request"]["env"]["id"]
                .as_str()
                .unwrap()
                .to_owned(),
            host: build["host"].as_str().unwrap().into(),
            body: build["gate"]["request"]["body"].clone(),
        });
        let restored: Job = serde_json::from_value(json!(j))?;
        assert_eq!(j.request(), restored.request());
        let tree = build["tree"].as_str().unwrap();
        assert!(kept::compiled(&j, &build, tree));
        assert!(!kept::compiled(&j, &build, &"f".repeat(40)));
        let event = |v: Value, n| {
            Message::decode(v.to_string().as_bytes(), Place::new("EVT", n))
                .map_err(anyhow::Error::msg)
        };
        let b = event(built, 10)?;
        let v = event(verdict, 11)?;
        let doc = |value: Value, rev| Doc {
            name: String::new(),
            value,
            revision: Revision(rev),
            created: clock.now(),
        };
        let d = doc(build, 20);
        let mut r = doc(run, 21);
        let rows = d.value["steps"].as_array().unwrap();
        assert!(kept::verdict(&h, &j, &d, &r, &[&b], rows).await.is_err());
        let pass = kept::verdict(&h, &j, &d, &r, &[&b, &v], rows).await?;
        assert_eq!((pass.build, pass.verdict, pass.records.len()), (10, 11, 2));
        r.value["id"] = "20261218-164510-c00000".into();
        assert!(
            kept::verdict(&h, &j, &d, &r, &[&b, &v], rows)
                .await
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn concurrent_positions_and_the_next_stack_survive_replay() -> Result<()> {
    let members = formation::tests::whole(4)?.members;
    let mut book = Book::default();
    book.arrange(&members, 2, false);
    assert_eq!(book.rows[0].stack, book.rows[1].stack);
    assert_ne!(book.rows[1].stack, book.rows[2].stack);
    assert_eq!(book.rows[2].stack, book.rows[3].stack);
    for (i, row) in book.rows.iter_mut().enumerate() {
        let mut j = job();
        j.body["base"] = json!(members[(i / 2) * 2].staged.main);
        row.jobs.push(j.clone());
        row.jobs.push(j);
        row.compiled = i < 2;
    }
    assert_eq!(book.running(), 2);
    let mut restored = restart(&book)?;
    restored.arrange(&members[..2], 2, true);
    assert_eq!(restored, book);
    restored.landed(&members[1].staged.merge);
    restored.arrange(&members[2..], 2, false);
    assert_eq!(restored.rows, book.rows[2..]);
    assert_eq!(restored.retired.len(), 4);
    restored.rows[0].compiled = true;
    assert_eq!(restored.running(), 1);
    restored.align(&[], false);
    assert_eq!(restored.retired.len(), 8);
    assert!(restored.rows.is_empty());
    Ok(())
}
