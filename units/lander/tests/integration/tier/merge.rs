use super::*;

async fn leaf(ws: &GitWorkspace, file: &str, content: &str) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(content.as_bytes()),
        )
        .await?;
    let tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("100644 blob {}\t{file}\n", blob.trim()).as_bytes()),
        )
        .await?;
    Ok(tree.trim().to_owned())
}

async fn sibling(r: &Rig, rename: bool) -> Result<Staged> {
    let ws = &r.primary;
    let original = leaf(ws, "base.rs", "1\n2\n3\n4\n5\n6\n7\n8\n9\n").await?;
    let edited = leaf(ws, "base.rs", "1\n2\n3\n4\n5\n6\n7\n8\nchanged\n").await?;
    let base = directory(ws, &r.staged.main, "units", &original).await?;
    let head = directory(ws, &base, "units", &edited).await?;
    let main = if rename {
        directory(ws, &base, "contracts", &original).await?
    } else {
        let extra = leaf(ws, "other.rs", "unrelated\n").await?;
        let tree = ws
            .run_checked(
                &["mktree"],
                None,
                Some(
                    format!("040000 tree {extra}\tcontracts\n040000 tree {original}\tunits\n")
                        .as_bytes(),
                ),
            )
            .await?;
        ws.commit_tree(
            tree.trim(),
            &[&base],
            "unrelated addition",
            &CommitIdentity {
                name: "test".into(),
                email: "test@example.invalid".into(),
            },
            Time::UNIX_EPOCH,
        )
        .await?
    };
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    ws.run_checked(&["update-ref", "refs/pull/34/head", &head], None, None)
        .await?;
    let stage = r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    let diff = async |from: &str, to: &str| {
        r.remote
            .ws
            .run_checked(
                &["diff", "--no-renames", "--name-status", from, to, "--"],
                None,
                None,
            )
            .await
    };
    assert_eq!(diff(&base, &head).await?, "M\tunits/base.rs\n");
    assert_eq!(
        diff(&main, &stage.merge).await?,
        if rename {
            "M\tcontracts/base.rs\n"
        } else {
            "M\tunits/base.rs\n"
        }
    );
    Ok(stage)
}

async fn assess(r: &Rig, stage: &Staged, scope: &[&str], label: &str) -> Result<Assessment> {
    let target = Target {
        repo: "hgl-ai",
        pr: stage.pr,
        issue: 2385,
        head: &stage.head,
        main: &stage.main,
    };
    let mut log = events(target);
    log[1].body["names"] = json!([label]);
    log[2].body["files"] = json!(["units/base.rs"]);
    log[3].body["unresolved"] = json!(0);
    let file = tempfile::NamedTempFile::new()?;
    fs::write(
        file.path(),
        r#"
[landing]
overriders = []
[github.gate.hgl-ai]
tier3_paths = ["contracts/"]
signoff_paths = ["contracts/"]
owner_bar = true
tiers.2.review_receipt = false
tiers.3.review_receipt = true
"#,
    )?;
    r.remote
        .landing_tier(target, &r.mark, &log, file.path(), scope, async || Ok(4))
        .await
}

#[tokio::test]
async fn main_renames_the_edited_file_across_the_assignment_boundary() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, true).await?;
    for scope in [["units/"], ["contracts/"]] {
        assert!(
            assess(&r, &stage, &scope, "tier-2")
                .await
                .unwrap_err()
                .to_string()
                .contains("outside landing path scope")
        );
    }
    let both = ["units/", "contracts/"];
    assert!(
        assess(&r, &stage, &both, "tier-2")
            .await
            .unwrap_err()
            .to_string()
            .contains("minimum 3")
    );
    assert_eq!(
        assess(&r, &stage, &both, "tier-3").await?,
        Assessment {
            tier: 3,
            review_receipt: true,
            bar: Some(Bar::Architect)
        }
    );
    Ok(())
}

#[tokio::test]
async fn unrelated_main_paths_do_not_raise_the_tier_or_expand_scope() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, false).await?;
    assert_eq!(
        assess(&r, &stage, &["units/"], "tier-2").await?,
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: None
        }
    );
    Ok(())
}

#[tokio::test]
async fn an_unproved_mirror_merge_cannot_supply_landing_paths() -> Result<()> {
    let r = Rig::new().await?;
    let stage = sibling(&r, false).await?;
    let ws = &r.remote.ws;
    let reference = "refs/landing/34";
    let mut previous = stage.merge.clone();
    // Matching tree with reversed parents, then matching parents with a
    // different tree. Both objects exist locally and on the mirror.
    for (main, head, tree) in [
        (&stage.head, &stage.main, stage.tree.clone()),
        (&stage.main, &stage.head, ws.tree_of(&stage.main).await?),
    ] {
        let wrong = ws
            .commit_tree(
                &tree,
                &[main, head],
                "mismatched merge",
                &CommitIdentity {
                    name: "test".into(),
                    email: "test@example.invalid".into(),
                },
                Time::UNIX_EPOCH,
            )
            .await?;
        ws.push_ref(&r.remote.mirror, &wrong, reference, Some(&previous))
            .await?;
        assert!(
            assess(&r, &stage, &["units/"], "tier-2")
                .await
                .unwrap_err()
                .to_string()
                .contains("staged merge changed")
        );
        previous = wrong;
    }
    ws.delete_ref(&r.remote.mirror, reference, &previous)
        .await?;
    assert!(
        assess(&r, &stage, &["units/"], "tier-2")
            .await
            .unwrap_err()
            .to_string()
            .contains("missing staged merge")
    );
    Ok(())
}
