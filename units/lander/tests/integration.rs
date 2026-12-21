#![cfg(feature = "integration")]

use anyhow::Result;
use hgl_ai_kit::clock::Time;
use hgl_ai_lander::{
    git::{CommitIdentity, GitEndpoint, GitWorkspace},
    landing::{MAIN, MARK, Remotes, Staged},
};

struct Rig {
    primary: GitWorkspace,
    _mirror: GitWorkspace,
    remote: Remotes,
    staged: Staged,
    mark: String,
}

async fn commit(ws: &GitWorkspace, parents: &[&str], name: &str) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(name.as_bytes()),
        )
        .await?;
    let tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("100644 blob {}\t{name}\n", blob.trim()).as_bytes()),
        )
        .await?;
    ws.commit_tree(
        tree.trim(),
        parents,
        name,
        &CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        },
        Time::UNIX_EPOCH,
    )
    .await
}

impl Rig {
    async fn new() -> Result<Self> {
        let primary = GitWorkspace::new().await?;
        let mirror = GitWorkspace::new().await?;
        let endpoint =
            |ws: &GitWorkspace| GitEndpoint::unauthenticated(ws.path().to_str().unwrap());
        let remote = Remotes::new(endpoint(&primary), endpoint(&mirror)).await?;
        let main = commit(&primary, &[], "base").await?;
        let head = commit(&primary, &[&main], "change").await?;
        primary
            .run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        primary
            .run_checked(&["update-ref", "refs/pull/34/head", &head], None, None)
            .await?;
        let mark = remote.advance_mark().await?;
        let staged = remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
        Ok(Self {
            primary,
            _mirror: mirror,
            remote,
            staged,
            mark,
        })
    }
    async fn restart(&self) -> Result<Remotes> {
        Remotes::new(self.remote.forge.clone(), self.remote.mirror.clone()).await
    }
}

#[tokio::test]
async fn lost_reply_after_atomic_move_finishes_the_identical_merge() -> Result<()> {
    let r = Rig::new().await?;
    let m = &r.staged.merge;
    assert_eq!(r._mirror.resolve_commit("refs/landing/34").await?, *m);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    let next = r.remote.push_ref_fenced(&r.staged, &r.mark).await?;
    assert_ne!(next, r.mark);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, *m);
    assert_eq!(r.primary.resolve_commit(MARK).await?, next);
    // No checkpoint after the push. Recovery uses a fresh object store.
    let later = commit(&r.primary, &[m], "later").await?;
    r.primary
        .run_checked(&["update-ref", MAIN, &later], None, None)
        .await?;
    let (mark, landed) = r.restart().await?.resume(&r.staged).await?;
    assert!(landed);
    assert_ne!(mark, next);
    assert_eq!(r._mirror.resolve_commit(MAIN).await?, *m);
    assert!(r.restart().await?.resume(&r.staged).await?.1);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, later);
    Ok(())
}

#[tokio::test]
async fn lost_push_fenced_before_read_rejects_the_late_move_whole() -> Result<()> {
    let r = Rig::new().await?;
    let restart = r.restart().await?;
    let (new, landed) = restart.resume(&r.staged).await?;
    assert!(!landed);
    assert!(r.remote.push_ref_fenced(&r.staged, &r.mark).await.is_err());
    assert_eq!(r.primary.resolve_commit(MARK).await?, new);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    let again = restart
        .stage(34, &r.staged.main, &r.staged.head, Time::UNIX_EPOCH)
        .await?;
    assert_eq!(again, r.staged);
    Ok(())
}

#[tokio::test]
async fn recovery_verifies_both_parents_in_order_and_tree_before_mirroring() -> Result<()> {
    let r = Rig::new().await?;
    let mut invalid = r.staged.clone();
    invalid.merge.clone_from(&invalid.main);
    assert!(r.restart().await?.resume(&invalid).await.is_err());
    let mark = r.remote.advance_mark().await?;
    r.remote.push_ref_fenced(&r.staged, &mark).await?;
    let mut wrong = r.staged.clone();
    std::mem::swap(&mut wrong.head, &mut wrong.main);
    assert!(r.restart().await?.resume(&wrong).await.is_err());
    wrong = r.staged.clone();
    wrong.tree = r.primary.tree_of(&wrong.main).await?;
    assert_ne!(wrong.tree, r.staged.tree);
    assert!(r.restart().await?.resume(&wrong).await.is_err());
    assert_eq!(r.remote.ws.remote_ref(&r.remote.mirror, MAIN).await?, None);
    assert!(r.restart().await?.resume(&r.staged).await?.1);
    Ok(())
}

#[tokio::test]
async fn a_new_base_or_head_blocks_both_updates() -> Result<()> {
    for changed in [MAIN, "refs/pull/34/head"] {
        let r = Rig::new().await?;
        let other = commit(&r.primary, &[&r.staged.main], "other").await?;
        r.primary
            .run_checked(&["update-ref", changed, &other], None, None)
            .await?;
        assert!(r.remote.push_ref_fenced(&r.staged, &r.mark).await.is_err());
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        assert_eq!(
            r.primary.resolve_commit(MAIN).await?,
            if changed == MAIN {
                other
            } else {
                r.staged.main
            }
        );
    }
    Ok(())
}

