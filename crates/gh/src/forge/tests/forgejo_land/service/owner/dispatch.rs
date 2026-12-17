//! Owner evidence that can change after the request has been staged.
use super::*;
use crate::land::check::dispatch_fixture::{
    AFTER_DISPATCH_QUESTION, OWNER_BEFORE_LEASE_REFRESH, OWNER_BEFORE_SCOPED_HOLDS,
};
use hgl_ai_proto::Family;

#[tokio::test]
async fn registration_and_attribution_fit_the_longest_author_key() {
    // Both one-digit ledgers use all 64 bytes. No verdict is needed to register.
    let repo = "abcdefghijklmnopqrstuvwxyz-abcdefghijklmnopqrstuvwxyz1";
    assert_eq!(crate::authors::key(repo, 7).len(), 64);
    let mut r = Box::pin(Rig::without_verdict(repo, true)).await;
    let t = Box::pin(r.owner_target(9)).await;
    let seq = Box::pin(r.register(&t)).await;
    assert!(crate::authors::registered(&r.lander, &t).await.unwrap());
    r.command(&t, Action::Withdraw(seq)).await.unwrap();
    assert!(r.command(&t, Action::Request(seq)).await.is_err());
}

async fn independent(mixed: bool) -> (Rig, Target) {
    let (mut r, mut t) = Box::pin(Rig::owner_pr(false)).await;
    t.family = Family::Claude;
    if !mixed {
        r.b.state_put("authors.alpha.7", "family claude\n")
            .await
            .unwrap();
    }
    // Keep an older unrelated record when deleting only the review.
    r.review_for(8, &r.fx.repos.head(8), SOL).await;
    Box::pin(super::super::review_neon::approved_first(&mut r)).await;
    (r, t)
}

async fn signed() -> (Rig, Target) {
    let (mut r, t) = Box::pin(Rig::owner_pr(false)).await;
    r.s.gates.get_mut("alpha").unwrap().owner_bar = true;
    let mut host = r.b.hosts().await.unwrap().pop().unwrap();
    let mut architect = host.seats[0].clone();
    architect.seat = Seat::new("architect").unwrap();
    architect.role = hgl_ai_proto::Role::Architect;
    architect.family = Family::Claude;
    architect.model = "fixture".into();
    host.seats.push(architect);
    r.b.host_put(&host).await.unwrap();
    let mut note = Note::new(
        Seat::new("architect").unwrap(),
        r.s.controller.clone(),
        NoteKind::Receipt,
        json!({
            "kind":"signoff","repo":t.repo,"pr":t.pr,"head":t.head,"main":t.main,
            "reviewer":"architect","family":"claude","model":"fixture",
            "verdict":"clean","evidence":"signed before registration"
        })
        .to_string(),
    );
    note.repo = Some(t.repo.clone());
    note.issue = t.pr;
    note.head = Some(t.head.clone());
    r.review_for(8, &r.fx.repos.head(8), SOL).await;
    r.b.send(&note).await.unwrap();
    (r, t)
}

async fn request(r: &Rig, t: &Target) -> u64 {
    let seq = Box::pin(r.register(t)).await;
    if t.family == Family::Gpt {
        r.receipt(&t.head).await;
    }
    r.protect(t, "linux").await;
    r.protect(t, "macos").await;
    r.command(t, Action::Request(seq)).await.unwrap();
    seq
}

pub(super) async fn during_dispatch(
    r: &Rig,
    point: &'static tokio::task::LocalKey<Arc<tokio::sync::Barrier>>,
    change: impl Future<Output = ()>,
) {
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut pass = Box::pin(point.scope(barrier.clone(), r.round()));
    tokio::select! {
        _ = &mut pass => panic!("missed owner dispatch: {:?}",r.records().await),
        _ = barrier.wait() => {}
    }
    let tail = r.b.notes_tail().await.unwrap();
    assert!(r.fx.repos.staged(7).is_some());
    change.await;
    assert_eq!(r.b.notes_tail().await.unwrap(), tail);
    tokio::join!(barrier.wait(), pass);
}

async fn hosted(mixed: bool, relaxed: bool) {
    let (mut r, t) = Box::pin(independent(mixed)).await;
    let g = r.s.gates.get_mut("alpha").unwrap();
    g.hosted = hgl_ai_config::github::HostedChecks::Required;
    g.checks = vec!["build".into()];
    g.relax_required = vec!["lint".into()];
    g.relax_optional = vec!["^slow$".into()];
    g.relax_paths = vec!["^b[.]txt$".into()];
    r.fx.fake.set(|s| {
        s.statuses.insert(
            t.head.clone(),
            vec![
                json!({"id":1,"context":"build","status":"success"}),
                json!({"id":2,"context":"lint","status":"success"}),
            ],
        );
    });
    Box::pin(request(&r, &t)).await;
    let bound = crate::authors::bound(&r.b, &t.repo, t.pr, "", None)
        .await
        .unwrap();
    assert!(bound.families.contains(&Family::Claude));
    assert_eq!(bound.families.contains(&Family::Gpt), mixed);
    Box::pin(during_dispatch(&r, &OWNER_BEFORE_LEASE_REFRESH, async {
        r.fx.fake.set(|s| {
            let checks = s.statuses.get_mut(&t.head).unwrap();
            if relaxed {
                checks.push(json!({"id":3,"context":"slow","status":"pending"}));
            } else {
                checks[0]["status"] = "failure".into();
            }
        });
    }))
    .await;
    if relaxed {
        r.assert_once_for(&[42, 7]).await;
    } else {
        r.untouched().await;
        Box::pin(r.round()).await;
        r.untouched().await;
    }
}

