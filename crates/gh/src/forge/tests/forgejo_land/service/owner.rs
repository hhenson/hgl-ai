use super::*;
use crate::land::owner::{self, Action, Target};

mod dispatch;
mod retention;

const LINUX_BUILD: &str = "20261215-101010-abc123";

impl Rig {
    async fn credential(&self, key: &str) -> Bus {
        Bus::connect_with(self.b.url(), hgl_ai_bus::parse_credential(key).unwrap())
            .await
            .unwrap()
    }

    async fn owner_pr(accounts: bool) -> (Self, Target) {
        let mut r = Box::pin(Self::with_accounts(accounts)).await;
        let t = Box::pin(r.owner_target(42)).await;
        (r, t)
    }

    async fn owner_target(&mut self, task: u64) -> Target {
        let repo = self.fx.repo;
        let gate = self.s.gates.get_mut(repo).unwrap();
        gate.verdicts.push("macos".into());
        gate.small_lines = 0;
        self.fx.fake.set(|s| {
            s.pulls.get_mut(&7).unwrap().author = Some(self.fx.owner.clone());
            s.issue(task);
        });
        // A Ready family but no task, as in the cutover preflight.
        self.b
            .state_put(&crate::authors::key(repo, 7), "family gpt\n")
            .await
            .unwrap();
        Target {
            repo: repo.into(),
            pr: 7,
            head: self.head.clone(),
            main: self.fx.repos.base.clone(),
            tree: git(
                &self.fx.repos.forge,
                &["rev-parse", "refs/pull/7/head^{tree}"],
            ),
            task,
            author: Seat::new("operator").unwrap(),
            family: hgl_ai_proto::Family::Gpt,
        }
    }

    async fn command(&self, t: &Target, action: Action) -> crate::Result<u64> {
        Box::pin(owner::publish(
            &self.credential(&self.console).await,
            &self.s,
            "Owner".into(),
            t.clone(),
            action,
        ))
        .await
    }

    async fn register(&self, t: &Target) -> u64 {
        let seq = self.command(t, Action::Register).await.unwrap();
        Box::pin(self.record_through(seq)).await;
        seq
    }

    async fn record_through(&self, seq: u64) {
        let coord = self.credential(&self.coord).await;
        Box::pin(self.record_using(&coord, seq)).await;
    }

    async fn record_using(&self, coord: &Bus, seq: u64) {
        let gh = crate::exec::GhCli::no_github();
        forge::test_transport::CURRENT
            .scope(
                self.fx.fake.clone(),
                Box::pin(crate::authors::record_owner_requests(
                    |repo| forge::for_repo(&gh, &self.s, repo),
                    &self.s,
                    coord,
                    seq,
                )),
            )
            .await
            .unwrap();
    }

    async fn replay_request(&self, request: u64) {
        let (notes, _) = self
            .b
            .read_subjects_page(
                vec![Seat::new("lander").unwrap().owner_subject()],
                request,
                1,
                None,
            )
            .await
            .unwrap();
        assert_eq!(notes[0].seq, request);
        let replay = self
            .credential(&self.console)
            .await
            .send_with_id(&notes[0].note, "replayed-request")
            .await
            .unwrap();
        assert!(replay.seq > request);
    }

    async fn protect(&self, t: &Target, platform: &str) {
        let build = if platform == "linux" {
            LINUX_BUILD
        } else {
            "20261215-101011-abc456"
        };
        self.credential(&self.builder)
            .await
            .verdict_put(
                &verdict_key(&t.repo, t.pr, platform, &t.head, &t.main, self.rev),
                &format!(
                    "{} {} pass {build} builder r{} tree={}",
                    t.head, t.main, self.rev, t.tree
                ),
            )
            .await
            .unwrap();
    }

    async fn untouched(&self) {
        self.no_landing().await;
        assert!(self.b.build_keys("run.").await.unwrap().is_empty());
    }