use hgl_ai_kit::hub::memory::MemoryHub;
use hgl_ai_lander::{
    evidence::{Checked, Target},
    journal::Journal,
    queue::LandAsk,
    review_facts::MainFact,
    review_judge::judge,
    review_policy::PolicyDoc,
};

fn dispatch_inputs(r: &Rig) -> (LandAsk, Checked<'_>) {
    let ask = LandAsk {
        repo: "demo".into(),
        pr: 34,
        head: r.staged.head.clone(),
        asked_at: Time::UNIX_EPOCH,
        request: "ask-34".into(),
        revision: 2,
        under_way: true,
    };
    use hgl_ai_kit::{Message, Place};
    use serde_json::json;
    let mut writer = Message::decode(
        include_bytes!("../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json"),
        Place::new("EVT", 5),
    )
    .unwrap();
    let mut review = Message::decode(
        include_bytes!("../../../contracts/roles/evt.roles.receipt.v2.examples/ok/findings.json"),
        Place::new("EVT", 41),
    )
    .unwrap();
    writer.env.about.as_mut().unwrap().issue = Some(34);
    writer.body["seat"]["issue"] = json!(34);
    writer.body["task"]["issue"] = json!(34);
    writer.body["target"]["issue"] = json!(34);
    writer.body["family"] = json!("gpt");
    writer.body["start_head"] = json!(r.staged.main);
    writer.body["end_head"] = json!(r.staged.head);
    let about = review.env.about.as_mut().unwrap();
    about.issue = Some(34);
    about.pr = Some(34);
    about.head = Some(r.staged.head.clone());
    let seat = json!({"kind":"worker","role":"review","repo":"demo","issue":34});
    review.env.seat = None;
    review.env.account = Some("review-a".into());
    review.env.model = Some("gemini-4-neon".into());
    review.env.seat_parts = Some(serde_json::from_value(seat.clone()).unwrap());
    review.body = json!({"pr":34,"repo":"demo","head":r.staged.head,"main":r.staged.main,
        "reviewer":seat,"family":"gemini","model":"gemini-4-neon","verdict":"clean",
        "evidence":"reviewed merge","receipt_checkout":{"base":"main","request":20,"main":r.staged.main}});
    let t = Target {
        repo: "demo",
        pr: 34,
        issue: 34,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let facts = Checked::check(
        t,
        &[writer, review],
        |s| s == r.staged.main,
        |_| unreachable!(),
        |_, _| false,
    )
    .unwrap();
    (ask, facts)
}

#[tokio::test]
async fn lost_reply_and_changed_rules_keep_the_successful_decision_once() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let r = Rig::new().await?;
    let (ask, facts) = dispatch_inputs(&r);
    use hgl_ai_kit::Hub;
    let rules = hub.connect("rules");
    let fixture =
        |text: &str| serde_json::json!({"fixture":toml::from_str::<toml::Table>(text).unwrap()});
    let rev = rules
        .doc_create(
            "doc.rules.rules",
            fixture(include_str!("../src/review_policy/2026-12-14.toml")),
        )
        .await?;
    let old = PolicyDoc::read(&h, "fixture").await.unwrap();
    let check = judge(Ok(&old), &facts.change, &facts.receipts);
    assert!(check.holds());
    let mut stale = r.staged.clone();
    stale.main = "f".repeat(40);
    assert!(
        Journal::prepare(&h, ask.clone(), stale, r.mark.clone(), Ok(&old), &facts)
            .await
            .is_err()
    );
    assert!(Journal::reload(&h, "demo").await?.is_none());
    let saved = Journal::prepare(
        &h,
        ask.clone(),
        r.staged.clone(),
        r.mark.clone(),
        Ok(&old),
        &facts,
    )
    .await?;
    assert_eq!(saved.record().review, check);
    let key = "doc.lander.journal.demo";
    let doc = h.doc_get(key).await?.unwrap();
    for fake in [&r.staged.main, &r.staged.head] {
        let (hub, _) = MemoryHub::scripted();
        let other = hub.connect("lander");
        let mut corrupt = doc.value.clone();
        corrupt["staged"]["merge"] = serde_json::json!(fake);
        other.doc_create(key, corrupt).await?;
        assert!(Journal::reload(&other, "demo").await.is_err());
    }
    assert!(
        Journal::prepare(
            &h,
            ask.clone(),
            r.staged.clone(),
            r.mark.clone(),
            Ok(&old),
            &facts
        )
        .await
        .is_err()
    );
    r.remote.push_ref_fenced(&r.staged, &r.mark).await?;
    drop(saved);
    use hgl_ai_lander::queue::{Queue, Settlement, Withdrawal};
    use serde_json::json;
    // A real push took place, but that cannot make a broken decision valid.
    let stage = &doc.value["review"]["outcome"]["holds"]["stages"][0];
    let mut repeated_seq = stage.clone();
    repeated_seq["stage"] = json!("another");
    let mut repeated_stage = stage.clone();
    repeated_stage["seq"] = json!(99);
    for (path, bad) in [
        ("/revision", json!(0)),
        ("/outcome/holds/rule", json!("")),
        ("/outcome/holds/path", json!("")),
        ("/outcome/holds/stages", json!([])),
        ("/outcome/holds/stages", json!([stage, repeated_seq])),
        ("/outcome/holds/stages", json!([stage, repeated_stage])),
        ("/outcome/holds/stages/0/seq", json!(0)),
        ("/outcome/holds/stages/0/seat", json!("")),
        ("/outcome/holds/stages/0/family", json!("")),
        ("/outcome/holds/stages/0/model", json!("")),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let other = hub.connect("lander");
        let mut corrupt = doc.value.clone();
        *corrupt["review"].pointer_mut(path).unwrap() = bad;
        other.doc_create(key, corrupt).await?;
        assert!(Journal::reload(&other, "demo").await.is_err(), "{path}");
    }
    let mut active = Queue::restore(
        "demo",
        &json!({
            "repo":"demo","asks":[ask],"through":1,"dropping":null
        }),
    )?;
    let item =
        json!({"id":ask.request,"at":ask.revision,"head":ask.head,"pr":ask.pr,"repo":ask.repo});
    assert_eq!(active.withdraw(&item)?, Withdrawal::Reconcile);
    active.save(&h, hgl_ai_kit::Revision(0)).await?;
    let next = rules
        .doc_update(
            "doc.rules.rules",
            fixture(include_str!("../src/review_policy/2026-12-19.toml")),
            rev,
        )
        .await?;
    let new = PolicyDoc::read(&h, "fixture").await.unwrap();
    assert_eq!(new.revision(), next.0);
    let current = judge(Ok(&new), &facts.change, &facts.receipts);
    assert!(!current.holds());
    let restarted = r.restart().await?;
    let mut first = Journal::reload(&h, "demo").await?.unwrap();
    assert_eq!(first.recover(&h, &restarted).await?.unwrap().review, check);
    let mut again = Journal::reload(&h, "demo").await?.unwrap();
    assert_eq!(again.recover(&h, &restarted).await?.unwrap().review, check);
    let (mut active, rev) = Queue::load(&h, "demo").await?;
    assert_eq!(
        active.settle(&again.record().ask, true)?,
        Settlement::Landed
    );
    active.save(&h, rev).await?;
    assert!(Queue::load(&h, "demo").await?.0.asks().is_empty());
    again.finish(&h).await?;
    assert!(first.finish(&h).await.is_err());
    let mut finished = Journal::reload(&h, "demo").await?.unwrap();
    assert!(finished.recover(&h, &restarted).await?.is_none());
    let refusal = Journal::prepare(&h, ask, r.staged.clone(), r.mark.clone(), Ok(&new), &facts)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(refusal, current.to_string());
    assert!(refusal.contains(&format!("policy r{next}")) && refusal.contains("final missing"));
    Ok(())
}

