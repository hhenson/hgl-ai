//! One fact record for each original at the head, for every author
//! (hgl-ai#2588; hgl-ai#2526 comment 90732, section 3). The rule is unchanged:
//! GPT-only work takes `sender`, `key` or `bridge` at the current main; every
//! other author takes any proof at any main.
use super::*;
use hgl_ai_proto::review_facts::{Carry, MainFact, Proof, ProofFact};

/// The registered bridge seat r3 (Neon, Agy) with no pinned key.
async fn shared(r: &mut Rig) {
    r.s.gates.get_mut("alpha").unwrap().reviewer_keys.clear();
    reviewers(r, "high").await;
}

/// One signed controller request and r3's shared-bridge receipt, reviewing `main`.
async fn round_at(r: &Rig, main: &str, evidence: &str) -> u64 {
    let mut ask = request(r).await;
    ask.body.push_str(&format!(" ({evidence})"));
    let seq = r.controller.send(&ask).await.unwrap().seq;
    Box::pin(publish_at(r, &ask, seq, Verdict::Clean, evidence, main)).await
}

/// Replace the bound ledger's author families.
async fn authored_by(r: &Rig, family: Family) {
    let key = crate::authors::key("alpha", 7);
    let entry = r.b.state_get(&key).await.unwrap().unwrap();
    let ledger: String = entry
        .value
        .lines()
        .filter(|line| !line.starts_with("family "))
        .map(|line| format!("{line}\n"))
        .chain([format!("family {family}\n")])
        .collect();
    r.b.state_update(&key, &ledger, entry.revision)
        .await
        .unwrap();
}

fn stamp(cause: &str) -> ProofFact {
    ProofFact::Proven {
        kind: Proof::Stamp,
        note: Some(cause.into()),
    }
}

const BRIDGE: ProofFact = ProofFact::Proven {
    kind: Proof::Bridge,
    note: None,
};

// The #2443 and #2513 pair: one receipt from one seat gives the same fact
// record on a GPT-authored and on a Claude-authored pull request. Only the
// unchanged rule differs. With no review registry the record is `stamp`, and
// item 2 of GPT-only work says why (#2513 as it stands today).
#[tokio::test]
async fn one_receipt_gives_one_fact_record_for_every_author() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    for (registry, proof) in [
        (true, BRIDGE),
        (false, stamp("no review registry configured")),
    ] {
        if !registry {
            r.s.review_publishers = Default::default();
        }
        authored_by(&r, Family::Gpt).await;
        let gpt = report(&r).await;
        authored_by(&r, Family::Claude).await;
        let claude = report(&r).await;
        assert_eq!(gpt.receipts, claude.receipts, "{registry}");
        let [fact] = gpt.receipts.as_slice() else {
            panic!("{}", gpt.text());
        };
        assert_eq!(
            (fact.seq, fact.seat.as_str(), fact.family.as_str()),
            (seq, "r3", "gemini")
        );
        assert_eq!(fact.model, MODEL);
        assert_eq!(fact.runtime.known(), Ok(&"agy".to_owned()));
        assert_eq!(fact.verdict, "clean");
        assert_eq!(fact.proof, proof, "{registry}");
        assert_eq!(fact.main, MainFact::Current);
        assert_eq!(fact.carry, Carry::Exact);
        assert_eq!(claude.lines[1].status, Status::Holds, "{}", claude.text());
        if registry {
            assert_eq!(gpt.lines[1].status, Status::Holds, "{}", gpt.text());
        } else {
            assert_eq!(gpt.lines[1].status, Status::Missing, "{}", gpt.text());
            assert!(
                gpt.lines[1].record.ends_with(&format!(
                    "; refused: seq {seq} (r3): proof stamp (no review registry configured)"
                )),
                "{}",
                gpt.text()
            );
        }
    }
}

// hgl-ai#2917: the controller's bridge and the reviewer's bridge share a
// configured host but sign with their own registered keys. Placement alone
// expects the other bridge's signature on the controller's request.
#[tokio::test]
async fn a_controller_sharing_a_host_signs_with_its_own_registered_user() {
    use hgl_ai_install::users::{Registry, Role};
    let refused =
        || stamp("the review request signature does not match the registry key of controller");
    for own in [true, false] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let mut ask = request(&r).await;
        ask.body.push_str(" (shared host)");
        let signer = if own { &*r.controller } else { &r.seat };
        let seq = signer.send(&ask).await.unwrap().seq;
        let main = r.fx.repos.base.clone();
        Box::pin(publish_at(&r, &ask, seq, Verdict::Clean, "neon", &main)).await;

        let mut users = Registry::default();
        for (name, bus) in [("review", &r.seat), ("desk", &*r.controller)] {
            users
                .register(name, Role::Seat, &bus.nkey_public().unwrap(), false)
                .unwrap();
        }
        let expect = [
            (None, if own { refused() } else { BRIDGE }),
            (Some("desk"), if own { BRIDGE } else { refused() }),
            (
                Some("absent"),
                stamp(
                    "no publisher authority for controller (no unique, unrevoked registry user for the review controller)",
                ),
            ),
        ];
        for (user, proof) in expect {
            let seats = ["r3", r.s.controller.clone().as_str()].map(str::to_owned);
            crate::live_tests::review_registry_as(
                &r._hub,
                &users,
                &mut r.s,
                &seats.each_ref().map(String::as_str),
                user,
            );
            let read = report(&r).await;
            let [fact] = read.receipts.as_slice() else {
                panic!("{}", read.text());
            };
            assert_eq!(fact.proof, proof, "own {own}, user {user:?}");
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..12]
}

