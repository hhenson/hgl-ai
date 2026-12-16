use super::*;
use crate::land::owner::{self, Action, Target};

impl Rig {
    async fn credential(&self, key: &str) -> Bus {
        Bus::connect_with(self.b.url(), hgl_ai_bus::parse_credential(key).unwrap())
            .await
            .unwrap()
    }

    async fn owner_pr(accounts: bool) -> (Self, Target) {
        let mut r = Box::pin(Self::with_accounts(accounts)).await;
        let gate = r.s.gates.get_mut("alpha").unwrap();
        gate.verdicts.push("macos".into());
        gate.small_lines = 0;
        r.fx.fake.set(|s| {
            s.pulls.get_mut(&7).unwrap().author = Some(r.fx.owner.clone());
            s.issue(42);
        });
        // A Ready family but no task, as in the cutover preflight.
        r.b.state_put("authors.alpha.7", "family gpt\n")
            .await
            .unwrap();
        let t = Target {
            repo: "alpha".into(),
            pr: 7,
            head: r.head.clone(),
            main: r.fx.repos.base.clone(),
            tree: git(&r.fx.repos.forge, &["rev-parse", "refs/pull/7/head^{tree}"]),
            task: 42,
            author: Seat::new("operator").unwrap(),
            family: hgl_ai_proto::Family::Gpt,
        };
        (r, t)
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
        let coord = self.credential(&self.coord).await;
        let gh = crate::exec::GhCli::no_github();
        forge::test_transport::CURRENT
            .scope(
                self.fx.fake.clone(),
                Box::pin(crate::authors::record_owner_requests(
                    |repo| forge::for_repo(&gh, &self.s, repo),
                    &self.s,
                    &coord,
                    seq,
                )),
            )
            .await
            .unwrap();
        seq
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
        self.credential(&self.builder)
            .await
            .verdict_put(
                &verdict_key(&t.repo, t.pr, platform, &t.head, &t.main, self.rev),
                &format!(
                    "{} {} pass 20261215-101010-abc123 builder r{} tree={}",
                    t.head, t.main, self.rev, t.tree
                ),
            )
            .await
            .unwrap();
    }

    async fn untouched(&self) {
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
        assert!(self.b.build_keys("run.").await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn owner_request_uses_one_lease_for_one_exact_landing() {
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
    let (arrived, held) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    r.fx.fake
        .on(Method::Post, "pulls/7/merge", 1, Hook::Hold(arrived, wait));
    let mut first = Box::pin(r.round());
    tokio::select! {
        _ = &mut first => panic!("did not merge: {:?} {:?}", r.records().await, r.heartbeat().await),
        result = held => result.unwrap(),
    }
    Box::pin(r.round()).await;
    assert!(matches!(
        crate::lock::LandLock::acquire(&r.lander, "alpha", "peer", std::time::Duration::ZERO).await,
        Err(Error::Locked(_))
    ));
    resume.send(()).unwrap();
    first.await;
    assert!(r.command(&t, Action::Request(seq)).await.is_err());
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
        if case == "old review" {
            r.review(&t.head, SOL).await;
            r.review(&t.main, ASTRA).await;
        } else if case == "old review base" {
            r.review_at(7, &t.head, &"d".repeat(40), SOL).await;
            r.review(&t.head, ASTRA).await;
        } else {
            r.receipt(&t.head).await;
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