    async fn no_landing(&self) {
        assert_eq!(self.fx.repos.main(), self.fx.repos.base);
        assert_eq!(self.fx.repos.mirror_main(), self.fx.repos.base);
        assert_eq!(self.fx.fake.merged(7), None);
        assert_eq!(self.fx.repos.landings(), 0);
        assert!(logged_for(&self.b, self.fx.repo, 7).await.is_empty());
        assert!(
            self.b
                .state_get(crate::state::KEY_MAIN)
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn registration_must_still_be_current_after_forge_verification() {
    for change in [
        "withdrawn before read",
        "withdrawn during read",
        "replaced",
        "identical replacement",
    ] {
        let (r, t) = Box::pin(Rig::owner_pr(false)).await;
        let first = r.command(&t, Action::Register).await.unwrap();
        let before = r.b.state_get("authors.alpha.7").await.unwrap().unwrap();
        let mut replacement = t.clone();
        let mut next = None;
        if change == "withdrawn before read" {
            r.command(&t, Action::Withdraw(first)).await.unwrap();
            Box::pin(r.record_through(first)).await;
        } else {
            let (held, resume) = r.hold_pull_read(1);
            let mut record = Box::pin(r.record_through(first));
            tokio::select! {
                _ = &mut record => panic!("missed registration verification"),
                result = held => result.unwrap(),
            }
            if change == "withdrawn during read" {
                r.command(&t, Action::Withdraw(first)).await.unwrap();
            } else {
                if change == "replaced" {
                    replacement.author = Seat::new("other").unwrap();
                }
                next = Some(r.command(&replacement, Action::Register).await.unwrap());
            }
            resume.send(()).unwrap();
            record.await;
        }
        assert_eq!(
            r.b.state_get("authors.alpha.7").await.unwrap().unwrap(),
            before,
            "{change}"
        );
        assert!(
            r.b.state_get("authors.alpha.42").await.unwrap().is_none(),
            "{change}"
        );
        assert!(r.command(&t, Action::Request(first)).await.is_err());
        let next = match next {
            Some(seq) => seq,
            None => r.command(&replacement, Action::Register).await.unwrap(),
        };
        assert!(next > first);
        Box::pin(r.record_through(next)).await;
        assert!(
            crate::authors::registered(&r.b, &replacement)
                .await
                .unwrap()
        );
        if change == "replaced" {
            assert!(!crate::authors::registered(&r.b, &t).await.unwrap());
        }
        r.command(&replacement, Action::Request(next))
            .await
            .unwrap();
        r.untouched().await;
    }
}

#[tokio::test]
async fn owner_ledger_commit_orders_with_withdrawal_and_identical_replacement() {
    for key in ["authors.alpha.42", "authors.alpha.7"] {
        for replace in [false, true] {
            let (r, t) = Box::pin(Rig::owner_pr(replace)).await;
            let first = r.command(&t, Action::Register).await.unwrap();
            let coord = r.credential(&r.coord).await;
            let barrier = coord.pause_write_fixture(key, 0);
            let mut record = Box::pin(r.record_using(&coord, first));
            tokio::select! {
                _ = &mut record => panic!("missed {key} write"),
                _ = barrier.wait() => {}
            }
            let pr = r.b.state_get("authors.alpha.7").await.unwrap();
            let task = r.b.state_get("authors.alpha.42").await.unwrap();
            assert_eq!(task.is_some(), key == "authors.alpha.7");
            assert_eq!(pr.as_ref().unwrap().value, "family gpt\n");
            let action = if replace {
                Action::Register
            } else {
                Action::Withdraw(first)
            };
            let next = r.command(&t, action).await.unwrap();
            tokio::join!(barrier.wait(), record);
            assert_eq!(r.b.state_get("authors.alpha.7").await.unwrap(), pr);
            assert_eq!(r.b.state_get("authors.alpha.42").await.unwrap(), task);
            assert!(r.command(&t, Action::Request(first)).await.is_err());
            if replace {
                Box::pin(r.record_using(&coord, next)).await;
                assert!(crate::authors::registered(&r.b, &t).await.unwrap());
                // Withdrawal after the commit never erases historical attribution.
                r.command(&t, Action::Withdraw(next)).await.unwrap();
                assert!(crate::authors::registered(&r.b, &t).await.unwrap());
            }
            r.untouched().await;
        }
    }
}

#[tokio::test]
async fn owner_request_uses_one_lease_for_one_exact_landing() {
    // Keep setup and replay out of the held merge's poll frame on the
    // 2 MiB test stack.
    let (r, t, seq, request) = Box::pin(request_protected_landing()).await;
    Box::pin(check_lease_during_merge(&r)).await;
    Box::pin(check_owner_replay(&r, &t, seq, request)).await;
}

async fn request_protected_landing() -> (Rig, Target, u64, u64) {
    let (r, t) = Box::pin(Rig::owner_pr(true)).await;
    let seq = Box::pin(r.register(&t)).await;
    let attr = crate::authors::bound(&r.b, "alpha", 7, "feature", None)
        .await
        .unwrap();
    assert_eq!(attr.tasks, [42].into());
    assert!(attr.seats.contains("operator"));
    assert_eq!(attr.families, [t.family]);
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&r.head).await;
    Box::pin(r.round()).await;
    assert!(r.records().await.is_empty());
    let request = r.command(&t, Action::Request(seq)).await.unwrap();
    assert!(
        crate::land::queue::history(&r.b, &r.s)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(recovery_pending(&r.lander, &r.s, "alpha").await.unwrap());
    (r, t, seq, request)
}

async fn check_lease_during_merge(r: &Rig) {
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 1, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("did not merge: {:?} {:?}", Box::pin(r.records()).await, Box::pin(r.heartbeat()).await),
        result = held => result.unwrap(),
    }
    Box::pin(r.round()).await;
    assert!(matches!(
        crate::lock::LandLock::acquire(&r.lander, "alpha", "peer", std::time::Duration::ZERO).await,
        Err(Error::Locked(_))
    ));
    resume.send(()).unwrap();
    first.await;
}

async fn check_owner_replay(r: &Rig, t: &Target, seq: u64, request: u64) {
    assert!(r.command(t, Action::Request(seq)).await.is_err());
    Box::pin(r.replay_request(request)).await;
    Box::pin(r.round()).await;
    r.assert_once_for(&[42, 7]).await;
    assert_eq!(r.records().await.len(), 1);
    let record = &r.records().await[0];
    assert_eq!(record["seq"], request);
    assert_eq!(record["owner"]["registration"], seq);
    assert_eq!(record["owner"]["work"]["target"], json!(t));
    assert_eq!(
        git(&r.fx.repos.forge, &["rev-parse", "main^{tree}"]),
        t.tree
    );
    assert!(!recovery_pending(&r.lander, &r.s, "alpha").await.unwrap());
}

#[tokio::test]
async fn owner_withdrawal_after_push_recovers_notes_once() {
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&t.head).await;
    r.command(&t, Action::Request(seq)).await.unwrap();
    let mut disabled = r.s.clone();
    disabled.gates.get_mut("alpha").unwrap().lander_serves = false;
    assert!(
        recovery_pending(&r.lander, &disabled, "alpha")
            .await
            .unwrap()
    );
    assert!(
        Box::pin(owner::publish(
            &r.credential(&r.console).await,
            &disabled,
            "Owner".into(),
            t.clone(),
            Action::Register
        ))
        .await
        .is_err()
    );
    r.b.state_put("test.fault.notes-done", "stop")
        .await
        .unwrap();
    Box::pin(r.round()).await;
    assert_eq!(r.records().await[0]["state"], "partial");
    let merged = r.fx.repos.main();
    // Withdrawal cannot abandon a push or repeat either cleanup note.
    r.command(&t, Action::Withdraw(seq)).await.unwrap();
    assert!(
        recovery_pending(&r.lander, &disabled, "alpha")
            .await
            .unwrap()
    );
    r.b.state_del("test.fault.notes-done").await.unwrap();
    Box::pin(r.round()).await;
    Box::pin(r.round()).await;
    assert_eq!(r.fx.repos.main(), merged);
    r.assert_once_for(&[42, 7]).await;
}

#[tokio::test]
async fn matching_parents_cannot_substitute_a_different_staged_tree() {
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&t.head).await;
    let repos = &r.fx.repos;
    let wrong = git(
        &repos.forge,
        &[
            "commit-tree",
            "main^{tree}",
            "-p",
            &t.main,
            "-p",
            &t.head,
            "-m",
            "wrong tree",
        ],
    );
    git(
        &repos.forge,
        &[
            "push",
            repos.mirror.to_str().unwrap(),
            &format!("{wrong}:refs/landing/7"),
        ],
    );
    r.command(&t, Action::Request(seq)).await.unwrap();
    Box::pin(r.round()).await;
    r.untouched().await;
    assert_eq!(repos.staged(7), Some(wrong));
    assert!(r.notices().await[0].contains("tree changed"));
}