/// A main commit that changes `file`, as someone else's landing.
fn land_on_main(r: &Rig, file: &str, text: &str) -> String {
    let repos = &r.fx.repos;
    let moved = repos.pull_with(9, file, text);
    git(
        &repos.work,
        &[
            "push",
            "-q",
            repos.forge.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    moved
}

/// Item 2 of GPT-only and Claude-authored work once main has moved: the
/// fact names how main relates to the reviewed one, and only GPT-only work
/// refuses an earlier main.
async fn after_move(r: &Rig, seq: u64, main: MainFact) {
    authored_by(r, Family::Claude).await;
    let claude = report(r).await;
    assert_eq!(claude.lines[1].status, Status::Holds, "{}", claude.text());
    authored_by(r, Family::Gpt).await;
    let gpt = report(r).await;
    assert_eq!(gpt.receipts, claude.receipts);
    assert_eq!(gpt.receipts.len(), 1, "{}", gpt.text());
    assert_eq!(gpt.receipts[0].proof, BRIDGE);
    assert_eq!(gpt.receipts[0].main, main);
    assert_eq!(gpt.lines[1].status, Status::Missing, "{}", gpt.text());
    let why = match &main {
        MainFact::Disjoint => "main moved since the review (disjoint)".to_owned(),
        MainFact::NotCarried(why) => why.clone(),
        MainFact::Current => unreachable!(),
    };
    assert!(
        gpt.lines[1]
            .record
            .contains(&format!("seq {seq} (r3): proof bridge; {why}")),
        "{}",
        gpt.text()
    );
}

fn not_carried(reviewed: &str, why: &str) -> MainFact {
    MainFact::NotCarried(format!(
        "reviewed main {} and main has moved; not carried: {why}",
        short(reviewed)
    ))
}

// `disjoint`: main's changes since the reviewed main touch no file of the
// head, no global path, no shared commit and no renamed path. Main moving
// into the head's file or a global path is not carried.
#[tokio::test]
async fn main_moving_apart_is_disjoint_and_into_a_head_file_or_global_path_is_not() {
    for moved in ["apart", "global", "head file"] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let base = r.fx.repos.base.clone();
        let seq = Box::pin(round_at(&r, &base, "neon")).await;
        assert_eq!(report(&r).await.lines[1].status, Status::Holds);
        let main = match moved {
            "apart" => {
                r.fx.repos.advance_main();
                MainFact::Disjoint
            }
            "global" => {
                r.s.global_paths = vec!["other".into()];
                r.fx.repos.advance_main();
                not_carried(&base, "main changed other.txt")
            }
            _ => {
                // The same text: no conflict, but still a change to the head's file.
                land_on_main(&r, "b.txt", "7\n");
                not_carried(&base, "main changed b.txt")
            }
        };
        Box::pin(after_move(&r, seq, main)).await;
    }
}

// Main takes a commit the head also holds, then reverts it. Main's endpoints
// show no change, yet the merge drops the reviewed change: not carried.
#[tokio::test]
async fn main_taking_and_reverting_a_head_commit_is_not_disjoint() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let base = r.fx.repos.base.clone();
    let (work, forge) = (&r.fx.repos.work, r.fx.repos.forge.to_str().unwrap());
    git(work, &["checkout", "-q", "--detach", &base]);
    std::fs::write(work.join("shared.txt"), "taken\n").unwrap();
    git(work, &["add", "."]);
    git(work, &["commit", "-q", "-m", "taken by main later"]);
    let taken = git(work, &["rev-parse", "HEAD"]);
    git(work, &["fetch", "-q", forge, &r.head]);
    git(work, &["checkout", "-q", "--detach", &r.head]);
    git(work, &["merge", "-q", "--no-edit", &taken]);
    r.head = git(work, &["rev-parse", "HEAD"]);
    git(
        work,
        &[
            "push",
            "-q",
            "-f",
            forge,
            &format!("{}:refs/pull/7/head", r.head),
        ],
    );
    let seq = Box::pin(round_at(&r, &base, "neon")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    git(work, &["checkout", "-q", "--detach", &taken]);
    git(work, &["revert", "--no-edit", &taken]);
    let main = git(work, &["rev-parse", "HEAD"]);
    git(
        work,
        &["push", "-q", forge, &format!("{main}:refs/heads/main")],
    );
    // The endpoint diff alone would call it disjoint.
    assert_eq!(git(work, &["diff", "--name-only", &base, &main]), "");
    let main = not_carried(&base, "the head holds commits main took since the review");
    Box::pin(after_move(&r, seq, main)).await;
}

// The reviewed main renamed a file the head edits; a later main edits the
// renamed file. The commit ranges match and the endpoint paths differ, yet
// both merges carry the head's edit into the renamed file: not carried.
#[tokio::test]
async fn main_renaming_a_head_file_is_not_disjoint() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let (work, forge) = (&r.fx.repos.work, r.fx.repos.forge.to_str().unwrap());
    let lines = |edit: Option<(usize, &str)>| {
        (1..=30)
            .map(|n| match edit {
                Some((at, text)) if at == n => format!("{text}\n"),
                _ => format!("line {n}\n"),
            })
            .collect::<String>()
    };
    let commit = |file: &str, text: &str, message: &str| {
        std::fs::write(work.join(file), text).unwrap();
        git(work, &["add", "-A"]);
        git(work, &["commit", "-q", "-m", message]);
        git(work, &["rev-parse", "HEAD"])
    };
    git(work, &["checkout", "-q", "--detach", &r.fx.repos.base]);
    let start = commit("big.txt", &lines(None), "big file");
    git(
        work,
        &["push", "-q", forge, &format!("{start}:refs/heads/main")],
    );
    r.head = commit(
        "big.txt",
        &lines(Some((25, "head edit"))),
        "head edits line 25",
    );
    git(
        work,
        &[
            "push",
            "-q",
            "-f",
            forge,
            &format!("{}:refs/pull/7/head", r.head),
        ],
    );
    git(work, &["checkout", "-q", "--detach", &start]);
    git(work, &["mv", "big.txt", "moved.txt"]);
    git(work, &["commit", "-q", "-m", "rename"]);
    let reviewed = git(work, &["rev-parse", "HEAD"]);
    git(
        work,
        &["push", "-q", forge, &format!("{reviewed}:refs/heads/main")],
    );
    let seq = Box::pin(round_at(&r, &reviewed, "neon")).await;
    assert_eq!(report(&r).await.lines[1].status, Status::Holds);
    let main = commit(
        "moved.txt",
        &lines(Some((1, "main edit"))),
        "main edits line 1",
    );
    git(
        work,
        &["push", "-q", forge, &format!("{main}:refs/heads/main")],
    );
    // Without rename mapping the endpoint paths are disjoint.
    assert_eq!(
        git(work, &["diff", "--name-only", &reviewed, &main]),
        "moved.txt"
    );
    let main = not_carried(&reviewed, "main moved or removed big.txt");
    Box::pin(after_move(&r, seq, main)).await;
}

