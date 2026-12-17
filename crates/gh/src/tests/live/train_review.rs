//! Exercise the real train gate before and after a divergent main advance.
use super::*;
use crate::train::{CarGate, GateAdapter, Inspect};
use hgl_ai_proto::{Family, ReceiptKind, Verdict};

#[tokio::test]
async fn moved_gpt_car_renews_before_a_clean_divergent_merge() {
    Box::pin(divergent(true, false, Signer::None)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_an_ordinary_admitted_head() {
    Box::pin(divergent(false, false, Signer::None)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_resolved_findings_but_leaves_on_later_findings() {
    Box::pin(divergent(true, true, Signer::None)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_a_clean_excluded_by_required_architect_signoff() {
    Box::pin(divergent(false, false, Signer::After)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_signer_first_legacy_clean() {
    Box::pin(divergent(false, true, Signer::BeforeLegacy)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_signer_first_stamped_clean() {
    Box::pin(divergent(false, true, Signer::BeforeStamped)).await;
}

#[tokio::test]
async fn moved_gpt_car_preserves_resolution_before_signoff() {
    Box::pin(divergent(false, true, Signer::After)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_when_owner_approves_after_excluded_clean() {
    Box::pin(divergent(true, true, Signer::LateOwner)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_when_a_repeat_silently_dismisses_the_prior_approval() {
    Box::pin(divergent(true, true, Signer::EarlyOwner)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_bulk_dismissal_and_silent_restore() {
    Box::pin(divergent(true, true, Signer::BulkRestore)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_intervening_rejection_is_deleted() {
    Box::pin(divergent(true, true, Signer::DeletedRejection)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_when_rejection_races_receipt_publication() {
    Box::pin(divergent(true, true, Signer::RacingRejection)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_legacy_findings_after_deletion_and_repeat() {
    Box::pin(divergent(true, true, Signer::LegacyDeletion)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_deletion_and_silent_restore() {
    Box::pin(divergent(true, true, Signer::DeletedThenRestored)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_when_owner_publishes_an_old_draft_after_clean() {
    Box::pin(divergent(true, true, Signer::LateDraft)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_without_owner_publication_evidence() {
    Box::pin(divergent(true, true, Signer::MissingEvent)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_after_late_dismissal_and_repeat_approval() {
    Box::pin(divergent(true, true, Signer::DismissAndRepeat)).await;
}

#[tokio::test]
async fn moved_gpt_car_renews_after_late_dismissal_without_repeat() {
    Box::pin(divergent(true, true, Signer::DismissAfter)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_early_dismissal_and_late_restore() {
    Box::pin(divergent(true, true, Signer::RestoreAfter)).await;
}

#[tokio::test]
async fn moved_gpt_car_keeps_findings_after_early_dismissal() {
    Box::pin(divergent(true, true, Signer::DismissBefore)).await;
}

enum Signer {
    RacingRejection,
    DeletedRejection,
    DeletedThenRestored,
    LegacyDeletion,
    BulkRestore,
    DismissAfter,
    DismissAndRepeat,
    DismissBefore,
    RestoreAfter,
    LateDraft,
    MissingEvent,
    LateOwner,
    EarlyOwner,
    None,
    BeforeLegacy,
    BeforeStamped,
    After,
}

async fn divergent(author_merge: bool, findings: bool, order: Signer) {
    let architect = !matches!(order, Signer::None);
    let prior_approval = matches!(
        order,
        Signer::EarlyOwner | Signer::DismissAfter | Signer::DismissAndRepeat
    );
    let early_dismissal = matches!(
        order,
        Signer::DismissBefore | Signer::RestoreAfter | Signer::BulkRestore
    );
    let still_dismissed = matches!(order, Signer::DismissBefore | Signer::DismissAfter);
    let deleted = matches!(
        order,
        Signer::DeletedRejection
            | Signer::DeletedThenRestored
            | Signer::LegacyDeletion
            | Signer::RacingRejection
    );
    let carried = deleted
        || prior_approval
        || early_dismissal
        || matches!(
            order,
            Signer::LateOwner | Signer::LateDraft | Signer::MissingEvent
        );
    let signer_first = carried || matches!(order, Signer::BeforeLegacy | Signer::BeforeStamped);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let url = path.to_str().unwrap();
    git(path, &["init", "--quiet", "--template=", "-b", "main"]);
    let commit = |file: &str| {
        std::fs::write(path.join(file), file).unwrap();
        git(path, &["add", file]);
        git(path, &["commit", "-qm", file]);
        git(path, &["rev-parse", "HEAD"])
    };
    let a = commit("a");
    let b = commit("b");
    git(path, &["switch", "-c", "side"]);
    let side = commit("side");
    git(
        path,
        &["switch", "-c", "car", if author_merge { &a } else { &b }],
    );
    let own = commit("change");
    if author_merge {
        git(path, &["merge", "--no-ff", "--no-edit", "main"]);
    }
    let head = git(path, &["rev-parse", "HEAD"]);
    git(path, &["switch", "main"]);
    let (hub, bus) = review_hub().await;
    let fx = crate::testutil::forgejo::Fixture::with_clone_url("alpha", url);
    let mut s = fx.s.clone();
    authorize_review_hub(&hub, &bus, &mut s);
    let rules = s.gates.entry("alpha".into()).or_default();
    rules.train = true;
    rules.owner_bar = architect;
    rules.hosted = hgl_ai_config::github::HostedChecks::Advisory;
    fx.api.set(|r| {
        super::super::forgejo::auto_land(r, 7, &head, &b);
        r.commit(&b, &a);
        r.commit(&side, &b);
        if author_merge {
            r.commit(&own, &a);
            if carried {
                r.file(&own, "change", "change");
                r.file(&b, "b", "b");
                r.file(&head, "change", "change");
                r.file(&head, "b", "b");
            }
            r.parents.insert(head.clone(), vec![own.clone(), b.clone()]);
        }
    });
    register_author(&bus, "alpha", Family::Gpt).await;
    crate::authors::record(&bus, "alpha", 7, [980], [Family::Gpt])
        .await
        .unwrap();
    let model = "gpt-6.2-sol";
    review_host(
        &bus,
        &[
            ("r1", "reviewer", "gpt", model),
            ("arch", "architect", "gpt", model),
            ("r2", "reviewer", "gemini", "gemini-4-neon"),
        ],
    )
    .await;
    let mut car = test_car(7, &head);
    if author_merge {
        car.own = own;
        car.merge = Some(train::MergeKind::Author);
        car.ahead = Some(b.clone());
        car.review_asked = Some(head.clone());
    }
    let lock = LandLock::acquire(&bus, "alpha", "test", Duration::ZERO)
        .await
        .unwrap();
    let mut snapshot = train::read(&bus, "alpha").await.unwrap();
    snapshot.train.cars.push(car.clone());
    train::write(&bus, "alpha", &lock, &mut snapshot)
        .await
        .unwrap();
    let gate = GateAdapter {
        gh: &fx.gh,
        settings: &s,
        bus: &bus,
        repo: "alpha",
        url,
        builds: None,
    };
    let inspect = async |main: &str| fx.run(Box::pin(gate.inspect(&car, main))).await.unwrap();
    let pass = async |dry| {
        let mut saved = train::read(&bus, "alpha").await.unwrap();
        fx.run(Box::pin(train::step_existing(
            &fx.gh,
            &s,
            &bus,
            "alpha",
            &lock,
            &mut saved,
            &gate,
            &[],
            url,
            dry,
        )))
        .await
        .unwrap()
        .lines
    };
    let assign = async |seat: &str| {
        let mut ask = Note::new(
            s.controller.clone(),
            Seat::new(seat).unwrap(),
            Kind::Review,
            "full",
        );
        ask.head = Some(head.clone());
        ask.repo = Some("alpha".into());
        ask.issue = 7;
        crate::routing::stamp_review(&bus, &s, &mut ask)
            .await
            .unwrap();
        bus.send(&ask).await.unwrap().seq
    };
    let request = assign("r1").await;
    const BEFORE: &str = "2001-01-01T00:00:00Z";
    const AFTER: &str = "2099-01-01T00:00:00Z";
    let review = |id: u64, opened: &str, published: Option<&str>| {
        fx.api.set(|r| {
            r.reviews.retain(|(_, v, _)| v["id"] != id);
            // A fresh decisive review silently dismisses this owner's earlier decisions.
            if published.is_some() && !matches!(order, Signer::LateDraft | Signer::MissingEvent) {
                for (pr, v, _) in &mut r.reviews {
                    if *pr == 7 && v["user"]["login"] == s.owner && v["state"] == "APPROVED" {
                        v["dismissed"] = true.into();
                    }
                }
            }
            r.reviews.push((
                7,
                serde_json::json!({
                    "id": id, "user": {"login": s.owner},
                    "state": if published.is_some() { "APPROVED" } else { "PENDING" },
                    "commit_id": head, "submitted_at": opened, "updated_at": published, "comments_count": 0
                }),
                serde_json::Value::Null,
            ));
            if let Some(at) = published
                && !matches!(order, Signer::MissingEvent)
            {
                r.issue(7).timeline.push(serde_json::json!({
                    "id": id + 100, "type": "review", "review_id": id,
                    "user": {"login": s.owner}, "created_at": at
                }));
            }
        });
    };
    if findings && architect {
        assign("r2").await;
    }
    let reject = || {
        let at = "2002-01-01T00:00:00Z";
        review(2, at, Some(at));
        fx.api.set(|r| {
            r.reviews.last_mut().unwrap().1["state"] = "REQUEST_CHANGES".into();
        });
    };
    let observe = async |n: &Note| {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
            Box::pin(crate::gate::receipt_owner_approval(&forge, &s, n)).await
        })
        .await
    };
    let send = async |verdict, revision: &str, signer: &str| {
        let mut r = state::parse_receipt(&fixture("receipt.json")).unwrap();
        r.head.clone_from(&head);
        r.main = revision.into();
        r.family = Family::Gpt;
        r.model = model.into();
        r.reviewer = Seat::new(signer).unwrap();
        r.verdict = verdict;
        if signer == "r2" {
            r.family = Family::Gemini;
            r.model = "gemini-4-neon".into();
        }
        if signer == "arch" {
            r.kind = ReceiptKind::Signoff;
            if carried {
                r.head.clone_from(&car.own);
            }
        }
        let mut n = Note::new(
            r.reviewer.clone(),
            s.controller.clone(),
            Kind::Receipt,
            serde_json::to_string(&r).unwrap(),
        );
        n.head = Some(r.head.clone());
        n.repo = Some("alpha".into());
        n.issue = 7;
        if signer == "r1"
            && !matches!(order, Signer::LegacyDeletion)
            && (carried || matches!(order, Signer::BeforeStamped))
        {
            n.receipt_identity = Some((hgl_ai_proto::Role::Reviewer, "gpt".into(), model.into()));
            n.receipt_checkout = Some(Box::new(hgl_ai_proto::ReviewCheckout {
                owner_approval: None,
                stream: Some(bus.notes_tail().await.unwrap().0),
                request,
                base: "origin/main".into(),
                main: revision.into(),
            }));
            let observed = observe(&n).await.map(|(id, _)| id);
            let racing = matches!(order, Signer::RacingRejection);
            assert_eq!(observed, (prior_approval || racing).then_some(1));
            n.receipt_checkout.as_mut().unwrap().owner_approval = observed;
            if racing {
                reject();
            }
        }
        let sent = bus.send(&n).await.unwrap();
        if n.receipt_checkout
            .as_ref()
            .is_some_and(|c| c.owner_approval.is_some())
        {
            let after = observe(&n).await;
            assert_eq!(after.is_some(), prior_approval);
            Box::pin(bus.publish_receipt_event(&n, sent, after))
                .await
                .unwrap();
        }
        sent.seq
    };
    if signer_first {
        send(Verdict::Clean, &b, "arch").await;
    }
    if findings {
        send(Verdict::Findings, &b, if architect { "r2" } else { "r1" }).await;
    }
    if findings && (!architect || signer_first) {
        assert_eq!(
            inspect(&b).await,
            CarGate::Failed(crate::gate::GateFailure::Findings)
        );
    }
    let set_dismissed = |id: u64, flag: bool, at: &str| {
        fx.api.set(|r| {
            let (_, v, _) = r
                .reviews
                .iter_mut()
                .find(|(_, v, _)| v["id"] == id)
                .unwrap();
            v["dismissed"] = flag.into();
            v["updated_at"] = at.into();
            // Restoration changes the flag without publishing an event.
            if flag {
                if matches!(order, Signer::BulkRestore) {
                    // priors:true also dismisses the newer decision. Only the
                    // targeted older review ID appears on the timeline.
                    let (_, other, _) =
                        r.reviews.iter_mut().find(|(_, v, _)| v["id"] == 2).unwrap();
                    other["dismissed"] = true.into();
                }
                r.issue(7).timeline.push(serde_json::json!({
                    "id": 111, "type": "dismiss_review", "review_id": id,
                    "user": {"login": "admin"}, "created_at": at
                }));
            }
        });
    };
    if prior_approval || early_dismissal || deleted {
        review(1, BEFORE, Some(BEFORE));
    }
    if deleted && !matches!(order, Signer::RacingRejection) {
        reject();
    }
    if matches!(order, Signer::BulkRestore) {
        review(2, "2001-06-01T00:00:00Z", Some("2001-06-01T00:00:00Z"));
    }
    if early_dismissal {
        set_dismissed(1, true, "2002-01-01T00:00:00Z");
    }
    let draft = matches!(order, Signer::LateDraft | Signer::MissingEvent);
    if draft {
        review(2, BEFORE, None);
    }
    let clean = send(Verdict::Clean, &b, "r1").await;
    if carried {
        if !prior_approval {
            assert_eq!(
                inspect(&b).await,
                CarGate::Failed(crate::gate::GateFailure::Findings)
            );
        }
        if matches!(order, Signer::DismissAfter | Signer::DismissAndRepeat) {
            assert_eq!(inspect(&b).await, CarGate::Ready);
            set_dismissed(1, true, "2098-01-01T00:00:00Z");
            assert_eq!(
                inspect(&b).await,
                CarGate::Failed(crate::gate::GateFailure::Findings)
            );
        }
        if deleted {
            // Deletion removes the rejecting decision and its timeline
            // entry, leaving only the silently dismissed first approval.
            fx.api.set(|r| {
                r.reviews.retain(|(_, v, _)| v["id"] != 2);
                r.issue(7).timeline.retain(|v| v["review_id"] != 2);
            });
            if matches!(order, Signer::DeletedThenRestored) {
                set_dismissed(1, false, AFTER);
            } else {
                review(3, AFTER, Some(AFTER));
            }
        } else if matches!(order, Signer::BulkRestore) {
            set_dismissed(2, false, AFTER);
        } else if matches!(order, Signer::RestoreAfter) {
            set_dismissed(1, false, AFTER);
        } else if !still_dismissed {
            // A pending Forgejo review retains its original submitted_at.
            review(
                if draft { 2 } else { 3 },
                if draft { BEFORE } else { AFTER },
                Some(AFTER),
            );
        }
    }
    let ready = async |tip: &str| {
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &s, "alpha").unwrap();
            let hosts = bus.hosts().await.unwrap();
            let reviewers = crate::gate::policy::StageReviewers {
                settings: &s,
                hosts: &hosts,
                bus: Some(&bus),
                repo: "alpha",
            };
            let turns = Box::pin(reviewers.requests(
                &bus,
                7,
                &head,
                &Default::default(),
                &forge,
                &mut None,
            ))
            .await
            .unwrap();
            assert_eq!(turns.answered, clean);
            assert_eq!(turns.excluded.contains(&Family::Gpt), still_dismissed);
            assert_eq!(turns.objection, !prior_approval);
            assert_eq!(turns.blocked(), !prior_approval);
            assert_eq!(
                turns
                    .covered(&forge, "alpha", tip, |_| false)
                    .await
                    .unwrap(),
                tip == b && !still_dismissed
            );
        })
        .await;
    };
    if carried {
        Box::pin(ready(&b)).await;
    }
    let current = if architect && !carried {
        if !signer_first {
            send(Verdict::Clean, &b, "arch").await;
        }
        // Outside the configured paths the signer adds no exclusion.
        let http = super::super::git_http::GitHttp::start(path.join(".git")).await;
        let mut unprotected = s.clone();
        unprotected
            .resolved_repos
            .get_mut("alpha")
            .unwrap()
            .clone_url
            .clone_from(&http.url);
        unprotected.gates.get_mut("alpha").unwrap().signoff_paths = vec!["elsewhere/".into()];
        let outside = GateAdapter {
            settings: &unprotected,
            ..gate
        };
        assert_eq!(
            fx.run(Box::pin(outside.inspect(&car, &b))).await.unwrap(),
            CarGate::Ready
        );
        fx.run(async {
            let forge = crate::forge::for_repo(&fx.gh, &unprotected, "alpha").unwrap();
            let hosts = bus.hosts().await.unwrap();
            let reviewers = crate::gate::policy::StageReviewers {
                settings: &unprotected,
                hosts: &hosts,
                bus: Some(&bus),
                repo: "alpha",
            };
            let turns = Box::pin(reviewers.requests(
                &bus,
                7,
                &head,
                &Default::default(),
                &forge,
                &mut None,
            ))
            .await
            .unwrap();
            assert!(turns.covered(&forge, "alpha", &b, |_| false).await.unwrap());
        })
        .await;
        b.clone()
    } else {
        if !still_dismissed {
            assert_eq!(inspect(&b).await, CarGate::Ready);
        }
        let c = commit("independent");
        fx.api.set(|r| {
            r.commit(&c, &b);
            r.main.clone_from(&c);
        });
        if findings && !carried {
            // A later off-main clean must not hide the earlier valid
            // resolution at B when deciding whether to renew at C.
            send(Verdict::Clean, &car.own, "r1").await;
        }
        assert!(matches!(
            crate::land::history::predict_position(url, &head, &c, None)
                .await
                .unwrap(),
            crate::land::history::Prediction::Clean(_)
        ));
        c
    };
    if carried {
        Box::pin(ready(&current)).await;
    }
    let blocked = inspect(&current).await;
    assert_eq!(
        blocked,
        if findings {
            CarGate::Failed(crate::gate::GateFailure::Findings)
        } else {
            CarGate::Wait
        }
    );
    let notes = async || {
        bus.read_page(std::slice::from_ref(&s.controller), 1, 100)
            .await
            .unwrap()
            .0
            .into_iter()
            .filter(|n| n.note.body.contains("Review handoff:"))
            .count()
    };
    let preview = async || {
        fx.run(Box::pin(train::step(
            &fx.gh, &s, &bus, "alpha", url, true, None,
        )))
        .await
        .unwrap()
        .lines
    };
    if signer_first && !prior_approval {
        assert_eq!(preview().await, ["#7: would leave after gate failure"]);
        assert_eq!(pass(true).await, ["#7: would leave after gate failure"]);
        assert_eq!(pass(false).await, ["#7: left after gate failure"]);
        assert_eq!(notes().await, 0);
        lock.release().await;
        return;
    }
    assert_eq!(preview().await, ["#7: would request review renewal"]);
    assert_eq!(pass(true).await, ["#7: would request review renewal"]);
    assert_eq!(notes().await, 0);
    assert_eq!(pass(false).await, ["#7: requested review renewal"]);
    assert_eq!(pass(false).await, ["#7: gate waiting"]);
    assert_eq!(inspect(&current).await, blocked);
    assert_eq!(notes().await, 1);
    if findings && !architect {
        send(Verdict::Findings, &current, "r1").await;
        assert_eq!(preview().await, ["#7: would leave after gate failure"]);
        send(Verdict::Clean, &side, "r1").await;
        assert_eq!(inspect(&current).await, blocked);
        assert_eq!(preview().await, ["#7: would leave after gate failure"]);
        assert_eq!(pass(true).await, ["#7: would leave after gate failure"]);
        assert_eq!(pass(false).await, ["#7: left after gate failure"]);
        assert_eq!(notes().await, 1);
    }
    lock.release().await;
}