#[tokio::test]
async fn registration_and_ordinary_land_cannot_authorize_owner_work() {
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    assert!(
        owner::publish(&r.seat, &r.s, "Owner".into(), t.clone(), Action::Register)
            .await
            .is_err()
    );
    let seq = Box::pin(r.register(&t)).await;
    let mut copied =
        r.b.read_subjects_page(
            vec![Seat::new("lander").unwrap().owner_subject()],
            seq,
            1,
            None,
        )
        .await
        .unwrap()
        .0
        .remove(0)
        .note;
    let mut cmd: Value = serde_json::from_str(&copied.body).unwrap();
    cmd["action"] = json!({"request":seq});
    copied.body = cmd.to_string();
    assert!(r.seat.send(&copied).await.is_err());
    copied.sender = r.s.controller.clone();
    copied.by = None;
    r.seat.send(&copied).await.unwrap();
    for altered in [
        Target {
            main: "a".repeat(40),
            ..t.clone()
        },
        Target {
            head: "b".repeat(40),
            ..t.clone()
        },
        Target {
            tree: "c".repeat(40),
            ..t.clone()
        },
        Target { pr: 8, ..t.clone() },
        Target {
            task: 43,
            ..t.clone()
        },
    ] {
        assert!(r.command(&altered, Action::Request(seq)).await.is_err());
    }
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&r.head).await;
    r.ask().await;
    Box::pin(r.round()).await;
    assert_eq!(r.records().await.len(), 1);
    assert!(r.notices().await[0].contains("the owner"));
    r.untouched().await;
    assert_eq!(r.fx.repos.staged(7), None);
}

#[tokio::test]
async fn owner_review_requires_the_original_to_cover_the_current_base() {
    for (current, finding) in [(false, false), (true, true), (true, false)] {
        let (mut r, t) = Box::pin(Rig::owner_pr(false)).await;
        r.s.coord_seat = Seat::new("coord").unwrap();
        let registration = Box::pin(r.register(&t)).await;
        r.protect(&t, "linux").await;
        r.protect(&t, "macos").await;
        let mut review = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
        review.repo = t.repo.clone();
        review.pr = t.pr;
        review.head = t.head.clone();
        review.main = if current {
            t.main.clone()
        } else {
            "d".repeat(40)
        };
        review.family = t.family;
        review.reviewer = Seat::new(SOL.0).unwrap();
        review.model = SOL.1.into();
        let mut note = Note::new(
            review.reviewer.clone(),
            r.s.coord_seat.clone(),
            NoteKind::Receipt,
            serde_json::to_string(&review).unwrap(),
        );
        note.repo = Some(t.repo.clone());
        note.issue = t.pr;
        note.head = Some(t.head.clone());
        note.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), SOL.1.into()));
        r.s.gates
            .get_mut("alpha")
            .unwrap()
            .reviewer_keys
            .remove(SOL.0);
        crate::live_tests::assign_review(&r.controller, &r.s, &mut note).await;
        let original = r.seat.send(&note).await.unwrap();
        // A routed copy can neither repair a stale main nor move the
        // clean verdict past a later finding.
        if finding {
            Box::pin(change_evidence(&r, &t, "Astra finding")).await;
        }
        note.recipient = r.s.controller.clone();
        review.main = t.main.clone();
        note.body = serde_json::to_string(&review).unwrap();
        r.b.send_with_id(&note, &crate::routing::routed_id(original.seq))
            .await
            .unwrap();
        r.command(&t, Action::Request(registration)).await.unwrap();
        Box::pin(r.round()).await;
        if current && !finding {
            r.assert_once_for(&[42, 7]).await;
        } else {
            r.untouched().await;
            assert!(r.fx.repos.staged(7).is_none());
        }
    }
}