/// The retained original at `seq`.
async fn original(r: &Rig, seq: u64) -> Note {
    let (notes, _) = r.b.read_page(&r.s.review_inboxes(), seq, 1).await.unwrap();
    notes[0].note.clone()
}

// The coordinator's routing copy of an original gives no second record; a
// copy that differs from its retained source is refused.
#[tokio::test]
async fn a_routing_copy_gives_one_record_and_a_conflicting_copy_is_refused() {
    // No conflict, a delta copy, a copy naming an author seat of the change,
    // and a copy whose body is unchanged but whose stamp names another model.
    for conflict in 0..4 {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
        let mut copy = original(&r, seq).await;
        copy.recipient = r.s.coord_seat.clone();
        let mut body = crate::state::parse_receipt(&copy.body).unwrap();
        match conflict {
            0 => {}
            1 => body.review_base = Some(r.fx.repos.base.clone()),
            2 => {
                // A bound copy: its sender is the reviewer it names.
                body.reviewer = Seat::new("r9").unwrap();
                copy.sender = body.reviewer.clone();
                let key = crate::authors::key("alpha", 7);
                let entry = r.b.state_get(&key).await.unwrap().unwrap();
                let ledger = format!("{}seat r9\n", entry.value);
                r.b.state_update(&key, &ledger, entry.revision)
                    .await
                    .unwrap();
            }
            _ => {
                copy.receipt_identity =
                    Some((SeatRole::Reviewer, "gemini".into(), "other-model".into()));
            }
        }
        copy.body = serde_json::to_string(&body).unwrap();
        r.b.send_with_id(&copy, &format!("coord-routing-{seq}"))
            .await
            .unwrap();
        let read = report(&r).await;
        let [fact] = read.receipts.as_slice() else {
            panic!("{conflict}: {:?}", read.receipts);
        };
        // Every field, the authorship and the proof are the retained source's.
        assert_eq!((fact.seq, fact.seat.as_str()), (seq, "r3"));
        assert_eq!(fact.carry, Carry::Exact, "taken from the source");
        assert_eq!(fact.proof, BRIDGE, "{conflict}");
        // The gate keeps the first eligible delivery of the source and
        // credits it; item 2 decides the same source.
        let seen = crate::gate::receipts(&r.lander, &r.s, "alpha", 7)
            .await
            .unwrap();
        let gate = crate::gate::policy::VerifiedReviews::read(
            &r.lander,
            &r.s,
            "alpha",
            7,
            (&r.head, &r.fx.repos.base),
            crate::gate::clean_at_head(&seen, &r.head),
        )
        .await
        .unwrap();
        let credited: Vec<_> = gate.iter().flat_map(|v| v.originals()).collect();
        assert_eq!(credited.len(), 1, "{conflict}");
        assert_eq!(credited[0].reviewer.as_str(), "r3");
        let item = &read.lines[1];
        assert_eq!(item.status, Status::Holds, "{conflict}: {}", read.text());
        assert!(
            !item.record.contains(&format!(": seq {seq} (r3)"))
                && !item.record.contains(&format!("; seq {seq} (r3)")),
            "the credited source is not refused: {}",
            read.text()
        );
        if conflict == 0 {
            assert!(!item.record.contains("refused"), "{}", read.text());
            continue;
        }
        // The copy is rejected on its own, by its own delivery.
        let seat = if conflict == 2 { "r9" } else { "r3" };
        assert!(
            item.record
                .contains(&format!("copy of seq {seq} ({seat}): ")),
            "{conflict}: {}",
            read.text()
        );
        assert!(!item.record.contains("author seat"), "{}", read.text());
    }
}

