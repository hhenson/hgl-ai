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
    evidence::Checked,
    journal::Journal,
    queue::LandAsk,
    review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt},
    review_judge::judge,
    review_policy::PolicyDoc,
};

fn dispatch_inputs(r: &Rig) -> (LandAsk, Checked) {
    let ask = LandAsk {
        repo: "demo".into(),
        pr: 34,
        head: r.staged.head.clone(),
        asked_at: Time::UNIX_EPOCH,
        request: "ask-34".into(),
        revision: 2,
        under_way: true,
    };
    let change = Change {
        repo: Fact::Known("demo".into()),
        authors: Fact::Known(vec!["gpt".into()]),
        contributors: Fact::Known(vec!["worker.impl.demo.34".into()]),
        signers: Fact::Known(vec![]),
        class: Fact::Known("complex".into()),
        risk: Fact::Known("ordinary".into()),
        last_finding: Fact::Known(None),
    };
    let receipt = Receipt {
        seq: 41,
        seat: "worker.review.demo.34".into(),
        family: "gemini".into(),
        model: "gemini-4-neon".into(),
        effort: Fact::Unknown("not recorded".into()),
        runtime: Fact::Unknown("not recorded".into()),
        verdict: "clean".into(),
        proof: ProofFact::Proven {
            kind: Proof::Bridge,
            note: None,
        },
        main: MainFact::Current,
        carry: Carry::Exact,
    };
    (
        ask,
        Checked {
            change,
            receipts: vec![receipt],
        },
    )
}

#[tokio::test]
async fn lost_reply_and_changed_rules_keep_the_successful_decision_once() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = hub.connect("lander");
    let r = Rig::new().await?;
    let (ask, facts) = dispatch_inputs(&r);
    let old = PolicyDoc {
        revision: 7,
        rows: Ok(toml::from_str(include_str!(
            "../src/review_policy/2026-12-14.toml"
        ))?),
    };
    let new = PolicyDoc {
        revision: 12,
        rows: Ok(toml::from_str(include_str!(
            "../src/review_policy/2026-12-19.toml"
        ))?),
    };
    let check = judge(Ok(&old), &facts.change, &facts.receipts);
    assert!(check.holds());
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
    let current = judge(Ok(&new), &facts.change, &facts.receipts);
    assert!(!current.holds());
    let restarted = r.restart().await?;
    let mut first = Journal::reload(&h, "demo").await?.unwrap();
    assert_eq!(first.recover(&h, &restarted).await?.unwrap().review, check);
    let mut again = Journal::reload(&h, "demo").await?.unwrap();
    assert_eq!(again.recover(&h, &restarted).await?.unwrap().review, check);
    again.finish(&h).await?;
    assert!(first.finish(&h).await.is_err());
    let mut finished = Journal::reload(&h, "demo").await?.unwrap();
    assert!(finished.recover(&h, &restarted).await?.is_none());
    let refusal = Journal::prepare(&h, ask, r.staged, r.mark, Ok(&new), &facts)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(refusal, current.to_string());
    assert!(refusal.contains("policy r12") && refusal.contains("final missing"));
    Ok(())
}
