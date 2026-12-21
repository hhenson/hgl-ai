//! The sole lander's real report and dispatch, against isolated Git and JetStream.
use super::*;
use crate::land::check::{self, Status};
use hgl_ai_proto::{Family, Role as SeatRole, Verdict};

pub(super) const MODEL: &str = "gemini-4-neon";

mod facts;

pub(super) fn trust_reviewers(r: &mut Rig) {
    r.s.gates.get_mut("alpha").unwrap().reviewer_keys = BTreeMap::from([
        ("r3".into(), r.seat.nkey_public().unwrap()),
        (ASTRA.0.into(), r.b.nkey_public().unwrap()),
    ]);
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

pub(super) async fn neon(r: &Rig, verdict: Verdict) -> u64 {
    review_round(r, ("r3", MODEL), Family::Gemini, verdict, "initial review").await
}

pub(super) async fn approved_first(r: &mut Rig) {
    reviewers(r, "high").await;
    trust_reviewers(r);
    neon(r, Verdict::Clean).await;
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

pub(super) async fn report(r: &Rig) -> check::Report {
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
async fn neon_alone_lands_only_with_the_original_reviewers_signature() {
    let mut r = Rig::new().await;
    reviewers(&r, "high").await;
    let seq = neon(&r, Verdict::Clean).await;
    r.ask().await;
    for key in [None, r.lander.nkey_public()] {
        if let Some(key) = key {
            r.s.gates
                .get_mut("alpha")
                .unwrap()
                .reviewer_keys
                .insert("r3".into(), key);
        }
        let read = report(&r).await;
        assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
        r.round().await;
        assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    }
    trust_reviewers(&mut r);
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains(&format!("r3 (gemini) seq {seq}")),
        "{}",
        read.text()
    );
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn neon_original_requires_the_matching_pull_head_identity_and_model() {
    use crate::gate::policy::VerifiedReviews;
    let mut r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    trust_reviewers(&mut r);
    let seq = neon(&r, Verdict::Clean).await;
    for (repo, pr, head, reviewer, expected) in [
        ("alpha", 7, &r.head, "r3", true),
        ("alpha", 8, &r.head, "r3", false),
        ("alpha", 7, &r.fx.repos.base, "r3", false),
        ("alpha", 7, &r.head, "r2", false),
        ("beta", 7, &r.head, "r3", false),
    ] {
        let proof = VerifiedReviews::read(
            &r.lander,
            &r.s,
            repo,
            pr,
            (head, &r.fx.repos.base),
            [(seq, reviewer)].into_iter(),
        )
        .await
        .unwrap();
        assert_eq!(proof.is_some(), expected);
    }
    for (role, model) in [
        (SeatRole::Implementor, MODEL),
        (SeatRole::Reviewer, "gemini-4-carbon"),
    ] {
        let mut note = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, model);
        note.receipt_identity = Some((role, "gemini".into(), model.into()));
        let seq = r.seat.send(&note).await.unwrap().seq;
        assert!(
            VerifiedReviews::read(
                &r.lander,
                &r.s,
                "alpha",
                7,
                (&r.head, &r.fx.repos.base),
                [(seq, "r3")].into_iter()
            )
            .await
            .unwrap()
            .is_none()
        );
    }
}

#[tokio::test]
async fn neon_unsigned_original_with_matching_live_reviewer_is_refused() {
    let mut r = Box::pin(Rig::new()).await;
    trust_reviewers(&mut r);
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
    r.b.send(&note).await.unwrap();
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains("verified independent review"),
        "{}",
        read.text()
    );
}

#[tokio::test]
async fn neon_routed_copy_cannot_claim_an_unrelated_approved_sequence() {
    let mut r = Rig::new().await;
    reviewers(&r, "high").await;
    let seq = review_round(
        &r,
        ASTRA,
        Family::Gpt,
        Verdict::Findings,
        "different review",
    )
    .await;
    let copy = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "copy");
    r.b.send_with_id(&copy, &format!("coord-routing-{seq}"))
        .await
        .unwrap();
    trust_reviewers(&mut r);
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert!(
        read.lines[1].record.contains("verified independent review"),
        "{}",
        read.text()
    );
}

#[tokio::test]
async fn neon_dispatch_rechecks_reviewer_bindings_and_contributors() {
    use crate::land::check::dispatch_fixture::{
        AFTER_DISPATCH_READS, AFTER_REVIEW_CHECKS, AFTER_START_PUSH, REVIEW_GUARD_COMPLETE,
    };
    for (point, change) in [
        (&AFTER_REVIEW_CHECKS, "global hold"),
        (&AFTER_REVIEW_CHECKS, "mode"),
        (&AFTER_REVIEW_CHECKS, "hold"),
        (&AFTER_REVIEW_CHECKS, "findings"),
        (&REVIEW_GUARD_COMPLETE, "thread"),
        (&REVIEW_GUARD_COMPLETE, "label"),
        (&REVIEW_GUARD_COMPLETE, "neon role"),
        (&REVIEW_GUARD_COMPLETE, "effort"),
        (&REVIEW_GUARD_COMPLETE, "sol role"),
        (&REVIEW_GUARD_COMPLETE, ASTRA.0),
        (&REVIEW_GUARD_COMPLETE, "runtime"),
        (&REVIEW_GUARD_COMPLETE, "findings"),
        (&REVIEW_GUARD_COMPLETE, "global hold"),
        (&REVIEW_GUARD_COMPLETE, "hold"),
        (&REVIEW_GUARD_COMPLETE, "mode"),
        (&REVIEW_GUARD_COMPLETE, "verdict"),
        (&REVIEW_GUARD_COMPLETE, "recipe"),
        (&REVIEW_GUARD_COMPLETE, "r3"),
        (&AFTER_START_PUSH, "controller host"),
        (&AFTER_START_PUSH, "verdict"),
        (&AFTER_START_PUSH, "thread"),
        (&AFTER_DISPATCH_READS, "hold"),
        (&AFTER_DISPATCH_READS, "label"),
        (&AFTER_DISPATCH_READS, "mode"),
        (&AFTER_DISPATCH_READS, "neon role"),
        (&AFTER_DISPATCH_READS, "verdict"),
        (&AFTER_DISPATCH_READS, "thread"),
        (&AFTER_DISPATCH_READS, "r3"),
    ] {
        Box::pin(review_change(point, change)).await;
    }
}

#[tokio::test]
async fn final_dispatch_keeps_the_selected_review_and_builds_current() {
    use crate::land::check::dispatch_fixture::AFTER_REVIEW_CHECKS;
    for change in [
        "unchanged",
        "unchanged final",
        "head",
        "macos",
        "handoff",
        "run handoff",
        "runtime",
        "neon role",
        "r3",
        "sol role",
        "effort",
        ASTRA.0,
        "verdict",
        "rewrite",
        "recipe",
        "label",
        "thread",
        "unrelated",
    ] {
        Box::pin(review_change(&AFTER_REVIEW_CHECKS, change)).await;
    }
}

