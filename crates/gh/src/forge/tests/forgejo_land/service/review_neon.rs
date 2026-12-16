//! The sole lander's real report and dispatch, against isolated Git and JetStream.
use super::*;
use crate::land::check::{self, Status};
use hgl_ai_config::github::NeonFirst;
use hgl_ai_proto::{Family, Role as SeatRole, Verdict};

const THREAD: &str = "q-1234abcd";
const ANSWER: &str = "Please use AGY Neon for the first review.";
const MODEL: &str = "gemini-4-neon";

fn grant(r: &Rig) -> NeonFirst {
    NeonFirst {
        pr: 7,
        head: r.head.clone(),
        model: MODEL.into(),
        thread: THREAD.into(),
        owner_answer: ANSWER.into(),
    }
}

async fn owner_record(r: &Rig) {
    let thread = json!({
        "id": THREAD, "kind": "question", "state": "answered", "issue": "alpha#7",
        "title": "First review", "seat": r.s.controller, "seq": 2,
        "context": format!("Review at {}", r.head),
        "created_at": "20261201T000000Z", "updated_at": "20261201T000100Z",
        "answer": {"choice": "other", "user": "console:test", "text": ANSWER, "at": "20261201T000100Z"}
    });
    r.b.thread_put(THREAD, &thread, 0).await.unwrap();
}

async fn reviewers(r: &Rig, effort: &str) {
    review_host(
        &r.b,
        &[
            ("r3", "reviewer", "gemini", MODEL),
            (ASTRA.0, "reviewer", "gpt", ASTRA.1),
        ],
    )
    .await;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[0].runtime = hgl_ai_proto::Runtime::Agy;
    host.seats[1].effort = Some(effort.into());
    r.b.host_put(&host).await.unwrap();
}

async fn neon(r: &Rig, verdict: Verdict) {
    review_round(r, ("r3", MODEL), Family::Gemini, verdict, "initial review").await;
}

async fn review_round(
    r: &Rig,
    (seat, model): (&str, &str),
    family: Family,
    verdict: Verdict,
    evidence: &str,
) {
    let mut receipt = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
    receipt.reviewer = Seat::new(seat).unwrap();
    receipt.family = family;
    receipt.model = model.into();
    // Distinguish rounds even when JetStream sees the same second on both notes.
    receipt.evidence = evidence.into();
    receipt.head = r.head.clone();
    receipt.main = r.fx.repos.base.clone();
    receipt.verdict = verdict;
    let mut note = Note::new(
        receipt.reviewer.clone(),
        r.s.controller.clone(),
        NoteKind::Receipt,
        serde_json::to_string(&receipt).unwrap(),
    );
    note.repo = Some("alpha".into());
    note.issue = 7;
    note.head = Some(r.head.clone());
    note.receipt_identity = Some((SeatRole::Reviewer, family.as_str().into(), model.into()));
    assert!(!r.b.send(&note).await.unwrap().duplicate, "{evidence}");
}