// `stamp` needs the bridge's stamp and the live seat record to agree. A
// changed live model or a legacy receipt is refused with its cause, and no
// runtime is credited to a seat that no longer serves the original's model.
// Every other author's rule still takes them as on main.
#[tokio::test]
async fn stamp_needs_the_stamp_and_live_seat_to_agree() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    r.s.review_publishers = Default::default();
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    assert_eq!(
        report(&r).await.receipts[0].proof,
        stamp("no review registry configured")
    );
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[0].model = "gemini-4-carbon".into();
    r.b.host_put(&host).await.unwrap();
    let read = report(&r).await;
    let fact = &read.receipts[0];
    assert_eq!(fact.seq, seq);
    let ProofFact::Refused(why) = &fact.proof else {
        panic!("{fact:?}");
    };
    assert!(
        why.starts_with("the live seat record does not match the stamp; "),
        "{why}"
    );
    assert!(fact.runtime.known().is_err(), "{:?}", fact.runtime);
    // The fold refuses an unsigned stamp too; item 2 names that apart.
    assert!(
        read.lines[1]
            .record
            .contains("no live seat record of a reviewer of the receipt family and model"),
        "{}",
        read.text()
    );

    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let mut legacy = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "legacy");
    legacy.receipt_identity = None;
    let seq = r.seat.send(&legacy).await.unwrap().seq;
    authored_by(&r, Family::Claude).await;
    let read = report(&r).await;
    assert_eq!(read.lines[1].status, Status::Holds, "{}", read.text());
    let fact = read.receipts.iter().find(|f| f.seq == seq).unwrap();
    let ProofFact::Refused(why) = &fact.proof else {
        panic!("{fact:?}");
    };
    assert!(why.starts_with("no stamp (a legacy receipt); "), "{why}");

    // A stamp that does not say what its receipt says is no stamp proof, of
    // a clean or of a finding; each keeps its recorded verdict.
    for verdict in [Verdict::Clean, Verdict::Findings] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let mut conflicting = review_note(&r, ("r3", MODEL), Family::Gemini, verdict, "stamp");
        conflicting.receipt_identity =
            Some((SeatRole::Reviewer, "gemini".into(), "other-model".into()));
        let seq = r.seat.send(&conflicting).await.unwrap().seq;
        authored_by(&r, Family::Claude).await;
        let read = report(&r).await;
        let fact = read.receipts.iter().find(|f| f.seq == seq).unwrap();
        assert_eq!(fact.verdict, verdict.as_str());
        let ProofFact::Refused(why) = &fact.proof else {
            panic!("{fact:?}");
        };
        assert!(
            why.starts_with("the stamp is not on the original of this pull request and head; "),
            "{why}"
        );
    }
}

// An unknown author task or an unread main leaves the decision missing, not
// the records: each original keeps its record and the unknown input's reason.
#[tokio::test]
async fn an_unknown_author_task_keeps_each_record() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    let key = crate::authors::key("alpha", 7);
    let entry = r.b.state_get(&key).await.unwrap().unwrap();
    let ledger: String = entry
        .value
        .lines()
        .filter(|line| !line.starts_with("task "))
        .map(|line| format!("{line}\n"))
        .collect();
    r.b.state_update(&key, &ledger, entry.revision)
        .await
        .unwrap();
    let read = report(&r).await;
    assert!(
        read.text().contains(crate::authors::TASK_UNKNOWN),
        "{}",
        read.text()
    );
    assert_ne!(read.lines[1].status, Status::Holds, "{}", read.text());
    let [fact] = read.receipts.as_slice() else {
        panic!("{}", read.text());
    };
    assert_eq!((fact.seq, fact.proof.clone()), (seq, BRIDGE));
}

// Each original at the head has a record before eligibility: a contributor's
// clean original keeps its proof and item 2 refuses it by name; a later
// finding keeps its verdict and its own proof, and blocks.
#[tokio::test]
async fn contributor_and_finding_originals_keep_their_records() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let clean = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    let ask = request(&r).await;
    let at = r.controller.send(&ask).await.unwrap().seq;
    let finding = Box::pin(publish(&r, &ask, at, Verdict::Findings, "finding")).await;
    let read = report(&r).await;
    let verdicts: Vec<_> = read
        .receipts
        .iter()
        .map(|f| (f.seq, f.verdict.as_str()))
        .collect();
    assert_eq!(verdicts, [(clean, "clean"), (finding, "findings")]);
    assert_eq!(
        read.receipts[1].proof, BRIDGE,
        "authenticated, not credited"
    );
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());

    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    let key = crate::authors::key("alpha", 7);
    let entry = r.b.state_get(&key).await.unwrap().unwrap();
    r.b.state_update(&key, &format!("{}seat r3\n", entry.value), entry.revision)
        .await
        .unwrap();
    let why = "the reviewer is an author seat of this change";
    let read = report(&r).await;
    assert_eq!(read.receipts[0].seq, seq);
    assert_eq!(read.receipts[0].proof, BRIDGE, "eligibility is not proof");
    assert_eq!(read.lines[1].status, Status::Missing, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains(&format!("seq {seq} (r3): {why}")),
        "{}",
        read.text()
    );
}