#[tokio::test]
async fn lease_refresh_cannot_outlive_its_review_evidence() {
    use crate::land::check::dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH;
    for change in [
        "unchanged",
        "unrelated",
        "unchanged standard",
        "reclassified",
        "neon role",
        "r3",
        "effort",
        "rewrite",
        "recipe",
        "label",
        "thread",
        "mode",
        "hold",
        "findings",
    ] {
        Box::pin(review_change(&BEFORE_REVIEW_LEASE_REFRESH, change)).await;
    }
}

#[tokio::test]
async fn final_dispatch_rejudges_hosted_checks_and_path_relaxation() {
    use crate::land::check::dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH;
    for change in [
        "hosted pass",
        "hosted failed",
        "hosted missing",
        "hosted optional",
        "hosted outside",
        "hosted prerequisite",
        "hosted advisory",
        "hosted skipped",
        "exempt recipe",
    ] {
        Box::pin(review_change(&BEFORE_REVIEW_LEASE_REFRESH, change)).await;
    }
}

/// hgl-ai#2441: the build streams' identities are read before the recipe, so a bucket
/// replaced between the requirements and the identity read cannot lend its recipe's reused
/// revision number to an exemption read from the old one.
#[tokio::test]
async fn final_dispatch_stops_when_the_build_bucket_is_replaced_during_capture() {
    use crate::land::check::dispatch_fixture::AFTER_DISPATCH_REQUIREMENTS;
    use std::sync::Arc;
    use tokio::sync::Barrier;
    let r = Box::pin(prepare_review("exempt bucket")).await;
    let barrier = Arc::new(Barrier::new(2));
    let mut pass = Box::pin(AFTER_DISPATCH_REQUIREMENTS.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch: {:?}", Box::pin(r.records()).await),
        _ = barrier.wait() => {}
    }
    // JetStream replaces HGL_BUILD, and the new recipe, with the same number as the old,
    // names the exempt path a release path.
    let hgl_ai_bus::Credential::Nkey { seed, .. } = &r.admin else {
        unreachable!()
    };
    let client = async_nats::ConnectOptions::with_nkey(seed.clone())
        .connect(r.b.url())
        .await
        .unwrap();
    async_nats::jetstream::new(client)
        .delete_key_value(hgl_ai_proto::build::KV_BUILD)
        .await
        .unwrap();
    let admin = Bus::connect_with(r.b.url(), Some(r.admin.clone()))
        .await
        .unwrap();
    admin.provision().await.unwrap();
    let (_, revision) = hgl_ai_build::store::recipe_put(
        &admin,
        "repo = 'alpha'\n[release]\npaths = ['b.txt']\nsteps = ['changed']\n\
         [[step]]\nname = 'changed'\nrun = 'true'\n",
        None,
    )
    .await
    .unwrap();
    assert_eq!(revision, r.rev);
    tokio::join!(barrier.wait(), pass);
    Box::pin(check_dispatch(&r, "exempt bucket")).await;
}

#[tokio::test]
async fn final_dispatch_pins_the_shared_mac_origin_and_verdict() {
    use crate::land::check::dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH;
    for change in [
        "shared pass",
        "shared rewrite",
        "shared handoff",
        "shared origin",
    ] {
        Box::pin(review_change(&BEFORE_REVIEW_LEASE_REFRESH, change)).await;
    }
}

#[tokio::test]
async fn final_guard_keeps_both_publishers_and_the_interior_assignment() {
    use crate::land::check::dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH;
    for change in ["review", "dispatch", "assignment"] {
        Box::pin(review_change(&BEFORE_REVIEW_LEASE_REFRESH, change)).await;
    }
}

async fn review_change(
    point: &'static tokio::task::LocalKey<std::sync::Arc<tokio::sync::Barrier>>,
    change: &str,
) {
    use std::sync::Arc;
    use tokio::sync::Barrier;
    // Keep setup, mutation and read-back futures off the service poll stack.
    // Only the barrier and the suspended round span the change.
    let r = Box::pin(prepare_review(change)).await;
    let barrier = Arc::new(Barrier::new(2));
    let mut pass = Box::pin(point.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch: {:?}", Box::pin(r.records()).await),
        _ = barrier.wait() => {}
    }
    Box::pin(change_evidence(&r, change)).await;
    tokio::join!(barrier.wait(), pass);
    Box::pin(check_dispatch(&r, change)).await;
}

const BUILD: &str = "20261215-101010-abc123";

fn mac_verdict(r: &Rig, change: &str) -> (u64, &'static str, String) {
    let (origin, platform) = if change.starts_with("shared ") {
        (8, "mac")
    } else {
        (7, "macos")
    };
    let key = verdict_key("alpha", origin, platform, &r.head, &r.fx.repos.base, r.rev);
    (origin, platform, key)
}

async fn shared_dispatch(r: &Rig, pr: u64) {
    use sha2::{Digest, Sha256};
    let pair = Sha256::digest(format!(
        "alpha {} {} r{} macos",
        r.head, r.fx.repos.base, r.rev
    ));
    let intent = json!({
        "asked": {"head": r.head, "main": r.fx.repos.base, "recipe": r.rev,
                  "id": BUILD, "builder": "builder", "asks": 1},
        "sent": true, "repo": "alpha", "pr": pr, "name": "mac"
    });
    r.b.state_put(
        &format!("gate.build.{}", hex::encode(&pair[..16])),
        &intent.to_string(),
    )
    .await
    .unwrap();
}

async fn prepare_review(change: &str) -> Box<Rig> {
    let mut r = Box::pin(Rig::new()).await;
    if matches!(change, "review" | "dispatch" | "assignment") {
        r.s.gates.get_mut("alpha").unwrap().reviewer_keys.clear();
        reviewers(&r, "high").await;
        let ask = request(&r).await;
        let mut ready = ask.clone();
        ready.sender = Seat::new("w1").unwrap();
        ready.recipient = r.s.controller.clone();
        ready.kind = NoteKind::Ready;
        ready.review = None;
        r.seat.send(&ready).await.unwrap();
        let seq = r.controller.send(&ask).await.unwrap().seq;
        Box::pin(publish(&r, &ask, seq, Verdict::Clean, "initial")).await;
    } else if matches!(change, "unchanged standard" | "reclassified") {
        r.b.state_put(&crate::authors::key("alpha", 7), "task 42\nfamily gpt\n")
            .await
            .unwrap();
        r.fx.fake
            .set(|s| s.set_labels(42, &["complexity:standard"]));
        r.review(&r.head, SOL).await;
    } else if matches!(change, "effort" | "sol role" | "unchanged final") || change == ASTRA.0 {
        r.receipt(&r.head).await;
    } else {
        approved_first(&mut r).await;
    }
    let shared = change.starts_with("shared ");
    let (origin, _, mac) = mac_verdict(&r, change);
    if shared {
        Box::pin(shared_dispatch(&r, origin)).await;
    }
    if shared
        || matches!(
            change,
            "unchanged" | "unchanged final" | "macos" | "handoff" | "run handoff"
        )
    {
        r.s.gates
            .get_mut("alpha")
            .unwrap()
            .verdicts
            .push("macos".into());
        r.b.verdict_put(
            &mac,
            &format!(
                "{} {} pass {BUILD} builder r{}",
                r.head, r.fx.repos.base, r.rev
            ),
        )
        .await
        .unwrap();
    }
    if change.starts_with("hosted ") || change.starts_with("exempt ") {
        use hgl_ai_config::github::HostedChecks;
        let gate = r.s.gates.get_mut("alpha").unwrap();
        gate.hosted = HostedChecks::Required;
        gate.checks = vec!["build".into()];
        gate.relax_required = vec!["lint".into()];
        gate.relax_optional = vec!["^slow$".into()];
        let path = "^b[.]txt$".to_owned();
        gate.relax_paths = vec![if change == "hosted outside" {
            "^docs/".into()
        } else {
            path.clone()
        }];
        if change.starts_with("exempt ") || matches!(change, "hosted advisory" | "hosted skipped") {
            gate.hosted = HostedChecks::Advisory;
            if change.starts_with("exempt ") || change == "hosted skipped" {
                gate.verdicts_skip_paths = vec![path];
            }
        }
        r.fx.fake.set(|s| {
            s.statuses.insert(
                r.head.clone(),
                vec![
                    json!({"id":1,"context":"build","status":"success"}),
                    json!({"id":2,"context":"lint","status":"success"}),
                ],
            );
        });
    }
    r.ask().await;
    Box::new(r)
}

