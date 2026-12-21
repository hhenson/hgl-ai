use super::*;
use hgl_ai_kit::{Message, Place};
use hgl_ai_lander::tier::{Assessment, Bar};
use serde_json::json;
use std::fs;

fn events(t: Target<'_>) -> Vec<Message> {
    let decode = |bytes: &[u8], seq| Message::decode(bytes, Place::new("EVT", seq)).unwrap();
    let issue = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json"),
        1,
    );
    let mut pr = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/labelled.json"),
        2,
    );
    let mut opened = decode(
        include_bytes!(
            "../../../../contracts/forge/evt.forge.pr.v1.examples/ok/opened-with-files.json"
        ),
        3,
    );
    for m in [&mut opened, &mut pr] {
        let about = m.env.about.as_mut().unwrap();
        about.pr = Some(t.pr);
        about.head = Some(t.head.into());
    }
    pr.body["names"] = json!(["tier-2"]);
    opened.body["files"] = json!(["docs/base"]);
    vec![issue, pr, opened]
}

async fn directory(ws: &GitWorkspace, parent: &str, name: &str, subtree: &str) -> Result<String> {
    let tree = ws
        .run_checked(
            &["mktree"],
            None,
            Some(format!("040000 tree {subtree}\t{name}\n").as_bytes()),
        )
        .await?;
    ws.commit_tree(
        tree.trim(),
        &[parent],
        name,
        &CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        },
        Time::UNIX_EPOCH,
    )
    .await
}

#[tokio::test]
async fn recompute_both_sides_of_a_rename_and_reread_settings() -> Result<()> {
    let r = Rig::new().await?;
    let ws = &r.primary;
    let subtree = ws.tree_of(&r.staged.main).await?;
    let main = directory(ws, &r.staged.main, "sensitive", &subtree).await?;
    let head = directory(ws, &main, "docs", &subtree).await?;
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    ws.run_checked(&["update-ref", "refs/pull/34/head", &head], None, None)
        .await?;
    r.remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    let t = Target {
        repo: "hgl-ai",
        pr: 34,
        issue: 2385,
        head: &head,
        main: &main,
    };
    let mut events = events(t);
    let file = tempfile::NamedTempFile::new()?;
    let settings = file.path();
    let plain = "[landing]\noverriders=[]\n[github.gate.hgl-ai]\n";
    fs::write(settings, plain)?;
    let check = async |remote: &Remotes, events: &[Message]| {
        remote.landing_tier(t, &r.mark, events, settings).await
    };
    assert_eq!(
        check(&r.remote, &events).await?,
        Assessment {
            tier: 2,
            review_receipt: true,
            bar: None
        }
    );
    fs::write(
        settings,
        format!(
            "{plain}tier3_paths=['sensitive/']\nowner_bar=true\nsignoff_paths=['docs/']\n[github.gate.hgl-ai.tiers.3]\nreview_receipt=false\n"
        ),
    )?;
    assert!(
        check(&r.remote, &events)
            .await
            .unwrap_err()
            .to_string()
            .contains("minimum 3")
    );
    events[1].body["names"] = json!(["tier-3"]);
    assert_eq!(
        check(&r.remote, &events).await?,
        Assessment {
            tier: 3,
            review_receipt: true,
            bar: Some(Bar::Architect)
        }
    );
    fs::write(settings, format!("{plain}tier3_paths=['']"))?;
    assert!(check(&r.remote, &events).await.is_err());
    fs::write(settings, "invalid")?;
    assert!(check(&r.remote, &events).await.is_err());
    fs::write(settings, plain)?;
    // The new workspace has no comparison objects, though the primary still agrees.
    let empty = r.restart().await?;
    assert!(check(&empty, &events).await.is_err());
    let shallow = r.remote.ws.path().join("shallow");
    fs::write(&shallow, format!("{main}\n"))?;
    assert!(
        check(&r.remote, &events)
            .await
            .unwrap_err()
            .to_string()
            .contains("incomplete Git history")
    );
    fs::remove_file(shallow)?;
    for (name, expected) in [(MAIN, &main), ("refs/pull/34/head", &head), (MARK, &r.mark)] {
        ws.run_checked(&["update-ref", name, &r.staged.main], None, None)
            .await?;
        assert!(
            check(&r.remote, &events)
                .await
                .unwrap_err()
                .to_string()
                .contains(name)
        );
        ws.run_checked(&["update-ref", name, expected], None, None)
            .await?;
    }
    assert_eq!(check(&r.remote, &events).await?.tier, 3);
    Ok(())
}