/// The routing copy of the original at `seq`, rewritten by `change`.
async fn copy_of(
    r: &Rig,
    seq: u64,
    change: impl FnOnce(&mut Note, &mut hgl_ai_proto::ReviewReceipt),
) {
    let mut copy = original(r, seq).await;
    copy.recipient = r.s.coord_seat.clone();
    let mut body = crate::state::parse_receipt(&copy.body).unwrap();
    change(&mut copy, &mut body);
    copy.body = serde_json::to_string(&body).unwrap();
    r.b.send_with_id(&copy, &format!("coord-routing-{seq}"))
        .await
        .unwrap();
}

/// The delivery the gate keeps for `seq`: its sender and verdict.
async fn gate_keeps(r: &Rig, seq: u64) -> (String, Verdict) {
    let seen = crate::gate::receipts(&r.lander, &r.s, "alpha", 7)
        .await
        .unwrap();
    let kept: Vec<_> = seen.iter().filter(|s| s.source_seq == seq).collect();
    let [kept] = kept.as_slice() else {
        panic!("{seen:?}");
    };
    (kept.sender.clone(), kept.receipt.verdict)
}

// On every author's rule, a source's first eligible delivery decides, as in
// the gate; a conflicting copy decides nothing and is named on its own. With
// live Gemini reviewers r3 and r9 on Claude-authored work: a contributor's
// original is not replaced by a copy naming r9, and a finding is not
// answered by a clean copy of itself.
#[tokio::test]
async fn a_conflicting_copy_never_replaces_its_source_in_the_decision() {
    for finding in [false, true] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        let mut r9 = host.seats[0].clone();
        r9.seat = Seat::new("r9").unwrap();
        host.seats.push(r9);
        r.b.host_put(&host).await.unwrap();
        let seq = if finding {
            let ask = request(&r).await;
            let at = r.controller.send(&ask).await.unwrap().seq;
            Box::pin(publish(&r, &ask, at, Verdict::Findings, "finding")).await
        } else {
            Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await
        };
        copy_of(&r, seq, |copy, body| {
            if finding {
                body.verdict = Verdict::Clean;
            } else {
                body.reviewer = Seat::new("r9").unwrap();
                copy.sender = body.reviewer.clone();
            }
        })
        .await;
        authored_by(&r, Family::Claude).await;
        if !finding {
            let key = crate::authors::key("alpha", 7);
            let entry = r.b.state_get(&key).await.unwrap().unwrap();
            r.b.state_update(&key, &format!("{}seat r3\n", entry.value), entry.revision)
                .await
                .unwrap();
        }
        let verdict = if finding {
            Verdict::Findings
        } else {
            Verdict::Clean
        };
        assert_eq!(gate_keeps(&r, seq).await, ("r3".to_owned(), verdict));
        let read = report(&r).await;
        let text = read.text();
        // No credit from the copy: the contributor's clean or the finding
        // stands, as the gate keeps it.
        assert_ne!(read.lines[1].status, Status::Holds, "{finding}: {text}");
        if finding {
            // Item 4: the finding is not answered without a later clean.
            assert_ne!(read.lines[3].status, Status::Holds, "{text}");
        }
        let copy = if finding { "r3" } else { "r9" };
        assert!(
            read.lines[1].record.contains(&format!(
                "copy of seq {seq} ({copy}): it does not match its original"
            )),
            "{finding}: {text}"
        );
        let [fact] = read.receipts.as_slice() else {
            panic!("{finding}: {text}");
        };
        assert_eq!(
            (fact.seat.as_str(), fact.verdict.as_str()),
            ("r3", verdict.as_str())
        );
    }
}

// A source claims its sequence across every pull request, as in the gate: a
// copy of another pull request's original, renamed to this one, is no
// receipt here.
#[tokio::test]
async fn a_copy_renamed_to_another_pull_request_is_no_receipt_there() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let mut other = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "on #8");
    let mut body = crate::state::parse_receipt(&other.body).unwrap();
    body.pr = 8;
    other.body = serde_json::to_string(&body).unwrap();
    other.issue = 8;
    let seq = r.seat.send(&other).await.unwrap().seq;
    copy_of(&r, seq, |copy, body| {
        copy.issue = 7;
        body.pr = 7;
    })
    .await;
    authored_by(&r, Family::Claude).await;
    let seen = crate::gate::receipts(&r.lander, &r.s, "alpha", 7)
        .await
        .unwrap();
    assert!(seen.iter().all(|s| s.source_seq != seq), "{seen:?}");
    let read = report(&r).await;
    assert_ne!(read.lines[1].status, Status::Holds, "{}", read.text());
    // No record of #8's original on #7: the copy is rejected on its own.
    assert!(
        read.receipts.iter().all(|f| f.seq != seq),
        "{:?}",
        read.receipts
    );
    assert!(
        read.lines[1].record.contains(&format!(
            "copy of seq {seq} (r3): its original is not a review of this pull request and head"
        )),
        "{}",
        read.text()
    );
}