async fn change_evidence(r: &Rig, change: &str) {
    let (origin, platform, mac) = mac_verdict(r, change);
    if matches!(change, "review" | "dispatch") {
        crate::live_tests::revoke_publisher(&r._hub, change);
    } else if change == "assignment" {
        let seq =
            r.b.read_page(&[Seat::new("r3").unwrap()], 1, 100)
                .await
                .unwrap()
                .0
                .into_iter()
                .find(|n| n.note.kind == NoteKind::Review)
                .unwrap()
                .seq;
        let hgl_ai_bus::Credential::Nkey { seed, .. } = &r.admin else {
            unreachable!()
        };
        let client = async_nats::ConnectOptions::with_nkey(seed.clone())
            .connect(r.b.url())
            .await
            .unwrap();
        let notes = async_nats::jetstream::new(client)
            .get_stream(hgl_ai_proto::STREAM_NOTES)
            .await
            .unwrap();
        let before = r.b.notes_window().await.unwrap();
        assert!(notes.delete_message(seq).await.unwrap());
        assert_eq!(before, r.b.notes_window().await.unwrap());
    } else if change.starts_with("hosted ") {
        r.fx.fake.set(|s| {
            let statuses = s.statuses.get_mut(&r.head).unwrap();
            match change {
                "hosted pass" => {}
                "hosted failed" | "hosted advisory" => statuses[0]["status"] = "failure".into(),
                "hosted missing" => {
                    statuses.remove(0);
                }
                "hosted skipped" => {
                    statuses.pop();
                }
                _ => {
                    if change == "hosted prerequisite" {
                        statuses.pop();
                    }
                    statuses.push(json!({"id":3,"context":"slow","status":"pending"}));
                }
            }
        });
    } else if matches!(
        change,
        "unchanged" | "unchanged final" | "unchanged standard" | "shared pass"
    ) {
        // Control with the same dispatch pause.
    } else if matches!(change, "shared rewrite" | "shared origin") {
        let old = r.b.verdict_get(&mac).await.unwrap().unwrap().value;
        if change == "shared origin" {
            let other = verdict_key("alpha", 9, platform, &r.head, &r.fx.repos.base, r.rev);
            r.b.verdict_put(&other, &old).await.unwrap();
            Box::pin(shared_dispatch(r, 9)).await;
        } else {
            r.b.verdict_put(&mac, &old).await.unwrap();
        }
    } else if change == "reclassified" {
        r.fx.fake.set(|s| s.set_labels(42, &["complexity:complex"]));
    } else if change == "head" {
        r.fx.repos.push_to_pull(7);
    } else if change == "macos" {
        r.b.verdict_put(&mac, &format!("{} {} fail", r.head, r.fx.repos.base))
            .await
            .unwrap();
    } else if matches!(change, "handoff" | "run handoff" | "shared handoff") {
        use hgl_ai_proto::build::{BUILD_VERSION, move_key, reply_seat, run_key};
        let movement = json!({
            "through": 1, "from": "builder", "to": "replacement",
            "job": {
                "v": BUILD_VERSION, "id": BUILD, "repo": "alpha", "issue": origin,
                "head": r.head, "base": r.fx.repos.base, "recipe_rev": r.rev, "verdict": platform,
                "reply_to": reply_seat(BUILD).unwrap(), "requester": "controller"
            }
        });
        if change == "run handoff" {
            r.b.build_put(
                &run_key(BUILD),
                &serde_json::to_vec(&json!({"handoff": movement})).unwrap(),
            )
            .await
            .unwrap();
        } else {
            r.b.state_put(&move_key(BUILD), &movement.to_string())
                .await
                .unwrap();
        }
        assert!(r.lander.build_movement(BUILD).await.unwrap().is_some());
    } else if change == "unrelated" {
        r.b.state_put("unrelated", "updated").await.unwrap();
        let host = r.b.hosts().await.unwrap().pop().unwrap();
        r.b.host_put(&host).await.unwrap();
    } else if change == "rewrite" {
        r.verdict(&r.fx.repos.base, "fail").await;
        r.verdict(&r.fx.repos.base, "pass").await;
    } else if change == "findings" {
        review_round(r, ASTRA, Family::Gpt, Verdict::Findings, "later finding").await;
    } else if change == "global hold" {
        r.b.state_put("hold", "2100-01-01T00:00:00Z").await.unwrap();
    } else if change == "controller host" {
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        let mut controller = host.seats[0].clone();
        controller.seat = r.s.controller.clone();
        host.seats.push(controller);
        r.b.host_put(&host).await.unwrap();
    } else if matches!(change, "recipe" | "exempt recipe") {
        // An exempt change needs no build under the recipe it was read from; a recipe that
        // names its path a release path, activated since, needs the nightly's (hgl-ai#2441).
        let release = if change == "recipe" {
            ""
        } else {
            "[release]\npaths = ['b.txt']\nsteps = ['changed']\n"
        };
        let (_, revision) = hgl_ai_build::store::recipe_put(
            &r.b,
            &format!("repo = 'alpha'\n{release}[[step]]\nname = 'changed'\nrun = 'true'\n"),
            None,
        )
        .await
        .unwrap();
        assert_ne!(revision, r.rev);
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
    } else if change == "effort" || change == "runtime" {
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        if change == "effort" {
            host.seats[1].effort = Some("low".into());
        } else {
            host.seats[0].runtime = hgl_ai_proto::Runtime::Codex;
        }
        r.b.host_put(&host).await.unwrap();
    } else if matches!(change, "neon role" | "sol role") {
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        host.seats[0].role = SeatRole::Implementor;
        r.b.host_put(&host).await.unwrap();
    } else {
        // A coordinator round can add a reviewer to the task ledger
        // without a new note or any change to the author families.
        let tree = serde_json::from_value(json!({
            "host":"lab1", "seat":change, "task":{"repo":"alpha","issue":7},
            "path":"fixture", "families":["gpt"], "created_at":"20261201T000000Z"
        }))
        .unwrap();
        let coord = Bus::connect_with(r.b.url(), hgl_ai_bus::parse_credential(&r.coord).unwrap())
            .await
            .unwrap();
        crate::authors::record_round(&coord, &[], &[tree])
            .await
            .unwrap();
    }
}

