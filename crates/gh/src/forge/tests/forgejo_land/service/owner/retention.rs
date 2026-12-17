use super::*;

const LONG_REPO: &str = "abcdefghijklmnopqrstuvwxyz-abcdefghijklmnopqrstuvwxyz1";

#[tokio::test]
async fn unrepresentable_task_is_refused_before_any_write() {
    let mut r = Box::pin(Rig::without_verdict(LONG_REPO, true)).await;
    let t = Box::pin(r.owner_target(10)).await;
    assert_eq!(crate::authors::key(LONG_REPO, t.pr).len(), 64);
    assert_eq!(crate::authors::key(LONG_REPO, t.task).len(), 65);
    let filter = Bus::state_filter(&format!("*.{LONG_REPO}."));
    let before = r.b.state_filter_revision(&filter).await.unwrap();
    let notes = r.b.notes_window().await.unwrap();
    let result = r.command(&t, Action::Register).await;
    assert_eq!(r.b.state_filter_revision(&filter).await.unwrap(), before);
    assert_eq!(r.b.notes_window().await.unwrap(), notes);
    assert!(result.is_err());
}

#[tokio::test]
async fn unusable_retained_registration_does_not_block_other_attribution() {
    let mut r = Box::pin(Rig::without_verdict(LONG_REPO, true)).await;
    let t = Box::pin(r.owner_target(9)).await;
    let valid = r.command(&t, Action::Register).await.unwrap();
    // Reproduce an older console's retained command with a live generation.
    // Its lower PR number would make the coordinator fail before recording 7.
    let (mut notes, _) =
        r.b.read_subjects_page(
            vec![Seat::new("lander").unwrap().owner_subject()],
            valid,
            1,
            None,
        )
        .await
        .unwrap();
    let mut note = notes.pop().unwrap().note;
    let head = r.fx.repos.pull(6, "other.txt");
    r.fx.fake.set(|s| {
        s.pull(6, &head).author = Some(r.fx.owner.clone());
        s.issue(10);
    });
    let mut body: Value = serde_json::from_str(&note.body).unwrap();
    let old = &mut body["registration"];
    old["target"]["pr"] = json!(6);
    old["target"]["task"] = json!(10);
    old["target"]["head"] = json!(head);
    old["target"]["tree"] = json!(git(
        &r.fx.repos.forge,
        &["rev-parse", "refs/pull/6/head^{tree}"]
    ));
    old["generation"] = json!("legacy");
    note.issue = 6;
    note.head = Some(head);
    note.body = body.to_string();
    let console = r.credential(&r.console).await;
    console
        .state_put(&format!("ownland.{LONG_REPO}.6"), "legacy")
        .await
        .unwrap();
    let through = console
        .send_with_id(&note, "legacy-registration")
        .await
        .unwrap()
        .seq;
    for _ in 0..2 {
        Box::pin(r.record_through(through)).await;
        assert!(crate::authors::registered(&r.lander, &t).await.unwrap());
        assert!(
            r.b.state_get(&crate::authors::key(LONG_REPO, 6))
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn unrelated_heartbeat_reuses_one_owner_inbox_scan() {
    use crate::land::check::dispatch_fixture::{OWNER_BEFORE_LEASE_REFRESH, OWNER_INBOX_SCANS};
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let reg = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.review_for(8, &r.fx.repos.head(8), SOL).await;
    let first = r.b.notes_tail().await.unwrap().1 + 1;
    r.receipt(&t.head).await;
    r.command(&t, Action::Request(reg)).await.unwrap();
    let scans = OWNER_INBOX_SCANS
        .scope(Default::default(), async {
            Box::pin(super::dispatch::during_dispatch(
                &r,
                &OWNER_BEFORE_LEASE_REFRESH,
                async {
                    let window = r.b.notes_window().await.unwrap();
                    let before = r.b.landing_evidence_position().await.unwrap();
                    let host = r.b.hosts().await.unwrap().pop().unwrap();
                    r.b.host_put(&host).await.unwrap();
                    assert_ne!(before, r.b.landing_evidence_position().await.unwrap());
                    assert_eq!(window, r.b.notes_window().await.unwrap());
                },
            ))
            .await;
            OWNER_INBOX_SCANS.with(std::cell::RefCell::take)
        })
        .await;
    r.assert_once_for(&[42, 7]).await;
    assert_eq!(scans, [vec![first, first + 1]]);
}

#[tokio::test]
async fn invalid_handle_preserves_an_outstanding_request() {
    let (r, t) = Box::pin(Rig::owner_pr(false)).await;
    let reg = Box::pin(r.register(&t)).await;
    r.protect(&t, "linux").await;
    r.protect(&t, "macos").await;
    r.receipt(&t.head).await;
    r.command(&t, Action::Request(reg)).await.unwrap();
    let before = r.b.state_last("ownland.alpha.7").await.unwrap();
    let notes = r.b.notes_window().await.unwrap();
    let console = r.credential(&r.console).await;
    for action in [Action::Register, Action::Withdraw(reg)] {
        let result = Box::pin(owner::publish(
            &console,
            &r.s,
            "@Owner".into(),
            t.clone(),
            action,
        ))
        .await;
        assert!(result.is_err());
        assert_eq!(r.b.state_last("ownland.alpha.7").await.unwrap(), before);
        assert_eq!(r.b.notes_window().await.unwrap(), notes);
    }
    Box::pin(r.round()).await;
    r.assert_once_for(&[42, 7]).await;
}