// A copy naming another seat never rewrites what the source's own reviewer
// recorded: a `stamp` original keeps its proof (r3 review 11696 item 1).
#[tokio::test]
async fn a_copy_naming_another_seat_keeps_the_stamp_of_its_source() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    r.s.review_publishers = Default::default();
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    copy_of(&r, seq, |copy, body| {
        body.reviewer = Seat::new("r9").unwrap();
        copy.sender = body.reviewer.clone();
    })
    .await;
    authored_by(&r, Family::Claude).await;
    let read = report(&r).await;
    let [fact] = read.receipts.as_slice() else {
        panic!("{}", read.text());
    };
    assert_eq!(
        fact.proof,
        stamp("no review registry configured"),
        "{}",
        read.text()
    );
    assert!(
        read.lines[1]
            .record
            .contains(&format!("copy of seq {seq} (r9): ")),
        "{}",
        read.text()
    );
}

// A routing copy is never a receipt: of a sequence that holds no review, it
// gives no record and decides nothing, as a finding or as a clean, in the
// land check and in the gate (r3 review 11696 item 2; r29 review 11732
// item 1).
#[tokio::test]
async fn a_copy_of_a_sequence_without_a_review_gives_no_record() {
    for verdict in [Verdict::Findings, Verdict::Clean] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        let finding = verdict == Verdict::Findings;
        // A finding copy beside a clean original; a clean copy alone.
        let clean = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
        // A sequence that holds a plain note, not a review.
        let plain = Note::new(
            Seat::new("w1").unwrap(),
            r.s.controller.clone(),
            NoteKind::Note,
            "a plain note",
        );
        let bare = r.b.send(&plain).await.unwrap().seq;
        let mut copy = original(&r, clean).await;
        copy.recipient = r.s.coord_seat.clone();
        let mut body = crate::state::parse_receipt(&copy.body).unwrap();
        body.verdict = verdict;
        if !finding {
            // An independent live reviewer, so the copy alone would qualify
            // if the fold took it (r16 review 11749 item 7).
            let mut host = r.b.hosts().await.unwrap().pop().unwrap();
            let mut r9 = host.seats[0].clone();
            r9.seat = Seat::new("r9").unwrap();
            host.seats.push(r9);
            r.b.host_put(&host).await.unwrap();
            body.reviewer = Seat::new("r9").unwrap();
            copy.sender = body.reviewer.clone();
        }
        copy.body = serde_json::to_string(&body).unwrap();
        r.b.send_with_id(&copy, &format!("coord-routing-{bare}"))
            .await
            .unwrap();
        if !finding {
            // Claude-authored, with the clean original out of the change.
            authored_by(&r, Family::Claude).await;
            let key = crate::authors::key("alpha", 7);
            let entry = r.b.state_get(&key).await.unwrap().unwrap();
            r.b.state_update(&key, &format!("{}seat r3\n", entry.value), entry.revision)
                .await
                .unwrap();
        }
        let seen = crate::gate::receipts(&r.lander, &r.s, "alpha", 7)
            .await
            .unwrap();
        assert!(seen.iter().all(|s| s.source_seq != bare), "{seen:?}");
        let read = report(&r).await;
        let text = read.text();
        assert!(read.receipts.iter().all(|f| f.seq != bare), "{text}");
        if finding {
            // GPT-only work: the clean original holds; the copy blocks nothing.
            assert_eq!(read.lines[1].status, Status::Holds, "{text}");
            assert_eq!(read.lines[3].status, Status::Holds, "{text}");
        } else {
            // The copy gives no credit: item 2 has no receipt.
            assert_ne!(read.lines[1].status, Status::Holds, "{text}");
            let record = &read.lines[1].record;
            assert!(!record.contains("clean receipt from"), "{text}");
            assert!(
                record.contains(&format!(
                    "copy of seq {bare} (r9): no bound original review backs it"
                )),
                "{text}"
            );
        }
    }
}

// A review sent straight to the controller on shared intake, bound by its
// body alone, keeps its own record: the bridge proof is refused for want of
// the task envelope, and no copy's seat, pinned or not, rewrites it (r29
// review 11732 items 2 and 3).
#[tokio::test]
async fn a_shared_inbox_original_keeps_its_record_whatever_its_copies_name() {
    for pinned_copy in [false, true] {
        let mut r = Box::pin(Rig::new()).await;
        Box::pin(shared(&mut r)).await;
        r.s.review_publishers = Default::default();
        if pinned_copy {
            let key = r.seat.nkey_public().unwrap();
            r.s.gates
                .get_mut("alpha")
                .unwrap()
                .reviewer_keys
                .insert("r9".into(), key);
        }
        let routed = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
        let mut inbox = original(&r, routed).await;
        inbox.recipient = r.s.controller.clone();
        inbox.repo = None;
        inbox.issue = 0;
        let seq = r.seat.send(&inbox).await.unwrap().seq;
        if pinned_copy {
            // A live, pinned r9 and its copy with the task envelope, so the
            // copy reaches the facts check (r16 review 11749 item 6).
            let mut host = r.b.hosts().await.unwrap().pop().unwrap();
            let mut r9 = host.seats[0].clone();
            r9.seat = Seat::new("r9").unwrap();
            host.seats.push(r9);
            r.b.host_put(&host).await.unwrap();
            copy_of(&r, seq, |copy, body| {
                copy.repo = Some("alpha".into());
                copy.issue = 7;
                body.reviewer = Seat::new("r9").unwrap();
                copy.sender = body.reviewer.clone();
            })
            .await;
        }
        authored_by(&r, Family::Claude).await;
        let read = report(&r).await;
        let text = read.text();
        let fact = read
            .receipts
            .iter()
            .find(|f| f.seq == seq)
            .unwrap_or_else(|| panic!("{pinned_copy}: {text}"));
        assert_eq!(fact.seat, "r3");
        let ProofFact::Proven {
            kind: Proof::Stamp,
            note: Some(note),
        } = &fact.proof
        else {
            panic!("{pinned_copy}: {:?}", fact.proof);
        };
        assert!(
            note.contains("shared intake without the task envelope"),
            "{note}"
        );
        assert!(
            !read.lines[1]
                .record
                .contains(&format!("copy of seq {seq} (r3)")),
            "{text}"
        );
        if pinned_copy {
            assert!(
                read.lines[1].record.contains(&format!(
                    "copy of seq {seq} (r9): it does not match its original"
                )),
                "{text}"
            );
        }
    }
}