#[tokio::test]
async fn owner_request_refuses_stale_and_incomplete_evidence_before_staging() {
    for case in [
        "missing task",
        "missing registration",
        "wrong tree",
        "wrong base",
        "different author",
        "contributor review",
        "moved head",
        "old review",
        "old review base",
        "missing mac",
        "wrong mac tree",
        "hold",
        "sign-off",
        "withdrawn",
    ] {
        let (mut r, mut t) = Box::pin(Rig::owner_pr(false)).await;
        r.protect(&t, "linux").await;
        if case != "missing mac" {
            let mut mac = t.clone();
            if case == "wrong mac tree" {
                mac.tree = "c".repeat(40);
            }
            r.protect(&mac, "macos").await;
        }
        // Isolate the invalid review. A second independent clean would suffice.
        match case {
            "old review" => r.review(&t.main, ASTRA).await,
            "old review base" => r.review_at(t.pr, &t.head, &"d".repeat(40), SOL).await,
            _ => r.review(&t.head, SOL).await,
        }
        match case {
            "missing task" => t.task = 404,
            "wrong tree" => t.tree = "a".repeat(40),
            "wrong base" => t.main = "b".repeat(40),
            "different author" => {
                r.fx.fake
                    .set(|s| s.pulls.get_mut(&7).unwrap().author = Some("other".into()))
            }
            "contributor review" => t.author = Seat::new(SOL.0).unwrap(),
            "hold" => r.fx.fake.set(|s| s.set_labels(7, &["freeze"])),
            "sign-off" => r.s.gates.get_mut("alpha").unwrap().owner_bar = true,
            _ => {}
        }
        let seq = if case == "missing registration" {
            r.command(&t, Action::Register).await.unwrap()
        } else {
            r.register(&t).await
        };
        if matches!(
            case,
            "missing task"
                | "missing registration"
                | "wrong tree"
                | "wrong base"
                | "different author"
        ) {
            assert!(
                crate::authors::read(&r.b, "alpha", 7)
                    .await
                    .unwrap()
                    .tasks
                    .is_empty()
            );
        }
        r.command(&t, Action::Request(seq)).await.unwrap();
        if case == "withdrawn" {
            r.command(&t, Action::Withdraw(seq)).await.unwrap();
            assert!(r.command(&t, Action::Request(seq)).await.is_err());
        }
        if case == "moved head" {
            r.fx.repos.push_to_pull(7);
        }
        Box::pin(r.round()).await;
        r.untouched().await;
        assert_eq!(r.fx.repos.staged(7), None, "{case}");
        if case == "withdrawn" {
            assert!(r.records().await.is_empty());
        } else {
            let record = &r.records().await[0];
            assert!(
                matches!(record["state"].as_str(), Some("refused" | "closed")),
                "{case} {record}"
            );
        }
    }
}

#[tokio::test]
async fn final_owner_pull_read_cannot_outlive_build_protection_or_a_forge_hold() {
    Box::pin(changes_during_final_pull(&[
        "linux",
        "macos",
        "recipe",
        "displaced builder",
        "forge hold",
    ]))
    .await;
}

#[tokio::test]
async fn final_owner_pull_read_rechecks_sol_independence() {
    Box::pin(changes_during_final_pull(&[SOL.0])).await;
}

#[tokio::test]
async fn final_owner_pull_read_rechecks_astra_independence() {
    Box::pin(changes_during_final_pull(&[ASTRA.0])).await;
}

// Only the affected reviewer should supply a clean receipt. Otherwise a
// fresh decision could still land on the other independent review.
fn reviewer_for_change(change: &str) -> (&'static str, &'static str) {
    if change == ASTRA.0 { ASTRA } else { SOL }
}

async fn changes_during_final_pull(changes: &[&str]) {
    use crate::land::check::dispatch_fixture::AFTER_START_PUSH;
    for &change in changes {
        let (r, t) = Box::pin(Rig::owner_pr(false)).await;
        let seq = Box::pin(r.register(&t)).await;
        r.protect(&t, "linux").await;
        r.protect(&t, "macos").await;
        r.review(&t.head, reviewer_for_change(change)).await;
        r.command(&t, Action::Request(seq)).await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut pass = Box::pin(AFTER_START_PUSH.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch for {change}"),
            _ = barrier.wait() => {}
        }
        // After submission the owner path reads the pull on each side of
        // review verification. Stop inside the second read, past its guard.
        let (held, resume) = r.hold_pull_read(2);
        let mut dispatch = Box::pin(async {
            tokio::join!(barrier.wait(), pass);
        });
        tokio::select! {
            _ = &mut dispatch => panic!("missed final pull for {change}"),
            result = held => result.unwrap(),
        }
        Box::pin(change_evidence(&r, &t, change)).await;
        resume.send(()).unwrap();
        dispatch.await;
        r.untouched().await;
        assert!(r.fx.repos.staged(7).is_some());
        Box::pin(r.round()).await;
        r.untouched().await;
    }
}