async fn report(r: &Rig) -> check::Report {
    forge::test_transport::CURRENT
        .scope(r.fx.fake.clone(), async {
            let gh = crate::exec::GhCli::no_github();
            let forge = forge::for_repo(&gh, &r.s, "alpha")
                .unwrap()
                .with_hub(Some(&r.lander));
            Box::pin(check::check(
                &forge,
                &r.s,
                &r.lander,
                "alpha",
                7,
                Some(&r.head),
            ))
            .await
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn neon_first_requires_the_reviewed_head_and_console_answer_at_both_gates() {
    let mut r = Rig::new().await;
    reviewers(&r, "high").await;
    neon(&r, Verdict::Clean).await;
    r.review(&r.head, ASTRA).await;
    r.ask().await;
    let authorized = grant(&r);
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(authorized.clone());
    assert!(report(&r).await.lines[1].record.contains("Sol"));
    owner_record(&r).await;
    for invalid in [
        None,
        Some(NeonFirst {
            pr: 8,
            ..authorized.clone()
        }),
        Some(NeonFirst {
            head: r.fx.repos.base.clone(),
            ..authorized.clone()
        }),
        Some(NeonFirst {
            owner_answer: "Neon".into(),
            ..authorized.clone()
        }),
        Some(NeonFirst {
            model: "gemini-4-carbon".into(),
            ..authorized.clone()
        }),
    ] {
        r.s.gates.get_mut("alpha").unwrap().neon_first = invalid;
        let read = report(&r).await;
        assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
        assert!(read.lines[1].record.contains("Sol"));
    }
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(authorized);
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(read.lines[1].record.contains(THREAD));
    assert!(read.lines[1].record.contains("Neon first from r3 seq"));
    assert!(read.lines[1].record.contains("clean receipt from r2"));
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn neon_dispatch_rechecks_the_ruling_and_astra_binding_after_recording_the_push() {
    use crate::land::check::dispatch_fixture::AFTER_START_PUSH;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    for change in ["answer", "effort"] {
        let mut r = Box::pin(Rig::new()).await;
        r.s.gates.get_mut("alpha").unwrap().neon_first = Some(grant(&r));
        owner_record(&r).await;
        reviewers(&r, "high").await;
        neon(&r, Verdict::Clean).await;
        r.review(&r.head, ASTRA).await;
        r.ask().await;
        let barrier = Arc::new(Barrier::new(2));
        let mut pass = Box::pin(AFTER_START_PUSH.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch: {:?}", r.records().await),
            _ = barrier.wait() => {}
        }
        if change == "answer" {
            let (mut thread, rev) = r.b.thread_get::<Value>(THREAD).await.unwrap().unwrap();
            thread["answer"]["text"] = "Do not use Neon".into();
            r.b.thread_put(THREAD, &thread, rev).await.unwrap();
        } else {
            reviewers(&r, "low").await;
        }
        tokio::join!(barrier.wait(), pass);
        assert_eq!(r.fx.repos.main(), r.fx.repos.base, "{change}");
        assert_eq!(r.fx.repos.mirror_main(), r.fx.repos.base);
        assert_eq!(r.fx.fake.merged(7), None);
        assert!(logged(&r.b, 7).await.is_empty());
        assert_eq!(r.records().await[0]["state"], "waiting");
    }
}

#[tokio::test]
async fn neon_findings_reset_the_first_round_and_protection_and_holds_still_block() {
    let mut r = Rig::new().await;
    let gate = grant(&r);
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(gate);
    owner_record(&r).await;
    reviewers(&r, "high").await;
    neon(&r, Verdict::Clean).await;
    assert!(report(&r).await.lines[1].record.contains("Astra final"));
    neon(&r, Verdict::Findings).await;
    r.review(&r.head, ASTRA).await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert_eq!(read.lines[3].status, Status::Fails);
    assert!(read.lines[3].record.contains("r3"));
    review_round(
        &r,
        ("r3", MODEL),
        Family::Gemini,
        Verdict::Clean,
        "finding resolved",
    )
    .await;
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains("Astra final"),
        "{}",
        read.text()
    );
    reviewers(&r, "low").await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "low effort").await;
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains("Astra final"),
        "{}",
        read.text()
    );
    reviewers(&r, "high").await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "high effort").await;
    r.verdict(&r.fx.repos.base, "fail").await;
    r.fx.fake.set(|s| s.set_labels(7, &["hold"]));
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert_ne!(read.lines[4].status, Status::Holds);
    assert_ne!(read.lines[6].status, Status::Holds);
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    r.fx.fake.set(|s| s.set_labels(7, &[]));
    let repos = &r.fx.repos;
    let conflict = repos.pull(9, "b.txt");
    git(
        &repos.work,
        &[
            "push",
            "-q",
            repos.forge.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    r.verdict(&conflict, "pass").await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert_eq!(read.lines[5].status, Status::Fails, "{}", read.text());
    r.round().await;
    assert_eq!(repos.main(), conflict);
    assert!(repos.staged(7).is_none());
}