// An original the stamp check refuses still claims its sequence: a copy
// altered to pass the check is no receipt, in the land check and in the gate
// (r3 review 11696 item 3).
#[tokio::test]
async fn a_refused_original_keeps_its_sequence_from_an_altered_copy() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let seq = Box::pin(round_at(&r, &r.fx.repos.base.clone(), "neon")).await;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    host.seats[0].model = "gemini-4-carbon".into();
    r.b.host_put(&host).await.unwrap();
    copy_of(&r, seq, |copy, body| {
        body.model = "gemini-4-carbon".into();
        copy.receipt_identity = Some((
            SeatRole::Reviewer,
            "gemini".into(),
            "gemini-4-carbon".into(),
        ));
    })
    .await;
    authored_by(&r, Family::Claude).await;
    let seen = crate::gate::receipts(&r.lander, &r.s, "alpha", 7)
        .await
        .unwrap();
    assert!(seen.iter().all(|s| s.source_seq != seq), "{seen:?}");
    let read = report(&r).await;
    assert_ne!(read.lines[1].status, Status::Holds, "{}", read.text());
    assert!(
        read.lines[1]
            .record
            .contains(&format!("copy of seq {seq} (r3): ")),
        "{}",
        read.text()
    );
}

// A receipt naming its repository in another case, in its envelope and its
// body, is the original the evidence fold keys to this pull request: it keeps
// its record, never a copy's, and only the strict match of the stronger
// proofs refuses it (r16 review 11749 item 1).
#[tokio::test]
async fn a_receipt_naming_its_repository_in_another_case_keeps_its_record() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let mut note = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "cased");
    let mut body = crate::state::parse_receipt(&note.body).unwrap();
    body.repo = "Alpha".into();
    note.body = serde_json::to_string(&body).unwrap();
    note.repo = Some("Alpha".into());
    let seq = r.seat.send(&note).await.unwrap().seq;
    authored_by(&r, Family::Claude).await;
    let read = report(&r).await;
    let text = read.text();
    let [fact] = read.receipts.as_slice() else {
        panic!("{text}");
    };
    assert_eq!((fact.seq, fact.seat.as_str()), (seq, "r3"), "{text}");
    let ProofFact::Proven {
        kind: Proof::Stamp,
        note: Some(why),
    } = &fact.proof
    else {
        panic!("{:?}", fact.proof);
    };
    assert!(why.contains("does not match its pull request"), "{why}");
    assert_eq!(read.lines[1].status, Status::Holds, "{text}");
    assert!(!read.lines[1].record.contains("copy of seq"), "{text}");
    assert!(read.refused.iter().all(|r| !r.copy), "{text}");
}

// An original the evidence fold read that is gone by its reread keeps one
// record, refused and unread; its copy is named apart, and a sequence of
// copies alone has no record (r16 review 11749 item 3).
#[tokio::test]
async fn an_original_gone_by_its_reread_keeps_an_unread_record() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    let review = |seq: u64, reviewer: &str| check::Review {
        seq,
        reviewer: reviewer.into(),
        family: Family::Gemini,
        model: MODEL.into(),
        head: r.head.clone(),
        clean: true,
        waiver_reason: None,
        review_base: None,
    };
    // Sequences past the end of the stream: gone from the review inboxes.
    let (gone, alone) = (1_000_000, 1_000_001);
    let source = review(gone, "r3");
    let copy = review(gone, "r9");
    let unbacked = review(alone, "r3");
    let checked = forge::test_transport::CURRENT
        .scope(r.fx.fake.clone(), async {
            let gh = crate::exec::GhCli::no_github();
            let forge = forge::for_repo(&gh, &r.s, "alpha")
                .unwrap()
                .with_hub(Some(&r.lander));
            Box::pin(crate::gate::policy::VerifiedReviews::check(
                &r.lander,
                &r.s,
                (&forge, &Default::default()),
                "alpha",
                7,
                (&r.head, &r.fx.repos.base),
                (
                    std::slice::from_ref(&source),
                    &[source.clone(), copy.clone(), unbacked.clone()],
                    &std::collections::BTreeSet::from([(gone, "r3".to_owned())]),
                ),
            ))
            .await
        })
        .await
        .unwrap();
    let [fact] = checked.receipts.as_slice() else {
        panic!("{:?}", checked.receipts);
    };
    assert_eq!((fact.seq, fact.seat.as_str()), (gone, "r3"));
    let ProofFact::Refused(why) = &fact.proof else {
        panic!("{:?}", fact.proof);
    };
    assert!(why.starts_with("not verified: "), "{why}");
    assert!(checked.verified.is_none());
    assert_eq!(
        checked.copies,
        [
            (copy, "its original was not read"),
            (unbacked, "no bound original review backs it"),
        ]
    );
}