async fn check_dispatch(r: &Rig, change: &str) {
    if matches!(
        change,
        "unchanged"
            | "unchanged final"
            | "unchanged standard"
            | "reclassified"
            | "unrelated"
            | "hosted pass"
            | "hosted optional"
            | "hosted advisory"
            | "shared pass"
    ) {
        Box::pin(r.round()).await;
        Box::pin(r.assert_once()).await;
        return;
    }
    assert_eq!(r.fx.repos.main(), r.fx.repos.base, "{change}");
    assert_eq!(r.fx.repos.mirror_main(), r.fx.repos.base);
    assert_eq!(r.fx.fake.merged(7), None);
    assert!(logged(&r.b, 7).await.is_empty());
    assert_eq!(r.records().await[0]["state"], "waiting");
    assert!(r.fx.repos.staged(7).is_some());
    assert_eq!(r.fx.repos.landings(), 0);
    assert!(
        r.b.read_page(&[Seat::broadcast()], 1, 100)
            .await
            .unwrap()
            .0
            .iter()
            .all(|m| m.note.kind != NoteKind::Landed)
    );
}

#[tokio::test]
async fn neon_findings_require_a_new_clean_first_review() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    neon(&r, Verdict::Findings).await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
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
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert_eq!(read.lines[3].status, Status::Holds);
    r.ask().await;
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn neon_approval_does_not_clear_later_astra_findings() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
    review_round(&r, ASTRA, Family::Gpt, Verdict::Findings, "regressions").await;
    let read = report(&r).await;
    assert_eq!(read.lines[3].status, Status::Fails, "{}", read.text());
    assert!(read.lines[3].record.contains(ASTRA.0));
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    assert!(r.fx.repos.staged(7).is_none());
}

#[tokio::test]
async fn neon_still_requires_protection_and_no_hold_or_conflict() {
    let mut r = Rig::new().await;
    approved_first(&mut r).await;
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
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert_eq!(read.lines[5].status, Status::Fails, "{}", read.text());
    r.round().await;
    assert_eq!(repos.main(), conflict);
    assert!(repos.staged(7).is_none());
}

#[tokio::test]
async fn verified_review_requires_exact_recorded_effort() {
    let r = Box::pin(Rig::new()).await;
    r.ask().await;
    let mut final_note = review_note(&r, ASTRA, Family::Gpt, Verdict::Clean, "effort");
    let mut ask = request(&r).await;
    ask.recipient = final_note.sender.clone();
    final_note.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
        owner_approval: None,
        stream: Some(r.b.notes_tail().await.unwrap().0),
        request: r.controller.send(&ask).await.unwrap().seq,
        base: "origin/main".into(),
        main: r.fx.repos.base.clone(),
    }));
    for effort in [None, Some("low")] {
        final_note.receipt_effort = effort.map(str::to_owned);
        let seq = r.b.send(&final_note).await.unwrap().seq;
        let read = report(&r).await;
        assert_eq!(read.lines[1].status, Status::Missing);
        // A stamped effort the live seat does not serve is no stamp proof
        // (r16 review 11749 item 4).
        if effort.is_some() {
            let fact = read.receipts.iter().find(|f| f.seq == seq).unwrap();
            let hgl_ai_proto::review_facts::ProofFact::Refused(why) = &fact.proof else {
                panic!("{:?}", fact.proof);
            };
            assert!(
                why.starts_with("the stamped effort is not the effort of the live seat; "),
                "{why}"
            );
        }
    }
    final_note.receipt_effort = Some("high".into());
    r.seat.send(&final_note).await.unwrap();
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    r.review(&r.head, ASTRA).await;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[1].effort = Some("medium".into());
    r.b.host_put(&host).await.unwrap();
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    host.seats[1].effort = Some("high".into());
    r.b.host_put(&host).await.unwrap();
    r.round().await;
    r.assert_once().await;
}

async fn request(r: &Rig) -> Note {
    request_for(r, "r3").await
}

async fn request_for(r: &Rig, seat: &str) -> Note {
    let mut n = Note::new(
        r.s.controller.clone(),
        Seat::new(seat).unwrap(),
        NoteKind::Review,
        "Review this member",
    );
    n.repo = Some("alpha".into());
    n.issue = 7;
    n.head = Some(r.head.clone());
    crate::routing::stamp_review(&r.b, &r.s, &mut n)
        .await
        .unwrap();
    n
}

async fn publish(r: &Rig, request: &Note, seq: u64, verdict: Verdict, evidence: &str) -> u64 {
    Box::pin(publish_at(
        r,
        request,
        seq,
        verdict,
        evidence,
        &r.fx.repos.base,
    ))
    .await
}

/// [`publish`], reviewing `main`.
async fn publish_at(
    r: &Rig,
    request: &Note,
    seq: u64,
    verdict: Verdict,
    evidence: &str,
    main: &str,
) -> u64 {
    let mut stamp = request.review.clone();
    if let Some(stamp) = &mut stamp {
        stamp.stream = Some(r.b.notes_tail().await.unwrap().0);
    }
    let task = serde_json::from_value(json!({
        "seat": request.recipient, "repo": request.repo, "issue": request.issue,
        "head": request.head, "review": true, "stamp": stamp,
        "seq":seq,"base":"origin/main","main": main, "start": r.head,
        "created_at": request.created_at
    }))
    .unwrap();
    let hosts = r.b.hosts().await.unwrap();
    let reviewer = hosts[0]
        .seats
        .iter()
        .find(|seat| seat.seat == request.recipient)
        .unwrap();
    let note = review_note(
        r,
        (reviewer.seat.as_str(), &reviewer.model),
        reviewer.family,
        verdict,
        evidence,
    );
    let mut body = crate::state::parse_receipt(&note.body).unwrap();
    body.main = main.into();
    body.review_base = request
        .review
        .as_ref()
        .and_then(|stamp| stamp.review_base.clone());
    let draft = serde_json::from_value(json!({
        "kind":"receipt", "to":r.s.coord_seat, "body":serde_json::to_string(&body).unwrap(),
        "from":"r9", "repo":"other","issue":8,"head":r.fx.repos.base
    }))
    .unwrap();
    let sent = hgl_ai_roles::publish_review_fixture(
        &r.seat,
        task,
        reviewer,
        r.s.controller.clone(),
        draft,
    )
    .await
    .unwrap();
    assert!(!sent.duplicate);
    assert_eq!(sent.main.as_deref(), Some(main));
    sent.seq
}