#[tokio::test]
async fn main_disjoint_global_overlap_shared_then_reverted_and_renamed() -> Result<()> {
    use hgl_ai_lander::evidence::main_carries;
    let ws = GitWorkspace::new().await?;
    let author = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    let tree = ws.run_checked(&["mktree"], None, Some(b"")).await?;
    let base = ws
        .commit_tree(tree.trim(), &[], "base", &author, Time::UNIX_EPOCH)
        .await?;
    let head = commit(&ws, &[&base], "mine").await?;
    let main = commit(&ws, &[&base], "other").await?;
    assert_eq!(
        main_carries(&ws, &head, &base, &main, &[]).await?,
        MainFact::Disjoint
    );
    assert!(matches!(
        main_carries(&ws, &head, &base, &main, &["other".into()]).await?,
        MainFact::NotCarried(_)
    ));
    let touched = ws
        .commit_tree(
            &ws.tree_of(&head).await?,
            &[&base],
            "also touched",
            &author,
            Time::UNIX_EPOCH,
        )
        .await?;
    assert!(matches!(
        main_carries(&ws, &head, &base, &touched, &[]).await?,
        MainFact::NotCarried(_)
    ));
    let reverted = ws
        .commit_tree(tree.trim(), &[&head], "reverted", &author, Time::UNIX_EPOCH)
        .await?;
    assert!(matches!(
        main_carries(&ws, &head, &base, &reverted, &[]).await?,
        MainFact::NotCarried(_)
    ));
    // Removing a file of the head before the reviewed base can still move
    // the head's edits, even if the next diff shows only a new name.
    let deleted = ws
        .commit_tree(tree.trim(), &[&head], "removed", &author, Time::UNIX_EPOCH)
        .await?;
    let renamed = commit(&ws, &[&head], "new-name").await?;
    let later = commit(&ws, &[&renamed], "newer-name").await?;
    assert!(matches!(
        main_carries(&ws, &deleted, &renamed, &later, &[]).await?,
        MainFact::NotCarried(_)
    ));
    Ok(())
}

#[path = "integration/tier.rs"]
mod tier;