async fn change_evidence(r: &Rig, t: &Target, change: &str) {
    match change {
        "unreadable host" => {
            let hgl_ai_bus::Credential::Nkey { seed, .. } = &r.admin else {
                unreachable!()
            };
            let client = async_nats::ConnectOptions::with_nkey(seed.clone())
                .connect(r.b.url())
                .await
                .unwrap();
            async_nats::jetstream::new(client)
                .get_key_value(hgl_ai_proto::KV_HOSTS)
                .await
                .unwrap()
                .put("other", "{".into())
                .await
                .unwrap();
        }
        "unrelated seat" | "controller host" => {
            let mut host = r.b.hosts().await.unwrap().pop().unwrap();
            let mut extra = host.seats[0].clone();
            extra.seat = if change == "controller host" {
                r.s.controller.clone()
            } else {
                Seat::new("r4").unwrap()
            };
            host.seats.push(extra);
            r.b.host_put(&host).await.unwrap();
        }
        "hold" => r.hold_dispatch_for(&r.s.controller).await,
        "drain" => {
            r.b.state_put("mode", "drain").await.unwrap();
        }
        "Sol role" | "Sol model" => {
            let mut host = r.b.hosts().await.unwrap().pop().unwrap();
            let sol = host
                .seats
                .iter_mut()
                .find(|s| s.seat.as_str() == SOL.0)
                .unwrap();
            if change == "Sol role" {
                sol.role = hgl_ai_proto::Role::Implementor;
            } else {
                sol.model = ASTRA.1.into();
            }
            r.b.host_put(&host).await.unwrap();
        }
        "Astra finding" => {
            let mut receipt = crate::state::parse_receipt(&fixture("receipt.json")).unwrap();
            receipt.repo = t.repo.clone();
            receipt.pr = t.pr;
            receipt.head = t.head.clone();
            receipt.main = t.main.clone();
            receipt.family = t.family;
            receipt.reviewer = Seat::new(ASTRA.0).unwrap();
            receipt.model = ASTRA.1.into();
            receipt.verdict = hgl_ai_proto::Verdict::Findings;
            let mut note = Note::new(
                receipt.reviewer.clone(),
                r.s.controller.clone(),
                NoteKind::Receipt,
                serde_json::to_string(&receipt).unwrap(),
            );
            note.repo = Some(t.repo.clone());
            note.issue = t.pr;
            note.head = Some(t.head.clone());
            r.b.send(&note).await.unwrap();
        }
        "thread" => {
            r.fx.fake.thread(7, "r5");
        }
        "label" => r.fx.fake.set(|s| s.set_labels(7, &["hold"])),
        "task class" => {
            r.fx.fake
                .set(|s| s.set_labels(t.task, &["complexity:simple"]))
        }
        "author" => {
            r.fx.fake
                .set(|s| s.pulls.get_mut(&7).unwrap().author = Some("other".into()))
        }
        "Neon finding" => {
            Box::pin(super::review_neon::neon(r, hgl_ai_proto::Verdict::Findings)).await;
        }
        "hosted failure" => r.fx.fake.set(|s| {
            s.statuses.get_mut(&t.head).unwrap()[0]["status"] = "failure".into();
        }),
        seat if seat == SOL.0 || seat == ASTRA.0 || seat == "r3" => {
            // Add a contributor without changing the family set or publishing a note.
            let tree = serde_json::from_value(json!({
                "host": "test", "seat": seat, "review": false,
                "task": {"repo": t.repo, "issue": t.task},
                "path": "tree", "created_at": "20261216T000000Z",
                "families": [t.family],
            }))
            .unwrap();
            crate::authors::record_round(&r.credential(&r.coord).await, &[], &[tree])
                .await
                .unwrap();
            let bound = crate::authors::bound(&r.lander, &t.repo, t.pr, "", None)
                .await
                .unwrap();
            assert!(bound.seats.contains(seat));
            assert_eq!(bound.families, [t.family]);
        }
        "forge hold" => {
            r.b.state_put(crate::guard::KEY_HOLD, "stop").await.unwrap();
        }
        "recipe" => {
            let (_, rev) = hgl_ai_build::store::recipe_put(
                &r.b,
                "repo = 'alpha'\n[[step]]\nname = 'changed'\nrun = 'true'\n",
                None,
            )
            .await
            .unwrap();
            assert_ne!(rev, r.rev);
        }
        "displaced builder" | "run handoff" => {
            // The stored verdict still says pass, but this builder lost the job.
            use hgl_ai_proto::build::{BUILD_VERSION, move_key, reply_seat};
            let movement = json!({
                "through": 1, "from": "builder", "to": "replacement",
                "job": {
                    "v": BUILD_VERSION, "id": LINUX_BUILD, "repo": t.repo, "issue": t.pr,
                    "head": t.head, "base": t.main, "recipe_rev": r.rev, "verdict": "linux",
                    "reply_to": reply_seat(LINUX_BUILD).unwrap(), "requester": "controller"
                }
            });
            if change == "run handoff" {
                r.b.build_put(
                    &hgl_ai_proto::build::run_key(LINUX_BUILD),
                    &serde_json::to_vec(&json!({"handoff": movement})).unwrap(),
                )
                .await
                .unwrap();
            } else {
                r.b.state_put(&move_key(LINUX_BUILD), &movement.to_string())
                    .await
                    .unwrap();
            }
            assert!(
                r.lander
                    .build_movement(LINUX_BUILD)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        "linux" | "macos" | "rewrite" => {
            let platform = if change == "rewrite" { "linux" } else { change };
            let key = verdict_key(&t.repo, t.pr, platform, &t.head, &t.main, r.rev);
            r.credential(&r.builder)
                .await
                .verdict_put(&key, &format!("{} {} fail", t.head, t.main))
                .await
                .unwrap();
            if change == "rewrite" {
                r.protect(t, platform).await;
            }
        }
        _ => panic!("unknown evidence change {change}"),
    }
}

#[tokio::test]
async fn owner_dispatch_never_combines_passes_from_different_times() {
    use crate::land::check::dispatch_fixture::AFTER_START_PUSH;
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&t.head).await;
    r.command(&t, Action::Request(seq)).await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(AFTER_START_PUSH.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed dispatch"),
        _ = barrier.wait() => {}
    }
    Box::pin(change_evidence(&r, &t, "macos")).await;
    let between = r
        .lander
        .pause_write_fixture(&format!("after-read:run.{LINUX_BUILD}"), 0);
    let mut dispatch = Box::pin(async {
        tokio::join!(barrier.wait(), pass);
    });
    tokio::select! {
        _ = &mut dispatch => panic!("missed Linux read"),
        _ = between.wait() => {}
    }
    Box::pin(change_evidence(&r, &t, "linux")).await;
    r.protect(&t, "macos").await;
    tokio::join!(between.wait(), dispatch);
    r.untouched().await;
    assert!(r.fx.repos.staged(7).is_some());
    Box::pin(r.round()).await;
    r.untouched().await;
}

#[tokio::test]
async fn owner_dispatch_binds_review_contributors_across_scoped_holds() {
    use crate::land::check::dispatch_fixture::OWNER_BEFORE_SCOPED_HOLDS;
    Box::pin(change_before_authorization(
        &OWNER_BEFORE_SCOPED_HOLDS,
        SOL.0,
    ))
    .await;
}

#[tokio::test]
async fn owner_dispatch_binds_build_passes_across_final_guard() {
    use crate::land::check::dispatch_fixture::OWNER_BEFORE_FINAL_GUARD;
    Box::pin(change_before_authorization(
        &OWNER_BEFORE_FINAL_GUARD,
        "linux",
    ))
    .await;
}

#[tokio::test]
async fn owner_dispatch_binds_scope_and_notes_across_final_guard() {
    use crate::land::check::dispatch_fixture::{
        OWNER_BEFORE_FINAL_GUARD, OWNER_BEFORE_LEASE_REFRESH, OWNER_GUARD_COMPLETE,
    };
    for point in [
        &OWNER_BEFORE_FINAL_GUARD,
        &OWNER_GUARD_COMPLETE,
        &OWNER_BEFORE_LEASE_REFRESH,
    ] {
        for change in [
            "hold",
            "drain",
            "Sol role",
            "Sol model",
            "Astra finding",
            "forge hold",
        ] {
            Box::pin(change_before_authorization(point, change)).await;
        }
    }
}

#[tokio::test]
async fn owner_lease_refresh_preserves_protection_and_independence() {
    use crate::land::check::dispatch_fixture::OWNER_BEFORE_LEASE_REFRESH;
    for change in [
        "linux",
        "macos",
        "rewrite",
        SOL.0,
        ASTRA.0,
        "unrelated seat",
    ] {
        Box::pin(change_before_authorization(
            &OWNER_BEFORE_LEASE_REFRESH,
            change,
        ))
        .await;
    }
}

#[tokio::test]
async fn owner_lease_refresh_binds_reviewer_runtime_and_effort() {
    use crate::land::check::dispatch_fixture::{
        AFTER_REVIEW_CHECKS, BEFORE_REVIEW_LEASE_REFRESH, OWNER_BEFORE_LEASE_REFRESH,
    };
    for point in [
        &AFTER_REVIEW_CHECKS,
        &BEFORE_REVIEW_LEASE_REFRESH,
        &OWNER_BEFORE_LEASE_REFRESH,
    ] {
        for change in ["runtime", "effort"] {
            let (mut r, t) = Box::pin(Rig::owner_pr(false)).await;
            r.fx.fake
                .set(|s| s.set_labels(t.task, &["complexity:complex"]));
            let seq = Box::pin(r.register(&t)).await;
            r.protect(&t, "linux").await;
            r.protect(&t, "macos").await;
            let seat = if change == "runtime" {
                Box::pin(super::review_neon::approved_first(&mut r)).await;
                "r3"
            } else {
                r.review(&t.head, ASTRA).await;
                ASTRA.0
            };
            let original = r.b.hosts().await.unwrap().pop().unwrap();
            let reviewer = original
                .seats
                .iter()
                .position(|s| s.seat.as_str() == seat)
                .unwrap();
            let request = r.command(&t, Action::Request(seq)).await.unwrap();

            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let mut pass = Box::pin(point.scope(barrier.clone(), r.round()));
            tokio::select! {
                _ = &mut pass => panic!("missed owner lease refresh"),
                _ = barrier.wait() => {}
            }
            let position = r.b.notes_window().await.unwrap();
            let mut changed = original.clone();
            if change == "runtime" {
                changed.seats[reviewer].runtime = hgl_ai_proto::Runtime::Codex;
            } else {
                changed.seats[reviewer].effort = Some("low".into());
            }
            r.b.host_put(&changed).await.unwrap();
            assert_eq!(r.b.notes_window().await.unwrap(), position);
            tokio::join!(barrier.wait(), pass);
            assert_eq!(r.fx.repos.main(), r.fx.repos.base, "{change}");
            r.untouched().await;
            assert!(r.fx.repos.staged(7).is_some());
            // Both changes stop the in-flight dispatch. Only effort conflicts
            // with a stamped field when the next round re-reads the receipt.
            assert_eq!(r.records().await[0]["state"], "waiting");
            if change == "effort" && std::ptr::eq(point, &AFTER_REVIEW_CHECKS) {
                // Retrying while the reviewer is ineligible permanently refuses
                // this owner request. Restoring eligibility cannot reopen it.
                Box::pin(r.round()).await;
                r.untouched().await;
                assert_eq!(r.records().await[0]["state"], "refused");
                r.b.host_put(&original).await.unwrap();
                Box::pin(r.round()).await;
                r.untouched().await;
                let replacement = Box::pin(r.register(&t)).await;
                let fresh = r.command(&t, Action::Request(replacement)).await.unwrap();
                Box::pin(r.round()).await;
                let mut records = r.records().await;
                records.sort_by_key(|r| r["seq"].as_u64().unwrap());
                assert_eq!(records.len(), 2);
                assert_eq!(records[0]["seq"], request);
                assert_eq!(records[0]["state"], "refused");
                assert_eq!(records[1]["seq"], fresh);
                assert_eq!(records[1]["state"], "landed");
                let main = assert_landed_once(&r.fx, 7, &t.main);
                assert_eq!(r.fx.repos.landings(), 1);
                assert_eq!(logged_for(&r.b, &t.repo, 7).await, [main]);
                continue;
            } else if change == "effort" {
                // A deferred request can still land after eligibility returns.
                r.b.host_put(&original).await.unwrap();
            }
            Box::pin(r.round()).await;
            r.assert_once_for(&[42, 7]).await;
        }
    }
}

#[tokio::test]
async fn owner_dispatch_requires_the_same_lease_through_evidence_revalidation() {
    use crate::land::check::dispatch_fixture::OWNER_GUARD_COMPLETE;
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&t.head).await;
    r.command(&t, Action::Request(seq)).await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(OWNER_GUARD_COMPLETE.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed owner dispatch guard"),
        _ = barrier.wait() => {}
    }
    let position = r.b.notes_window().await.unwrap();
    let successor = super::reconciliation::take_over(&r).await;
    assert_eq!(r.b.notes_window().await.unwrap(), position);
    tokio::join!(barrier.wait(), pass);
    successor.confirm("checking owner takeover").await.unwrap();
    r.untouched().await;
    assert!(r.fx.repos.staged(7).is_some());
    successor.release().await;
    Box::pin(r.round()).await;
    r.assert_once_for(&[42, 7]).await;
}