#[tokio::test]
async fn pin_and_authenticated_coordinator_bind_a_real_checkout_and_prior_scope() {
    let mut r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    trust_reviewers(&mut r);
    crate::live_tests::revoke_publisher(&r._hub, "review");
    let connect = async |cred: &str| {
        Bus::connect_with(r.b.url(), hgl_ai_bus::parse_credential(cred).unwrap())
            .await
            .unwrap()
    };
    let coord = connect(&r.coord).await;
    let alternate = connect(&r.alternate_coord).await;
    let hosts = r.b.hosts().await.unwrap();
    let selectable = |bus: &Bus| {
        crate::gate::policy::StageReviewers {
            settings: &r.s,
            hosts: &hosts,
            bus: Some(bus),
            repo: "alpha",
        }
        .eligible(crate::gate::policy::Model::Neon, &Seat::new("r3").unwrap())
    };
    assert!(!selectable(&alternate));
    assert!(!selectable(&r.b));
    assert!(selectable(&coord));
    let mut ask = request(&r).await;
    ask.sender = r.s.coord_seat.clone();
    let wrong = alternate.send(&ask).await.unwrap().seq;
    Box::pin(publish(
        &r,
        &ask,
        wrong,
        Verdict::Clean,
        "wrong coordinator",
    ))
    .await;
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    ask.body.push_str(" authenticated");
    let seq = coord.send(&ask).await.unwrap().seq;
    Box::pin(publish(&r, &ask, seq, Verdict::Clean, "complete")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    let mut next = ask.clone();
    next.head = Some("d".repeat(40));
    crate::routing::stamp_review(&r.b, &r.s, &mut next)
        .await
        .unwrap();
    assert_eq!(
        next.review.as_ref().unwrap().earlier_scope,
        Some((r.fx.repos.base.clone(), None))
    );

    let mut delta = ask.clone();
    delta.review.as_mut().unwrap().review_base = Some("c".repeat(40));
    delta.body.push_str(" delta");
    let id = coord.send(&delta).await.unwrap().seq;
    // A reply claiming full coverage for a delta turn cannot narrow the next prompt.
    Box::pin(publish(&r, &ask, id, Verdict::Clean, "omitted predecessor")).await;
    crate::routing::stamp_review(&r.b, &r.s, &mut next)
        .await
        .unwrap();
    assert_eq!(
        next.review.as_ref().unwrap().earlier.as_ref(),
        Some(&r.head)
    );
    assert!(next.review.as_ref().unwrap().earlier_scope.is_none());
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
}

// Replay the two independent GPT rounds with the fixture's registered
// bridge seats. Neither model nor effort substitutes for publisher authority.
#[tokio::test]
async fn shared_bridge_checks_sol_and_high_astra_against_the_registry() {
    use crate::gate::policy::VerifiedReviews;
    let mut r = Box::pin(Rig::new()).await;
    r.s.gates.get_mut("alpha").unwrap().reviewer_keys.clear();
    let rounds = [
        ("r23", SOL.1, false),
        ("r6", ASTRA.1, false),
        ("r22", SOL.1, true),
        ("r1", ASTRA.1, true),
    ];
    review_host(
        &r.b,
        &rounds.map(|(seat, model, _)| (seat, "reviewer", "gpt", model)),
    )
    .await;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    for seat in &mut host.seats {
        if seat.model == ASTRA.1 {
            seat.effort = Some("high".into());
        }
    }
    r.b.host_put(&host).await.unwrap();
    let mut originals = Vec::new();
    for (seat, model, registered) in rounds {
        let ask = request_for(&r, seat).await;
        let request_seq = r.controller.send(&ask).await.unwrap().seq;
        let seq = Box::pin(publish(&r, &ask, request_seq, Verdict::Clean, model)).await;
        let proof = Box::pin(VerifiedReviews::read(
            &r.lander,
            &r.s,
            "alpha",
            7,
            (&r.head, &r.fx.repos.base),
            [(seq, seat)].into_iter(),
        ))
        .await
        .unwrap();
        assert_eq!(proof.is_some(), registered, "{seat}");
        let read = report(&r).await;
        let status = if registered {
            Status::Holds
        } else {
            Status::Missing
        };
        assert_eq!(read.lines[1].status, status, "{}", read.text());
        if registered {
            originals.push((seq, seat));
        }
    }
    let pair = Box::pin(VerifiedReviews::read(
        &r.lander,
        &r.s,
        "alpha",
        7,
        (&r.head, &r.fx.repos.base),
        originals.into_iter(),
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pair.originals().count(), 2);
}

#[tokio::test]
async fn shared_bridge_lands_the_assigned_original_once_and_keeps_findings_ordered() {
    let mut r = Box::pin(Rig::new()).await;
    r.s.gates.get_mut("alpha").unwrap().reviewer_keys.clear();
    reviewers(&r, "high").await;
    let ask = request(&r).await;
    let request_seq = r.controller.send(&ask).await.unwrap().seq;
    let seq = Box::pin(publish(&r, &ask, request_seq, Verdict::Clean, "initial")).await;
    let source =
        r.b.read_page(&r.s.review_inboxes(), seq, 1)
            .await
            .unwrap()
            .0
            .remove(0);
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains(&format!("r3 (gemini) seq {seq}"))
    );
    Box::pin(publish(
        &r,
        &ask,
        request_seq,
        Verdict::Findings,
        "unresolved",
    ))
    .await;
    let mut copy = source.note.clone();
    copy.recipient = r.s.controller.clone();
    r.b.send_routed_by(
        &r.s.coord_seat,
        &source,
        &copy,
        &format!("coord-routing-{seq}"),
    )
    .await
    .unwrap();
    assert_eq!(report(&r).await.lines[3].status, Status::Fails);
    r.ask().await;
    r.round().await;
    assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    let fresh = Box::pin(publish(&r, &ask, request_seq, Verdict::Clean, "resolved")).await;
    let read = report(&r).await;
    assert!(
        read.lines[1].record.contains(&format!("seq {fresh}")),
        "{}",
        read.text()
    );
    r.round().await;
    r.assert_once().await;
}

#[tokio::test]
async fn shared_bridge_requires_the_prior_member_assignment_and_current_binding() {
    let r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    let ask = request(&r).await;
    for wrong in [
        "missing", "sender", "seat", "repo", "member", "head", "base", "round",
    ] {
        let mut n = ask.clone();
        match wrong {
            "missing" => {}
            "sender" => n.sender = Seat::new("w1").unwrap(),
            "seat" => n.recipient = Seat::new("r4").unwrap(),
            "repo" => n.repo = Some("beta".into()),
            "member" => {
                n.issue = 8;
                n.review.as_mut().unwrap().set = Some(hgl_ai_proto::ReviewSet {
                    id: 1,
                    members: [7, 8]
                        .map(|pr| hgl_ai_proto::SetMember {
                            pr,
                            head: r.head.clone(),
                        })
                        .into(),
                });
            }
            "head" => n.head = Some(r.fx.repos.base.clone()),
            "base" => n.base = Some(r.head.clone()),
            _ => n.review = None,
        }
        let request_seq = if wrong != "missing" {
            r.controller.send(&n).await.unwrap().seq
        } else {
            1
        };
        Box::pin(publish(&r, &ask, request_seq, Verdict::Clean, wrong)).await;
        let read = report(&r).await;
        assert_eq!(
            read.lines[1].status,
            Status::Missing,
            "{wrong}: {}",
            read.text()
        );
    }
    r.controller.send(&ask).await.unwrap();
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    for wrong in [
        "empty statement",
        "role",
        "model",
        "effort",
        "main",
        "delta",
        "verdict",
    ] {
        let mut n = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, wrong);
        let mut receipt = crate::state::parse_receipt(&n.body).unwrap();
        match wrong {
            "empty statement" => {
                n.receipt_identity = None;
                receipt.evidence.clear();
            }
            "role" => n.receipt_identity.as_mut().unwrap().0 = SeatRole::Implementor,
            "model" => n.receipt_identity.as_mut().unwrap().2 = "other".into(),
            "effort" => n.receipt_effort = Some("high".into()),
            "main" => receipt.main = r.head.clone(),
            "delta" => receipt.review_base = Some(r.head.clone()),
            _ => receipt.verdict = Verdict::Findings,
        }
        n.body = serde_json::to_string(&receipt).unwrap();
        r.seat.send(&n).await.unwrap();
        let read = report(&r).await;
        assert_eq!(
            read.lines[1].status,
            Status::Missing,
            "{wrong}: {}",
            read.text()
        );
    }
    let mut delta = ask;
    delta.base = Some("main".into());
    delta.review.as_mut().unwrap().review_base = Some(r.fx.repos.base.clone());
    delta.body = "Review this delta".into();
    let request_seq = r.controller.send(&delta).await.unwrap().seq;
    let seq = Box::pin(publish(
        &r,
        &delta,
        request_seq,
        Verdict::Clean,
        "landed delta",
    ))
    .await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(read.lines[1].record.contains(&format!("seq {seq}")));
    change_evidence(&r, "r3").await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
}