#[tokio::test]
async fn non_gpt_owner_rechecks_hosted_ci() {
    Box::pin(hosted(false, false)).await;
    Box::pin(hosted(false, true)).await;
}

#[tokio::test]
async fn mixed_owner_rechecks_hosted_ci() {
    Box::pin(hosted(true, false)).await;
    Box::pin(hosted(true, true)).await;
}

enum Expiry {
    Prefix,
    PrefixOnRetry,
    Interior,
    InteriorOnRetry,
    Registration,
}

async fn expire(r: Rig, t: Target, expiry: Expiry) {
    let receipt = r.b.notes_tail().await.unwrap().1;
    let seq = Box::pin(request(&r, &t)).await;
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
    let point = match expiry {
        Expiry::Prefix | Expiry::Registration => &OWNER_BEFORE_SCOPED_HOLDS,
        _ => &OWNER_BEFORE_LEASE_REFRESH,
    };
    Box::pin(during_dispatch(&r, point, async {
        if matches!(expiry, Expiry::PrefixOnRetry | Expiry::InteriorOnRetry) {
            let before = r.b.landing_evidence_position().await.unwrap();
            let host = r.b.hosts().await.unwrap().pop().unwrap();
            r.b.host_put(&host).await.unwrap();
            assert_ne!(r.b.landing_evidence_position().await.unwrap(), before);
        }
        let window = r.b.notes_window().await.unwrap();
        assert!(window.1 < receipt && receipt < seq && seq < window.2);
        match expiry {
            Expiry::Prefix | Expiry::PrefixOnRetry => {
                notes.purge().sequence(seq).await.unwrap();
                assert_eq!(r.b.notes_window().await.unwrap().1, seq);
            }
            Expiry::Interior | Expiry::InteriorOnRetry | Expiry::Registration => {
                let deleted = if matches!(expiry, Expiry::Registration) {
                    seq
                } else {
                    receipt
                };
                let before = r.b.notes_retention().await.unwrap();
                assert!(notes.delete_message(deleted).await.unwrap());
                assert_eq!(r.b.notes_window().await.unwrap(), window);
                assert_eq!(
                    r.b.notes_retention().await.unwrap().messages,
                    before.messages - 1
                );
            }
        }
    }))
    .await;
    r.untouched().await;
    Box::pin(r.round()).await;
    r.untouched().await;
}

#[tokio::test]
async fn expired_signoff_cannot_authorize_owner_dispatch() {
    let (r, t) = Box::pin(signed()).await;
    Box::pin(expire(r, t, Expiry::Prefix)).await;
}

#[tokio::test]
async fn expired_independent_receipt_cannot_authorize_owner_dispatch() {
    let (r, t) = Box::pin(independent(false)).await;
    Box::pin(expire(r, t, Expiry::Prefix)).await;
}

#[tokio::test]
async fn a_heartbeat_cannot_reuse_expired_independent_evidence() {
    let (r, t) = Box::pin(independent(false)).await;
    Box::pin(expire(r, t, Expiry::PrefixOnRetry)).await;
}

#[tokio::test]
async fn a_heartbeat_cannot_reuse_a_selectively_deleted_independent_receipt() {
    let (r, t) = Box::pin(independent(false)).await;
    Box::pin(expire(r, t, Expiry::InteriorOnRetry)).await;
}

#[tokio::test]
async fn selectively_deleted_signoff_stops_dispatch_without_a_retry() {
    let (r, t) = Box::pin(signed()).await;
    Box::pin(expire(r, t, Expiry::Interior)).await;
}

#[tokio::test]
async fn selectively_deleted_registration_stops_dispatch_after_replay() {
    let (r, t) = Box::pin(independent(false)).await;
    Box::pin(expire(r, t, Expiry::Registration)).await;
}

#[tokio::test]
async fn question_opened_after_last_scope_read_stops_owner_dispatch() {
    let (r, t) = Box::pin(signed()).await;
    Box::pin(request(&r, &t)).await;
    let thread = json!({
        "id":"q-test","title":"Owner decision","seat":"w1","kind":"question",
        "issue":"alpha#42","state":"open","seq":1,
        "created_at":"20261201T000000Z","updated_at":"20261201T000000Z"
    });
    Box::pin(during_dispatch(&r, &AFTER_DISPATCH_QUESTION, async {
        r.b.thread_put("q-test", &thread, 0).await.unwrap();
    }))
    .await;
    r.untouched().await;
    Box::pin(r.round()).await;
    r.untouched().await;
}