#[tokio::test]
async fn owner_dispatch_needs_readable_hosts_and_stable_controller_scope() {
    use crate::land::check::dispatch_fixture::OWNER_GUARD_COMPLETE;
    for change in ["unreadable host", "controller host", "unrelated seat"] {
        Box::pin(change_before_authorization(&OWNER_GUARD_COMPLETE, change)).await;
    }
}

#[tokio::test]
async fn owner_dispatch_rechecks_forge_evidence() {
    use crate::land::check::dispatch_fixture::{
        OWNER_BEFORE_FINAL_GUARD, OWNER_BEFORE_LEASE_REFRESH, OWNER_GUARD_COMPLETE,
    };
    for point in [
        &OWNER_BEFORE_LEASE_REFRESH,
        &OWNER_GUARD_COMPLETE,
        &OWNER_BEFORE_FINAL_GUARD,
    ] {
        for change in ["thread", "label", "author"] {
            Box::pin(change_before_authorization(point, change)).await;
        }
    }
    Box::pin(change_before_authorization(
        &OWNER_BEFORE_LEASE_REFRESH,
        "task class",
    ))
    .await;
}

#[tokio::test]
async fn owner_refresh_keeps_neon_independent_and_hosted_checks_current() {
    use crate::land::check::dispatch_fixture::OWNER_BEFORE_LEASE_REFRESH;
    for change in ["r3", "Neon finding", "hosted failure"] {
        Box::pin(change_before_authorization(
            &OWNER_BEFORE_LEASE_REFRESH,
            change,
        ))
        .await;
    }
}