#[tokio::test]
async fn signed_assigned_statements_before_role_stamps_count_at_the_reviewed_revision() {
    use crate::gate::policy::{Rule, VerifiedReviews};
    let r = Box::pin(Rig::new()).await;
    let model = "gpt-6.2-sol";
    review_host(&r.b, &[("r22", "reviewer", "gpt", model)]).await;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[0].effort = Some("medium".into());
    r.b.host_put(&host).await.unwrap();
    for (repo, pr, head, main, evidence) in [
        (
            "hgl-ai",
            2325,
            "de4fe8f075b2328b8851b9fa5af6304f133cefdb",
            "2b121dbc69b407596471773918da8f7428f0c624",
            "109580 / Forge 10506",
        ),
        (
            "hgraph",
            2200,
            "ffa4f4de528d790d6c5fe61f06463f2cabb73cb9",
            "fae704f9a422cc2365caa315de129305724d4c7a",
            "109233 / Forge 10500",
        ),
    ] {
        let mut n = review_note(&r, ("r22", model), Family::Gpt, Verdict::Clean, evidence);
        n.receipt_identity = None;
        n.repo = Some(repo.into());
        n.issue = pr;
        n.head = Some(head.into());
        let mut receipt = crate::state::parse_receipt(&n.body).unwrap();
        receipt.repo = repo.into();
        receipt.pr = pr;
        receipt.head = head.into();
        receipt.main = main.into();
        n.body = serde_json::to_string(&receipt).unwrap();
        let verify = async |revision: &str, seq| {
            VerifiedReviews::read(
                &r.lander,
                &r.s,
                repo,
                pr,
                (head, revision),
                [(seq, "r22")].into_iter(),
            )
            .await
            .unwrap()
        };
        let before = r.seat.send(&n).await.unwrap().seq;
        crate::live_tests::assign_review(&r.controller, &r.s, &mut n).await;
        assert!(verify(main, before).await.is_none());
        n.body.push(' ');
        let seq = r.seat.send(&n).await.unwrap().seq;
        assert!(verify(head, seq).await.is_none());
        let proof = verify(main, seq).await.unwrap();
        let seats = check::Seats::from_hosts(&r.b.hosts().await.unwrap());
        let all = check::read_evidence(&r.lander, &r.s, &seats).await.unwrap();
        let ev = &all[&(repo.into(), pr)];
        let selected = check::clean_at(
            ev,
            head,
            &Default::default(),
            &Default::default(),
            Rule::Verified,
            Some(&proof),
        )
        .unwrap();
        assert_eq!(selected.seq, seq);
        if pr == 2325 {
            // 109605 followed the clean statement on the very same head.
            receipt.reviewer = Seat::new("r6").unwrap();
            receipt.model = ASTRA.1.into();
            receipt.verdict = Verdict::Findings;
            receipt.evidence = "109605 / Forge 10508".into();
            n.sender = receipt.reviewer.clone();
            n.recipient = r.s.coord_seat.clone();
            n.receipt_identity = Some((SeatRole::Reviewer, "gpt".into(), ASTRA.1.into()));
            n.receipt_effort = Some("high".into());
            n.body = serde_json::to_string(&receipt).unwrap();
            r.seat.send(&n).await.unwrap();
            let all = check::read_evidence(&r.lander, &r.s, &seats).await.unwrap();
            assert!(
                check::clean_at(
                    &all[&(repo.into(), pr)],
                    head,
                    &Default::default(),
                    &Default::default(),
                    Rule::Verified,
                    Some(&proof)
                )
                .is_none()
            );
        }
    }
}

