use super::*;
use hgl_ai_kit::{Message, Place};
use hgl_ai_lander::tier::{Assessment, Bar};
use serde_json::json;
use std::fs;

pub(super) fn events(t: Target<'_>) -> Vec<Message> {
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
    let mut read = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/read.json"),
        4,
    );
    for m in [&mut opened, &mut pr, &mut read] {
        let about = m.env.about.as_mut().unwrap();
        about.pr = Some(t.pr);
        about.issue = Some(t.issue);
        about.head = Some(t.head.into());
    }
    pr.body["names"] = json!(["tier-2"]);
    opened.body["files"] = json!(["docs/base"]);
    vec![issue, pr, opened, read]
}

const FULL: &str = "acme/hgl-ai";

/// The risk evidence that the forge would have by these events.
fn risk(t: Target<'_>, events: &[Message]) -> Value {
    adaptor::document(t.repo, t.pr, t.head, events)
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
    fs::write(settings, format!("{plain}tier3_paths=[]"))?;
    let check = async |remote: &Remotes, events: &[Message]| {
        remote
            .landing_tier(
                t,
                &r.mark,
                events,
                settings,
                &["sensitive/", "docs/"],
                (FULL, &risk(t, events)),
                async || Ok(4),
            )
            .await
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
    fs::write(settings, format!("{plain}tier3_paths=[]"))?;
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

#[tokio::test]
async fn materialized_prefix_on_either_side_of_a_rename_controls_the_receipt() -> Result<()> {
    let r = Rig::new().await?;
    let ws = &r.primary;
    let gate_file = commit(ws, &[], "gate.rs").await?;
    let leaf = ws.tree_of(&gate_file).await?;
    let mut src = leaf.clone();
    for name in ["src", "gh"] {
        let dir = directory(ws, &gate_file, name, &src).await?;
        src = ws.tree_of(&dir).await?;
    }
    let file = tempfile::NamedTempFile::new()?;
    let settings = file.path();
    let plain = r#"
[landing]
overriders = []
[github.gate.hgl-ai]
tiers.2.review_receipt = false
tiers.3.review_receipt = true
"#;
    for (old, new) in [
        (("crates", &src), ("docs", &leaf)),
        (("docs", &leaf), ("crates", &src)),
    ] {
        let main = directory(ws, &r.staged.main, old.0, old.1).await?;
        let head = directory(ws, &main, new.0, new.1).await?;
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
        events[2].body["files"] = json!(["docs/gate.rs"]);
        let check = async |events: &[Message]| {
            r.remote
                .landing_tier(
                    t,
                    &r.mark,
                    events,
                    settings,
                    &["crates/", "docs/"],
                    (FULL, &risk(t, events)),
                    async || Ok(4),
                )
                .await
        };
        fs::write(settings, plain)?;
        assert!(
            check(&events)
                .await
                .unwrap_err()
                .to_string()
                .contains("unresolved tier3_paths")
        );
        for list in ["[]", "['unrelated/']"] {
            fs::write(settings, format!("{plain}tier3_paths={list}"))?;
            assert_eq!(
                check(&events).await?,
                Assessment {
                    tier: 2,
                    review_receipt: false,
                    bar: None
                }
            );
        }
        // The simulated Forge comparison names only docs/gate.rs. One side
        // of the Git rename lies outside this narrower assignment.
        assert!(
            r.remote
                .landing_tier(
                    t,
                    &r.mark,
                    &events,
                    settings,
                    &["docs/"],
                    (FULL, &risk(t, &events)),
                    async || Ok(4),
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("outside landing path scope")
        );
        fs::write(
            settings,
            format!("{plain}tier3_paths=['crates/gh/src/gate.rs']"),
        )?;
        assert!(
            check(&events)
                .await
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );
        events[1].body["names"] = json!(["tier-3"]);
        assert_eq!(
            check(&events).await?,
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
    Ok(())
}

/// The history here is whole, so it has the events of every closing issue.
#[tokio::test]
async fn closing_issues_count_by_the_whole_history() -> Result<()> {
    let r = Rig::new().await?;
    let t = Target {
        repo: "hgl-ai",
        pr: 34,
        issue: 2385,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let file = tempfile::NamedTempFile::new()?;
    let settings = "[landing]\noverriders=[]\n[github.gate.hgl-ai]\ntier3_paths=[]\n";
    fs::write(file.path(), settings)?;
    let check = async |events: &[Message]| {
        let mut doc = risk(t, events);
        adaptor::closes(&mut doc, adaptor::subject(FULL, 41, &[]));
        let moved = adaptor::subject("acme/tools", 5, &[]);
        adaptor::closes_moved(&mut doc, (FULL, 17), moved);
        let scope = ["units/demo/base", "units/demo/change"];
        let tail = async || Ok(events.len() as u64);
        r.remote
            .landing_tier(t, &r.mark, events, file.path(), &scope, (FULL, &doc), tail)
            .await
    };
    let log = events(t);
    assert_eq!(check(&log).await?.tier, 2);
    for number in [41, 17] {
        let mut raised = log[0].clone();
        raised.env.id = format!("high-{number}");
        raised.place.seq = 5;
        raised.body["number"] = json!(number);
        raised.body["names"] = json!(["risk-high"]);
        raised.body["labels"] = json!([99]);
        let raised = [&log[..], &[raised]].concat();
        let why = check(&raised).await.unwrap_err().to_string();
        assert!(why.contains("minimum 3"), "{number} {why}");
    }
    Ok(())
}

#[tokio::test]
async fn missing_tail_and_expired_prefix_cannot_grant_a_waiver() -> Result<()> {
    let r = Rig::new().await?;
    let t = Target {
        repo: "hgl-ai",
        pr: 34,
        issue: 2385,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let file = tempfile::NamedTempFile::new()?;
    fs::write(
        file.path(),
        r#"
[landing]
overriders = []
[github.gate.hgl-ai]
tier3_paths = []
tiers.2.review_receipt = false
tiers.3.review_receipt = true
"#,
    )?;
    let check = async |remote: &Remotes, slice: &[Message], through: u64| {
        remote
            .landing_tier(
                t,
                &r.mark,
                slice,
                file.path(),
                &["units/demo/base", "units/demo/change"],
                (FULL, &risk(t, slice)),
                async || Ok(through),
            )
            .await
    };
    for subject in [0, 1] {
        let mut log = events(t);
        assert!(!check(&r.remote, &log, 4).await?.review_receipt);
        let mut raised = log[subject].clone();
        raised.env.id = "late-high".into();
        raised.place.seq = 5;
        raised.body["names"]
            .as_array_mut()
            .unwrap()
            .push(json!("risk-high"));
        raised.body["labels"]
            .as_array_mut()
            .unwrap()
            .push(json!(99));
        log.push(raised);
        assert!(
            check(&r.remote, &log[..4], 5)
                .await
                .unwrap_err()
                .to_string()
                .contains("not current")
        );
        assert!(
            check(&r.remote, &log, 5)
                .await
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );
        let mut tier = log[1].clone();
        tier.env.id = "higher-tier".into();
        tier.place.seq = 6;
        tier.body["names"] = json!(["tier-3"]);
        log.push(tier);
        let restarted = r.restart().await?;
        restarted
            .stage(t.pr, t.main, t.head, Time::UNIX_EPOCH)
            .await?;
        assert!(
            check(&restarted, &log[1..], 6)
                .await
                .unwrap_err()
                .to_string()
                .contains("incomplete EVT history")
        );
        // Simulate restoration of the original events, including a redelivery.
        let mut replay = log[0].clone();
        replay.place.seq = 7;
        log.push(replay);
        log.reverse();
        assert!(check(&restarted, &log, 7).await?.review_receipt);
    }
    Ok(())
}

#[path = "tier/merge.rs"]
mod merge;