// The stamped effort is checked against every live record of the seat. A
// seat on two hosts has no single binding, and that never hides a conflict
// (r18 receipt 136136 item 1).
#[tokio::test]
async fn a_stamped_effort_is_checked_against_every_live_record() {
    for (second, stamped, agrees) in [
        ("high", "low", false),
        ("low", "low", false),
        ("low", "high", false),
        ("high", "high", true),
    ] {
        let r = Box::pin(Rig::new()).await;
        reviewers(&r, "high").await;
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        host.host = "second".into();
        host.seats.retain(|s| s.seat.as_str() == ASTRA.0);
        host.seats[0].effort = Some(second.into());
        r.b.host_put(&host).await.unwrap();
        assert_eq!(r.b.hosts().await.unwrap().len(), 2);
        let mut note = review_note(&r, ASTRA, Family::Gpt, Verdict::Clean, "two hosts");
        note.receipt_effort = Some(stamped.into());
        let seq = r.b.send(&note).await.unwrap().seq;
        let read = report(&r).await;
        let fact = read.receipts.iter().find(|f| f.seq == seq).unwrap();
        let case = format!("{second}/{stamped}: {:?}", fact.proof);
        match &fact.proof {
            ProofFact::Proven {
                kind: Proof::Stamp, ..
            } => assert!(agrees, "{case}"),
            ProofFact::Refused(why) => {
                assert!(!agrees, "{case}");
                assert!(
                    why.starts_with("the stamped effort is not the effort of the live seat; "),
                    "{case}"
                );
            }
            _ => panic!("{case}"),
        }
    }
}

// Each review base has its own ancestry result: on main, off main (also when
// the scratch repository lacks the commit) or not read (r18 receipt 136136
// item 3).
#[tokio::test]
async fn each_review_base_keeps_its_own_ancestry_result() {
    let r = Box::pin(Rig::new()).await;
    let repos = &r.fx.repos;
    let absent = "c".repeat(40);
    let damaged = repos.pull(9, "damaged.txt");
    let dir = repos.work.join(".git");
    let object = dir.join("objects").join(&damaged[..2]).join(&damaged[2..]);
    std::fs::remove_file(&object).unwrap();
    std::fs::write(&object, "damaged").unwrap();
    let evidence = check::Evidence {
        reviews: [&repos.base, &r.head, &absent, &damaged]
            .into_iter()
            .map(|base| check::Review {
                seq: 1,
                reviewer: "r3".into(),
                family: Family::Gemini,
                model: MODEL.into(),
                head: r.head.clone(),
                clean: true,
                waiver_reason: None,
                review_base: Some(base.clone()),
            })
            .collect(),
        ..Default::default()
    };
    let (on_main, unread) = check::bases_on_main(&dir, &repos.base, &evidence).await;
    assert_eq!(on_main.iter().collect::<Vec<_>>(), [&repos.base]);
    assert_eq!(
        unread.into_iter().collect::<Vec<_>>(),
        [(damaged, "git merge-base failed".to_owned())]
    );
    // Without main itself, no base is known to be off it.
    let (on_main, unread) = check::bases_on_main(&dir, &"d".repeat(40), &evidence).await;
    assert!(on_main.is_empty());
    assert_eq!(unread.len(), 4, "{unread:?}");
}

// The whole land check on Claude-authored work with one independent delta:
// a base off main, then a main that cannot be read. The summary and the
// refusal agree in both (r18 receipt 136136 item 2).
#[tokio::test]
async fn item_two_reports_one_ancestry_result_for_a_delta() {
    let mut r = Box::pin(Rig::new()).await;
    Box::pin(shared(&mut r)).await;
    authored_by(&r, Family::Claude).await;
    let mut note = review_note(&r, ("r3", MODEL), Family::Gemini, Verdict::Clean, "delta");
    let mut body = crate::state::parse_receipt(&note.body).unwrap();
    body.review_base = Some("c".repeat(40));
    note.body = serde_json::to_string(&body).unwrap();
    r.seat.send(&note).await.unwrap();
    let read = report(&r).await;
    let item = &read.lines[1];
    assert_eq!(item.status, Status::Missing, "{}", read.text());
    assert!(item.record.contains("has a review base not on main"));
    assert!(
        item.record
            .contains("delta base cccccccccccc is not on main")
    );
    assert!(!item.record.contains("not read"), "{}", read.text());

    let alpha = r.s.resolved_repos.get_mut("alpha").unwrap();
    alpha.clone_url.push_str("-gone");
    let read = report(&r).await;
    let item = &read.lines[1];
    assert_eq!(item.status, Status::Missing, "{}", read.text());
    assert!(
        item.record
            .contains("has a review base whose ancestry was not read: "),
        "{}",
        read.text()
    );
    assert!(
        item.record
            .contains("delta base cccccccccccc: ancestry not read: "),
        "{}",
        read.text()
    );
    assert!(!item.record.contains("not on main"), "{}", read.text());
}
