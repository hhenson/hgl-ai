//! The sole lander's real report and dispatch, against isolated Git and JetStream.
use super::*;
use crate::land::check::{self, Status};
use hgl_ai_config::github::NeonFirst;
use hgl_ai_proto::{Family, Role as SeatRole, Verdict};

const THREAD: &str = "q-1234abcd";
const MODEL: &str = "gemini-4-neon";

fn option(seq: u64) -> String {
    format!(
        "Authorize authenticated r3 Neon receipt {seq} for this exact head, retaining high-effort Astra and all three exact platform gates."
    )
}

fn grant(r: &Rig, seq: u64) -> NeonFirst {
    NeonFirst {
        pr: 7,
        head: r.head.clone(),
        model: MODEL.into(),
        reviewer: "r3".into(),
        receipt_seq: seq,
        reviewer_keys: BTreeMap::from([
            ("r3".into(), r.seat.nkey_public().unwrap()),
            (ASTRA.0.into(), r.b.nkey_public().unwrap()),
        ]),
        thread: THREAD.into(),
        owner_answer: format!(
            "accept a: {} (note: repeat this process for other reviews)",
            option(seq)
        ),
    }
}

async fn owner_record(r: &Rig, seq: u64) {
    let thread = json!({
        "id": THREAD, "kind": "question", "state": "answered", "issue": "alpha#7",
        "title": "First review", "seat": r.s.controller, "seq": 2,
        "context": format!("The corrected alpha #7 head is {} on live main {}. An earlier ruling names a superseded receipt.", r.head, r.fx.repos.base),
        "suggested": "a", "options": [{"label":"a","line":option(seq)},{"label":"b","line":"Keep Sol"}],
        "created_at": "20261201T000000Z", "updated_at": "20261201T000100Z",
        "answer": {"choice":"accept","option":"a","user":"console:test","note":"repeat this process for other reviews ","at":"20261201T000100Z"}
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

async fn neon(r: &Rig, verdict: Verdict) -> u64 {
    review_round(r, ("r3", MODEL), Family::Gemini, verdict, "initial review").await
}

async fn approved_first(r: &mut Rig) {
    reviewers(r, "high").await;
    let seq = neon(r, Verdict::Clean).await;
    owner_record(r, seq).await;
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(grant(r, seq));
}

async fn review_round(
    r: &Rig,
    reviewer: (&str, &str),
    family: Family,
    verdict: Verdict,
    evidence: &str,
) -> u64 {
    let mut note = review_note(r, reviewer, family, verdict, evidence);
    let sender = if reviewer == ASTRA {
        note.receipt_effort = r.b.hosts().await.unwrap()[0].seats[1].effort.clone();
        &r.b
    } else {
        &r.seat
    };
    let sent = sender.send(&note).await.unwrap();
    assert!(!sent.duplicate, "{evidence}");
    sent.seq
}

fn review_note(
    r: &Rig,
    (seat, model): (&str, &str),
    family: Family,
    verdict: Verdict,
    evidence: &str,
) -> Note {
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
    note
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
    let seq = neon(&r, Verdict::Clean).await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "final").await;
    r.ask().await;
    let authorized = grant(&r, seq);
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(authorized.clone());
    assert!(report(&r).await.lines[1].record.contains("Sol"));
    owner_record(&r, seq).await;
    let mut wrong_key = authorized.clone();
    wrong_key
        .reviewer_keys
        .insert("r3".into(), r.lander.nkey_public().unwrap());
    for invalid in [
        Some(wrong_key),
        None,
        Some(NeonFirst {
            pr: 8,
            ..authorized.clone()
        }),
        Some(NeonFirst {
            receipt_seq: seq + 1,
            ..authorized.clone()
        }),
        Some(NeonFirst {
            reviewer: "r4".into(),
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
    assert!(
        read.lines[1]
            .record
            .contains(&format!("Neon first from r3 seq {seq}"))
    );
    assert!(read.lines[1].record.contains("clean receipt from r2"));
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn neon_unsigned_original_with_matching_live_reviewer_is_refused() {
    let mut r = Box::pin(Rig::new()).await;
    let mut config = grant(&r, 1);
    let hub = crate::live_tests::hub().unwrap();
    r.b = crate::live_tests::bus(&hub).await;
    r.lander = Bus::connect_url(&hub.url, None).await.unwrap();
    assert!(r.b.nkey_public().is_none());
    reviewers(&r, "high").await;
    crate::authors::record(&r.b, "alpha", 7, [7], [Family::Gpt])
        .await
        .unwrap();
    let note = review_note(
        &r,
        ("r3", MODEL),
        Family::Gemini,
        Verdict::Clean,
        "unsigned",
    );
    let seq = r.b.send(&note).await.unwrap().seq;
    owner_record(&r, seq).await;
    config.receipt_seq = seq;
    config.owner_answer = format!(
        "accept a: {} (note: repeat this process for other reviews)",
        option(seq)
    );
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(config);
    let read = report(&r).await;
    assert!(read.lines[1].record.contains("Sol"), "{}", read.text());
}

#[tokio::test]
async fn neon_routed_copy_cannot_claim_an_unrelated_approved_sequence() {
    let mut r = Rig::new().await;
    reviewers(&r, "high").await;
    let seq = review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "different review").await;
    let copy = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "copy");
    r.b.send_with_id(&copy, &format!("coord-routing-{seq}"))
        .await
        .unwrap();
    owner_record(&r, seq).await;
    r.s.gates.get_mut("alpha").unwrap().neon_first = Some(grant(&r, seq));
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "final").await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert!(read.lines[1].record.contains("Sol"), "{}", read.text());
}

#[tokio::test]
async fn neon_dispatch_rechecks_the_ruling_reviewer_bindings_and_contributors() {
    use crate::land::check::dispatch_fixture::{
        AFTER_DISPATCH_READS, AFTER_START_PUSH, NEON_EVIDENCE_COMPLETE, NEON_GUARD_COMPLETE,
    };
    use std::sync::Arc;
    use tokio::sync::Barrier;

    for (point, change) in [
        (&NEON_EVIDENCE_COMPLETE, "global hold"),
        (&NEON_EVIDENCE_COMPLETE, "mode"),
        (&NEON_EVIDENCE_COMPLETE, "hold"),
        (&NEON_EVIDENCE_COMPLETE, "findings"),
        (&NEON_GUARD_COMPLETE, "thread"),
        (&NEON_GUARD_COMPLETE, "label"),
        (&NEON_GUARD_COMPLETE, "answer"),
        (&NEON_GUARD_COMPLETE, "effort"),
        (&NEON_GUARD_COMPLETE, "neon role"),
        (&NEON_GUARD_COMPLETE, "findings"),
        (&NEON_GUARD_COMPLETE, "global hold"),
        (&NEON_GUARD_COMPLETE, "hold"),
        (&NEON_GUARD_COMPLETE, "mode"),
        (&NEON_GUARD_COMPLETE, "verdict"),
        (&NEON_GUARD_COMPLETE, ASTRA.0),
        (&NEON_GUARD_COMPLETE, "r3"),
        (&AFTER_START_PUSH, "verdict"),
        (&AFTER_START_PUSH, "thread"),
        (&AFTER_DISPATCH_READS, "hold"),
        (&AFTER_DISPATCH_READS, "label"),
        (&AFTER_DISPATCH_READS, "mode"),
        (&AFTER_DISPATCH_READS, "neon role"),
        (&AFTER_DISPATCH_READS, "verdict"),
        (&AFTER_DISPATCH_READS, "thread"),
        (&AFTER_START_PUSH, "answer"),
        (&AFTER_START_PUSH, "effort"),
        (&AFTER_DISPATCH_READS, "answer"),
        (&AFTER_DISPATCH_READS, "effort"),
        (&AFTER_DISPATCH_READS, ASTRA.0),
        (&AFTER_DISPATCH_READS, "r3"),
    ] {
        let mut r = Box::pin(Rig::new()).await;
        approved_first(&mut r).await;
        review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "final").await;
        r.ask().await;
        let barrier = Arc::new(Barrier::new(2));
        let mut pass = Box::pin(point.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch: {:?}", r.records().await),
            _ = barrier.wait() => {}
        }
        if change == "findings" {
            review_round(&r, ASTRA, Family::Gpt, Verdict::Findings, "later finding").await;
        } else if change == "global hold" {
            r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
        } else if change == "verdict" {
            r.verdict(&r.fx.repos.base, "fail").await;
        } else if change == "thread" {
            r.fx.fake.thread(7, "r5");
        } else if change == "hold" {
            r.hold_dispatch_for(&r.s.controller).await;
        } else if change == "label" {
            r.fx.fake.set(|s| s.set_labels(7, &["hold"]));
        } else if change == "mode" {
            r.b.state_put("mode", "drain").await.unwrap();
        } else if change == "neon role" {
            let mut host = r.b.hosts().await.unwrap().pop().unwrap();
            host.seats[0].role = SeatRole::Implementor;
            r.b.host_put(&host).await.unwrap();
        } else if change == "answer" {
            let (mut thread, rev) = r.b.thread_get::<Value>(THREAD).await.unwrap().unwrap();
            thread["answer"]["note"] = "Do not use Neon".into();
            r.b.thread_put(THREAD, &thread, rev).await.unwrap();
        } else if change == "effort" {
            reviewers(&r, "low").await;
        } else {
            // A coordinator round can add a reviewer to the task ledger
            // without a new note or any change to the author families.
            let tree = serde_json::from_value(json!({
                "host":"lab1", "seat":change, "task":{"repo":"alpha","issue":7},
                "path":"fixture", "families":["gpt"], "created_at":"20261201T000000Z"
            }))
            .unwrap();
            let coord =
                Bus::connect_with(r.b.url(), hgl_ai_bus::parse_credential(&r.coord).unwrap())
                    .await
                    .unwrap();
            crate::authors::record_round(&coord, &[], &[tree])
                .await
                .unwrap();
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
async fn neon_findings_require_new_authorization_even_for_the_same_reviewer_and_head() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
    assert!(report(&r).await.lines[1].record.contains("Astra final"));
    neon(&r, Verdict::Findings).await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "final").await;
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
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "later final").await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains("need a clean owner-authorized Neon")
    );
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
}

#[tokio::test]
async fn neon_approval_does_not_clear_later_astra_findings() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Findings, "regressions").await;
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains("Astra final"),
        "{}",
        read.text()
    );
    assert_eq!(read.lines[3].status, Status::Fails, "{}", read.text());
    assert!(read.lines[3].record.contains(ASTRA.0));
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert!(r.fx.repos.staged(7).is_none());
}

#[tokio::test]
async fn neon_approval_still_requires_high_effort_protection_and_no_hold_or_conflict() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
    reviewers(&r, "low").await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Clean, "low effort").await;
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains("Astra final"),
        "{}",
        read.text()
    );
    reviewers(&r, "high").await;
    // A later advertisement cannot promote the original low-effort final.
    assert!(report(&r).await.lines[1].record.contains("Astra final"));
    let mut final_note = review_note(&r, ASTRA, Family::Gpt, Verdict::Clean, "unproved effort");
    r.b.send(&final_note).await.unwrap();
    assert!(report(&r).await.lines[1].record.contains("Astra final"));
    final_note.receipt_effort = Some("high".into());
    r.seat.send(&final_note).await.unwrap();
    assert!(report(&r).await.lines[1].record.contains("Astra final"));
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
