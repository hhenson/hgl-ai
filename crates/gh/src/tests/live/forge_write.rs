//! The write half of the forge port against a live hub (hgl-ai#831, FORGE-2): while
//! `HGL_STATE/hold` holds, no write entry reaches the forge. The lease check shares
//! `Guard::check` with the landing tests. Scope: live NATS JetStream, scripted executor.

use super::*;
use crate::forge::{
    BranchMerge, ForgeWrite, Gitlink, GitlinkCommit, Guarded, NewPullRequest, github::GithubForge,
};
use crate::guard::Guard;

fn sha(c: char) -> String {
    c.to_string().repeat(40)
}

/// Every write entry of the port, once, through `forge`.
async fn every_write(forge: &impl ForgeWrite) -> Vec<crate::Result<()>> {
    let pull = NewPullRequest {
        title: "t".into(),
        body: "b".into(),
        branch: "codex/x".into(),
        base: "main".into(),
        draft: false,
    };
    let commit = GitlinkCommit {
        branch: "codex/x".into(),
        main: sha('a'),
        message: "m".into(),
        gitlinks: vec![Gitlink {
            path: "p".into(),
            commit: sha('c'),
        }],
    };
    let merge = BranchMerge {
        branch: "codex/x".into(),
        commit: sha('a'),
        message: "m".into(),
    };
    vec![
        forge.post_comment("alpha", 7, "body").await.map(|_| ()),
        forge
            .post_comment_unless_declined("alpha", 7, "body")
            .await
            .map(|_| ()),
        forge.add_label("alpha", 7, "tier-2").await,
        forge.remove_label("alpha", 7, "tier-1").await,
        forge.repo_label_names("alpha").await.map(|_| ()),
        forge.rename_label("alpha", "a", "b").await,
        forge.open_pull_request("alpha", &pull).await.map(|_| ()),
        forge.retitle_pull_request("alpha", 7, "t").await,
        forge
            .publish_gitlink_commit("alpha", &commit)
            .await
            .map(|_| ()),
        forge.merge_into_branch("alpha", &merge).await.map(|_| ()),
    ]
}

#[tokio::test]
async fn a_hold_stops_every_write_entry_before_it_reaches_the_forge() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    store::put_latest(&b, state::KEY_HOLD, "2100-01-01T00:00:00Z")
        .await
        .unwrap();
    let gh = FakeGh::default();
    let forge = GithubForge::new(&gh, "hhenson");
    let guarded = Guarded::new(&forge, Guard::new(Some(&b), None));
    let results = every_write(&guarded).await;
    assert!(
        results.iter().all(|r| matches!(r, Err(Error::Held { .. }))),
        "{results:?}"
    );
    assert!(gh.calls().is_empty(), "{:?}", gh.calls());
    // Lifted: the same entries reach the forge (the scripted executor has no answers, so
    // they fail there, but a call was made for each).
    b.state_del(state::KEY_HOLD).await.unwrap();
    let results = every_write(&guarded).await;
    assert!(
        results
            .iter()
            .all(|r| !matches!(r, Err(Error::Held { .. }))),
        "{results:?}"
    );
    assert!(gh.calls().len() >= results.len(), "{:?}", gh.calls());
}
