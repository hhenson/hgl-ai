//! What Git makes of commits with odd dates.

use super::*;
use hgl_ai_lander::landing::lander_identity;

async fn commit(forge: &GitWorkspace, tree: &str, parents: &[&str], at: i64) -> Result<String> {
    let mut raw = format!("tree {tree}\n");
    for parent in parents {
        raw += &format!("parent {parent}\n");
    }
    let who = format!("t <t@example.invalid> {at} +0000");
    raw += &format!("author {who}\ncommitter {who}\n\nmade at {at}\n");
    let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
    let made = forge.run_checked(&args, None, Some(raw.as_bytes())).await?;
    Ok(made.trim().to_owned())
}

/// Main took two merges dated 1970, then newer ones. The change stands on main as it was
/// before them (#6223).
#[tokio::test]
async fn a_merge_dated_1970_hides_nothing_that_main_holds() -> Result<()> {
    let forge = GitWorkspace::new().await?;
    let tree = forge.run_checked(&["mktree"], None, Some(b"")).await?;
    let tree = tree.trim();
    let mut old = commit(&forge, tree, &[], 1_000).await?;
    for at in 1..20 {
        old = commit(&forge, tree, &[&old], 1_000 + at).await?;
    }
    // What lands later began here, before the change did.
    let base = old.clone();
    for at in 20..24 {
        old = commit(&forge, tree, &[&old], 1_000 + at).await?;
    }
    let head = commit(&forge, tree, &[&old], 3_000).await?;
    let mut main = old.clone();
    for (nth, at) in [0, 0, 4_000, 4_001].into_iter().enumerate() {
        let side = commit(&forge, tree, &[&base], 2_000 + nth as i64).await?;
        main = commit(&forge, tree, &[&main, &side], at).await?;
    }
    for (name, sha) in [("refs/heads/main", &main), ("refs/heads/change", &head)] {
        let args = ["update-ref", name, sha];
        forge.run_checked(&args, None, None).await?;
    }

    let ws = GitWorkspace::new().await?;
    let at = GitEndpoint::unauthenticated(forge.path().to_str().expect("a UTF-8 path"));
    for name in ["main", "change"] {
        let (from, to) = (format!("refs/heads/{name}"), format!("refs/hgl/{name}"));
        ws.fetch_ref_history(&at, &from, &to).await?;
    }
    let own = ws.commit_messages(&main, &head).await?;
    let own: Vec<_> = own.iter().map(|(sha, _)| sha.as_str()).collect();
    assert_eq!(own, [head.as_str()]);
    Ok(())
}

/// A merge is as new as its newest parent, and the same each time.
#[tokio::test]
async fn a_merge_is_never_older_than_its_parents() -> Result<()> {
    let ws = GitWorkspace::new().await?;
    let tree = ws.run_checked(&["mktree"], None, Some(b"")).await?;
    let (tree, who, epoch) = (tree.trim(), lander_identity(), Time::UNIX_EPOCH);
    let old = commit(&ws, tree, &[], 1_000).await?;
    // The second is in 2100, which `commit-tree` takes only as raw seconds.
    for at in [4_001, 4_102_444_800] {
        let new = commit(&ws, tree, &[&old], at).await?;
        let merge = ws
            .commit_tree(tree, &[&old, &new], "m\n", &who, epoch)
            .await?;
        let again = ws
            .commit_tree(tree, &[&old, &new], "m\n", &who, epoch)
            .await?;
        assert_eq!(again, merge);
        let date = ["show", "-s", "--format=%ct", &merge];
        assert_eq!(ws.run_checked(&date, None, None).await?, format!("{at}\n"));
    }
    Ok(())
}