async fn change_before_authorization(
    point: &'static tokio::task::LocalKey<Arc<tokio::sync::Barrier>>,
    change: &str,
) {
    let (mut r, t) = Box::pin(Rig::owner_pr(false)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    if matches!(change, "r3" | "Neon finding" | "hosted failure") {
        let gate = r.s.gates.get_mut("alpha").unwrap();
        gate.hosted = hgl_ai_config::github::HostedChecks::Required;
        gate.checks = vec!["build".into()];
        r.fx.fake.set(|s| {
            s.statuses.insert(
                t.head.clone(),
                vec![json!({"id":1,"context":"build","status":"success"})],
            );
        });
        Box::pin(super::review_neon::approved_first(&mut r)).await;
    } else {
        r.review(&t.head, reviewer_for_change(change)).await;
    }
    r.command(&t, Action::Request(seq)).await.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(point.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed owner authorization for {change}"),
        _ = barrier.wait() => {}
    }
    let position = r.b.notes_window().await.unwrap();
    Box::pin(change_evidence(&r, &t, change)).await;
    assert_eq!(
        r.b.notes_window().await.unwrap() != position,
        matches!(change, "Astra finding" | "Neon finding")
    );
    tokio::join!(barrier.wait(), pass);
    if matches!(change, "unrelated seat" | "task class") {
        r.assert_once_for(&[42, 7]).await;
        return;
    }
    assert_eq!(
        r.fx.repos.main(),
        r.fx.repos.base,
        "primary moved after {change}"
    );
    r.untouched().await;
    assert!(r.fx.repos.staged(7).is_some());
    assert_eq!(r.records().await[0]["state"], "waiting");
    Box::pin(r.round()).await;
    if matches!(change, "controller host" | "rewrite") {
        // Only a fresh decision may use the changed but eligible evidence.
        r.assert_once_for(&[42, 7]).await;
        return;
    }
    r.untouched().await;
}

#[tokio::test]
async fn owner_evidence_must_survive_the_final_dispatch_guard() {
    use crate::land::check::dispatch_fixture::OWNER_GUARD_COMPLETE;
    for change in [
        SOL.0,
        ASTRA.0,
        "linux",
        "macos",
        "recipe",
        "displaced builder",
        "run handoff",
        "rewrite",
        "withdraw before Notes",
    ] {
        let (r, t) = Box::pin(Rig::owner_pr(false)).await;
        let seq = Box::pin(r.register(&t)).await;
        r.protect(&t, "linux").await;
        r.protect(&t, "macos").await;
        r.review(&t.head, reviewer_for_change(change)).await;
        r.command(&t, Action::Request(seq)).await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut pass = Box::pin(OWNER_GUARD_COMPLETE.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch for {change}"),
            _ = barrier.wait() => {}
        }
        if change == "withdraw before Notes" {
            let console = r.credential(&r.console).await;
            let held =
                console.pause_write_fixture(&Seat::new("lander").unwrap().owner_subject(), 0);
            let mut withdrawal = Box::pin(owner::publish(
                &console,
                &r.s,
                "Owner".into(),
                t.clone(),
                Action::Withdraw(seq),
            ));
            // Lose the console after the generation change but before the
            // audit note can change the Notes watermark.
            tokio::select! {
                _ = &mut withdrawal => panic!("missed withdrawal"),
                _ = held.wait() => {}
            }
        } else {
            Box::pin(change_evidence(&r, &t, change)).await;
        }
        tokio::join!(barrier.wait(), pass);
        r.no_landing().await;
        assert!(r.fx.repos.staged(7).is_some());
        Box::pin(r.round()).await;
        match change {
            // A fresh decision can use the newly restored pair of passes.
            "rewrite" => r.assert_once_for(&[42, 7]).await,
            "run handoff" => {
                r.no_landing().await;
                assert_eq!(
                    r.b.build_keys("run.").await.unwrap(),
                    [hgl_ai_proto::build::run_key(LINUX_BUILD)]
                );
            }
            _ => r.untouched().await,
        }
    }
}

#[tokio::test]
async fn owner_protection_is_rechecked_at_dispatch() {
    use crate::land::check::dispatch_fixture::AFTER_START_PUSH;
    for change in ["withdraw", "failed build", "hold", "new contributor"] {
        let (r, t) = Box::pin(Rig::owner_pr(false)).await;
        let seq = Box::pin(r.register(&t)).await;
        r.protect(&t, "linux").await;
        r.protect(&t, "macos").await;
        r.receipt(&t.head).await;
        r.command(&t, Action::Request(seq)).await.unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut pass = Box::pin(AFTER_START_PUSH.scope(barrier.clone(), r.round()));
        tokio::select! {
            _ = &mut pass => panic!("missed dispatch: {:?}",r.records().await),
            _ = barrier.wait() => {}
        }
        match change {
            "withdraw" => {
                r.command(&t, Action::Withdraw(seq)).await.unwrap();
            }
            "failed build" => r.verdict(&t.main, "fail").await,
            "new contributor" => {
                crate::authors::record(&r.b, "alpha", 42, [42], [hgl_ai_proto::Family::Claude])
                    .await
                    .unwrap()
            }
            _ => r.fx.fake.set(|s| s.set_labels(7, &["hold"])),
        }
        tokio::join!(barrier.wait(), pass);
        assert!(r.fx.repos.staged(7).is_some());
        r.untouched().await;
        Box::pin(r.round()).await;
        r.untouched().await;
    }
}

#[tokio::test]
async fn owner_authority_preserves_the_ordinary_review_round() {
    use super::review_neon::{MODEL, neon, report};
    use crate::land::check::Status;
    use hgl_ai_proto::Verdict;
    #[derive(Debug)]
    enum Round {
        Sol,
        Astra,
        StaleAstra,
        Neon,
        Finding,
    }
    use Round::*;
    for (class, reviews, expected) in [
        ("complex", &[Neon][..], true),
        ("complex", &[], false),
        ("complex", &[Sol], true),
        ("complex", &[Sol, Astra], true),
        ("standard", &[Sol], true),
        ("simple", &[Sol], true),
        ("complex", &[Astra], true),
        ("complex", &[StaleAstra], false),
        ("complex", &[Sol, StaleAstra], true),
        ("complex", &[Sol, Finding], false),
        ("complex", &[Finding, Sol], true),
        ("complex", &[Neon, Finding], false),
        ("complex", &[Sol, Neon], true),
        ("complex", &[Sol, Astra, Finding], false),
    ] {
        let (mut r, t) = Box::pin(Rig::owner_pr(false)).await;
        r.fx.fake
            .set(|s| s.set_labels(t.task, &[&format!("complexity:{class}")]));
        let registration = Box::pin(r.register(&t)).await;
        r.protect(&t, "linux").await;
        r.protect(&t, "macos").await;
        r.s.gates
            .get_mut("alpha")
            .unwrap()
            .reviewer_keys
            .insert("r3".into(), r.seat.nkey_public().unwrap());
        let mut host = r.b.hosts().await.unwrap().pop().unwrap();
        let mut agy = host.seats[0].clone();
        agy.seat = Seat::new("r3").unwrap();
        agy.runtime = hgl_ai_proto::Runtime::Agy;
        agy.family = hgl_ai_proto::Family::Gemini;
        agy.model = MODEL.into();
        host.seats.push(agy);
        r.b.host_put(&host).await.unwrap();
        for review in reviews {
            match review {
                Sol => r.review(&t.head, SOL).await,
                Astra => r.review(&t.head, ASTRA).await,
                StaleAstra => r.review(&t.main, ASTRA).await,
                Neon => {
                    neon(&r, Verdict::Clean).await;
                }
                Finding => {
                    neon(&r, Verdict::Findings).await;
                }
            }
        }
        let ordinary = Box::pin(report(&r)).await;
        let clean =
            ordinary.lines[1].status == Status::Holds && ordinary.lines[3].status == Status::Holds;
        assert_eq!(clean, expected, "{class} {reviews:?} {}", ordinary.text());
        assert_ne!(ordinary.lines[6].status, Status::Holds);
        r.command(&t, Action::Request(registration)).await.unwrap();
        Box::pin(r.round()).await;
        if expected {
            r.assert_once_for(&[42, 7]).await;
        } else {
            r.untouched().await;
            assert!(r.fx.repos.staged(7).is_none(), "{class} {reviews:?}");
        }
    }
}

#[tokio::test]
async fn owner_protection_spans_the_shared_review_refresh() {
    use crate::land::check::dispatch_fixture::BEFORE_REVIEW_LEASE_REFRESH;
    for change in [
        SOL.0,
        ASTRA.0,
        "rewrite",
        "macos",
        "thread",
        "label",
        "task class",
        "hold",
        "forge hold",
        "Astra finding",
        "unrelated seat",
    ] {
        Box::pin(change_before_authorization(
            &BEFORE_REVIEW_LEASE_REFRESH,
            change,
        ))
        .await;
    }
}

// The owner dispatch reads the delivery of another pull request that claims
// a target copy's source, so it folds the same evidence as the land check
// and lands on an unchanged inbox (hgl-ai#2588; r3 review 11696 item 4).
#[tokio::test]
async fn owner_dispatch_folds_a_cross_pull_request_claim_as_the_land_check() {
    let (r, t) = Box::pin(Rig::owner_pr(true)).await;
    let seq = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&r.head).await;
    // An original on #8 at the same head, then its routing copy renamed to
    // #7 as a finding: the #8 original claims the source.
    r.review_for(8, &r.head, SOL).await;
    let (notes, _) = r.b.read_page(&r.s.review_inboxes(), 1, 1000).await.unwrap();
    let other = notes
        .iter()
        .rev()
        .find(|n| crate::state::parse_receipt(&n.note.body).is_some_and(|b| b.pr == 8))
        .unwrap();
    let mut copy = other.note.clone();
    copy.recipient = r.s.coord_seat.clone();
    copy.issue = 7;
    let mut body = crate::state::parse_receipt(&copy.body).unwrap();
    body.pr = 7;
    body.verdict = hgl_ai_proto::Verdict::Findings;
    copy.body = serde_json::to_string(&body).unwrap();
    r.b.send_with_id(&copy, &format!("coord-routing-{}", other.seq))
        .await
        .unwrap();
    Box::pin(r.round()).await;
    assert!(r.records().await.is_empty());
    r.command(&t, Action::Request(seq)).await.unwrap();
    Box::pin(r.round()).await;
    r.assert_once_for(&[42, 7]).await;
}