async fn confirmed_handoff(r: &Rig, later_finding: bool) {
    review_host(
        &r.b,
        &[
            (SOL.0, "reviewer", "gpt", SOL.1),
            (ASTRA.0, "reviewer", "gpt", ASTRA.1),
            (r.s.controller.as_str(), "controller", "gpt", ASTRA.1),
            ("w1", "implementor", "gpt", SOL.1),
            ("w2", "implementor", "gpt", SOL.1),
        ],
    )
    .await;
    let mut reviewers = r.b.hosts().await.unwrap().pop().unwrap();
    reviewers.seats[0].effort = Some("high".into());
    let mut controller = reviewers.clone();
    controller.host = "handoff".into();
    controller.seats = reviewers.seats.drain(2..4).collect();
    r.b.host_put(&reviewers).await.unwrap();
    r.b.host_put(&controller).await.unwrap();
    let mut ask = request(r).await;
    ask.recipient = Seat::new(SOL.0).unwrap();
    let request = if later_finding {
        r.controller.send(&ask).await.unwrap().seq
    } else {
        ask.sender = r.s.coord_seat.clone();
        let coord = Bus::connect_with(r.b.url(), hgl_ai_bus::parse_credential(&r.coord).unwrap())
            .await
            .unwrap();
        let mut ready = ask.clone();
        ready.sender = Seat::new("w1").unwrap();
        ready.kind = NoteKind::Ready;
        ready.recipient = r.s.coord_seat.clone();
        ready.review = None;
        let source = r.seat.send(&ready).await.unwrap().seq;
        coord
            .send_with_id(&ask, &crate::routing::routed_id(source))
            .await
            .unwrap()
            .seq
    };
    // Signed verdict predating technical stamps, without a statement
    // of completion. Only the authenticated operator handoff can supply it.
    let mut original = review_note(r, SOL, Family::Gpt, Verdict::Clean, "");
    if later_finding {
        original.receipt_identity = None;
    }
    let seq = r.seat.send(&original).await.unwrap().seq;
    let main = &r.fx.repos.base;
    let head = &r.head;
    let tree = git(
        &r.fx.repos.forge,
        &["rev-parse", &format!("{head}^{{tree}}")],
    );
    let mut note = Note::new(
        r.s.controller.clone(),
        Seat::new("operator").unwrap(),
        NoteKind::Note,
        format!(
            "[codex] I confirm these completed assigned independent reviews at the exact live revisions.\n\n- alpha #7 head {head}, main {main}, tree {tree}. r1 typed {request} completed clean {seq}, Forge 42."
        ),
    );
    note.repo = Some("hgl-ai".into());
    note.issue = 2335;
    assert_eq!(report(r).await.lines[1].status, Status::Missing);
    // No unrelated Ready or Receipt from the controller bridge.
    for wrong in [
        "tree",
        "publisher",
        "sender",
        "assignment",
        "main",
        "reviewer",
        "receipt",
    ] {
        let mut bad = note.clone();
        match wrong {
            "tree" => bad.body = bad.body.replace(&tree, head),
            "sender" => bad.sender = r.s.coord_seat.clone(),
            "assignment" => bad.body = bad.body.replace(&format!("typed {request}"), "typed 999"),
            "main" => bad.body = bad.body.replace(main, head),
            "reviewer" => bad.body = bad.body.replace("r1 typed", "r2 typed"),
            "receipt" => bad.body = bad.body.replace(&format!("clean {seq}"), "clean 999"),
            _ => bad.body.push_str(" Wrong publisher."),
        }
        let sender = if wrong == "publisher" {
            &r.seat
        } else {
            &r.controller
        };
        sender.send(&bad).await.unwrap();
        let read = report(r).await;
        assert_eq!(
            read.lines[1].status,
            Status::Missing,
            "{wrong}: {}",
            read.text()
        );
    }
    if later_finding {
        review_round(r, ASTRA, Family::Gpt, Verdict::Findings, "open finding").await;
    }
    let confirmation = r.controller.send(&note).await.unwrap().seq;
    let read = report(r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains(&format!("controller confirmation seq {confirmation}"))
    );
    assert!(
        read.lines[1]
            .record
            .contains(&format!("r1 (gpt) seq {seq}"))
    );
    if later_finding {
        assert_eq!(read.lines[3].status, Status::Fails, "{}", read.text());
    }
    r.ask().await;
    r.round().await;
    if later_finding {
        assert_eq!(r.fx.repos.main(), r.fx.repos.base);
    } else {
        r.assert_once().await;
    }
}

#[tokio::test]
async fn operator_handoff_authenticates_both_controller_records_and_the_original_verdict() {
    let mut r = Box::pin(Rig::new()).await;
    r.s.gates.get_mut("alpha").unwrap().reviewer_keys.clear();
    Box::pin(confirmed_handoff(&r, false)).await;
}

#[tokio::test]
async fn delayed_operator_handoff_cannot_reorder_findings() {
    let r = Box::pin(Rig::new()).await;
    Box::pin(confirmed_handoff(&r, true)).await;
}

#[tokio::test]
async fn same_seat_reassignment_preserves_resolution_without_reusing_credit() {
    let r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    let mut ask = request(&r).await;
    let original = r.controller.send(&ask).await.unwrap().seq;
    let history = async || {
        let hosts = r.b.hosts().await.unwrap();
        let pool = crate::gate::policy::StageReviewers {
            settings: &r.s,
            hosts: &hosts,
            bus: Some(&r.b),
            repo: "alpha",
        };
        forge::test_transport::CURRENT
            .scope(r.fx.fake.clone(), async {
                let gh = crate::exec::GhCli::no_github();
                let forge = forge::for_repo(&gh, &r.s, "alpha").unwrap();
                pool.requests(&r.b, 7, &r.head, &Default::default(), &forge, &mut None)
                    .await
            })
            .await
            .unwrap()
    };
    Box::pin(publish(&r, &ask, original, Verdict::Findings, "objection")).await;
    assert!(history().await.blocked());
    Box::pin(publish(&r, &ask, original, Verdict::Clean, "resolved")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[0].model = "changed".into();
    r.b.host_put(&host).await.unwrap();
    let expired = history().await;
    assert!(!expired.blocked() && expired.clean.is_none());
    ask.body.push_str(" Renew.");
    let replacement = r.controller.send(&ask).await.unwrap().seq;
    assert!(history().await.blocked());
    host.power = hgl_ai_proto::Power::Sleeping {
        since: 1,
        grace_until: 3,
    };
    r.b.host_put(&host).await.unwrap();
    let parked = history().await;
    assert!(!parked.blocked() && parked.clean.is_none());

    // Restoring the original live identity cannot revive the old assignment.
    reviewers(&r, "high").await;
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    assert!(history().await.clean.is_none());
    Box::pin(publish(
        &r,
        &ask,
        replacement,
        Verdict::Findings,
        "new objection",
    ))
    .await;
    Box::pin(publish(&r, &ask, original, Verdict::Clean, "late original")).await;
    assert!(history().await.blocked());
    Box::pin(publish(
        &r,
        &ask,
        replacement,
        Verdict::Clean,
        "fresh proof",
    ))
    .await;
    assert!(!history().await.blocked());
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
}

#[tokio::test]
async fn shared_review_authenticates_both_publishers_and_the_exact_turn() {
    let mut r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    let mut ask = request(&r).await;
    ask.base = Some("main".into());
    // A valid hub user claims the controller envelope on ordinary intake.
    let forged = r.seat.send(&ask).await.unwrap().seq;
    Box::pin(publish(&r, &ask, forged, Verdict::Clean, "wrong assigner")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    ask.body.push_str(" First authorized request.");
    let old = r.controller.send(&ask).await.unwrap().seq;
    ask.body.push_str(" Reassigned.");
    let current = r.controller.send(&ask).await.unwrap().seq;
    Box::pin(publish(&r, &ask, old, Verdict::Clean, "late answer")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    let hosts = r.b.hosts().await.unwrap();
    let pool = crate::gate::policy::StageReviewers {
        settings: &r.s,
        hosts: &hosts,
        bus: Some(&r.b),
        repo: "alpha",
    };
    let authors = Default::default();
    let pending = pool
        .requests(
            &r.b,
            7,
            &r.head,
            &authors,
            &forge::for_repo(&crate::exec::GhCli::no_github(), &r.s, "alpha").unwrap(),
            &mut None,
        )
        .await
        .unwrap();
    assert!(pending.blocked() && pending.clean.is_none());

    for wrong in [
        "generation",
        "publisher",
        "checkout",
        "absent",
        "delta",
        "envelope",
    ] {
        let mut n = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, wrong);
        n.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
            owner_approval: None,
            stream: Some(r.b.notes_tail().await.unwrap().0),
            request: current,
            main: r.fx.repos.base.clone(),
            base: "origin/main".into(),
        }));
        match wrong {
            "generation" => n.receipt_checkout.as_mut().unwrap().stream = Some("1".into()),
            "checkout" => n.receipt_checkout.as_mut().unwrap().main = r.head.clone(),
            "absent" => n.receipt_checkout = None,
            "delta" => {
                let mut body = crate::state::parse_receipt(&n.body).unwrap();
                body.review_base = Some(r.fx.repos.base.clone());
                n.body = serde_json::to_string(&body).unwrap();
            }
            "envelope" => {
                n.issue = 0;
                n.repo = None;
            }
            _ => {}
        }
        let publisher = if wrong == "publisher" { &r.b } else { &r.seat };
        publisher.send(&n).await.unwrap();
        let read = report(&r).await;
        assert_eq!(
            read.lines[1].status,
            Status::Missing,
            "{wrong}: {}",
            read.text()
        );
    }
    Box::pin(publish(&r, &ask, current, Verdict::Clean, "named base")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    let done = pool
        .requests(
            &r.b,
            7,
            &r.head,
            &authors,
            &forge::for_repo(&crate::exec::GhCli::no_github(), &r.s, "alpha").unwrap(),
            &mut None,
        )
        .await
        .unwrap();
    assert!(!done.blocked() && done.clean.is_some());
    let mut other = hosts[0].clone();
    other.host = "elsewhere".into();
    r.b.host_put(&other).await.unwrap();
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
    other.seats.clear();
    r.b.host_put(&other).await.unwrap();
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    r.s.review_publishers = Default::default();
    assert_eq!(report(&r).await.lines[1].status, Status::Missing);
}

#[tokio::test]
async fn authenticated_controller_inbox_keeps_the_body_only_task_binding() {
    let mut r = Box::pin(Rig::new()).await;
    reviewers(&r, "high").await;
    trust_reviewers(&mut r);
    let mut n = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "direct");
    n.issue = 0;
    n.repo = None;
    r.seat.send(&n).await.unwrap();
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
}

// Operator acceptance 111407. Replay the two legacy answers at the original
// compiler revision. Only the substituted pair belongs to this rig's bridge.
#[tokio::test]
async fn shared_bridge_compiler_final_after_sol() {
    use crate::gate::policy::{Rule, VerifiedReviews};

    let repo = "hgl-compiler";
    let head = "7cf5d282490a7d7395a6872a2d19b91ba9ebc301";
    let main = "068fc650448a56d5ccc666c346ea43be4436c636";
    for (sol, astra, registered) in [("r23", "r6", false), ("r22", "r1", true)] {
        let r = Box::pin(Rig::new()).await;
        review_host(
            &r.b,
            &[
                (sol, "reviewer", "gpt", SOL.1),
                (astra, "reviewer", "gpt", ASTRA.1),
            ],
        )
        .await;
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        host.seats[0].effort = Some("medium".into());
        host.seats[1].effort = Some("high".into());
        r.b.host_put(&host).await.unwrap();
        let seats = check::Seats::from_hosts(&[host]);
        let mut candidates = Vec::new();
        for (seat, model, evidence, verdict) in [
            (sol, SOL.1, "110688 / Forge 10569", Verdict::Clean),
            (
                astra,
                ASTRA.1,
                "110691 / 110704 / Forge 10570",
                Verdict::Clean,
            ),
            (astra, ASTRA.1, "later finding", Verdict::Findings),
        ] {
            let mut n = review_note(&r, (seat, model), Family::Gpt, verdict, evidence);
            n.receipt_identity = None;
            n.repo = Some(repo.into());
            n.issue = 1849;
            n.head = Some(head.into());
            let mut receipt = crate::state::parse_receipt(&n.body).unwrap();
            receipt.repo = repo.into();
            receipt.pr = n.issue;
            receipt.head = head.into();
            receipt.main = main.into();
            n.body = serde_json::to_string(&receipt).unwrap();
            crate::live_tests::assign_review(&r.controller, &r.s, &mut n).await;
            let seq = r.seat.send(&n).await.unwrap().seq;
            if verdict == Verdict::Clean {
                candidates.push((seq, seat));
            }
            let proof = VerifiedReviews::read(
                &r.lander,
                &r.s,
                repo,
                n.issue,
                (head, main),
                candidates.iter().copied(),
            )
            .await
            .unwrap();
            assert_eq!(proof.is_some(), registered, "{seat} {evidence}");
            let all = check::read_evidence(&r.lander, &r.s, &seats).await.unwrap();
            let selected = check::clean_at(
                &all[&(repo.into(), n.issue)],
                head,
                &Default::default(),
                &Default::default(),
                Rule::Verified,
                proof.as_ref(),
            );
            assert_eq!(
                selected.map(|review| review.seq),
                (registered && verdict == Verdict::Clean).then_some(seq),
                "{seat} {evidence}"
            );
        }
    }
}

#[tokio::test]
async fn shared_bridge_receipt_event_requires_original_publisher_and_prior_decision() {
    let r = Box::pin(Rig::with_accounts(true)).await;
    for case in [
        "original",
        "foreign",
        "duplicate",
        "restored",
        "different",
        "unsigned",
    ] {
        let mut note = review_note(&r, SOL, Family::Gpt, Verdict::Clean, case);
        crate::live_tests::assign_review(&r.controller, &r.s, &mut note).await;
        note.receipt_checkout.as_mut().unwrap().owner_approval = Some(17);
        let mut sent = r.seat.send(&note).await.unwrap();
        let source = r
            .lander
            .retained_note_on(&note.subject(), sent.seq, &note.msg_id())
            .await
            .unwrap()
            .unwrap();
        let cutoff = source.published_at.unwrap();
        assert_eq!(
            r.lander.confirmed_owner_approval(&source).await.unwrap(),
            None
        );
        if case == "unsigned" {
            let mut event = hgl_ai_proto::Event::for_note(&note).unwrap();
            event.note = Some(hgl_ai_proto::EventNoteRef {
                seq: sent.seq,
                kind: note.kind,
                from: note.sender.clone(),
            });
            r.seat.publish_hub_event(&event).await.unwrap();
        } else {
            if case == "duplicate" {
                sent = r.seat.send(&note).await.unwrap();
                assert!(sent.duplicate);
            }
            let after = match case {
                "restored" => (17, cutoff),
                "different" => (18, cutoff - 1),
                _ => (17, cutoff - 1),
            };
            let publisher = if case == "foreign" { &r.b } else { &r.seat };
            Box::pin(publisher.publish_receipt_event(&note, sent, Some(after)))
                .await
                .unwrap();
        }
        assert_eq!(
            r.lander.confirmed_owner_approval(&source).await.unwrap(),
            (case == "original").then_some(17),
            "{case}"
        );
    }
}
