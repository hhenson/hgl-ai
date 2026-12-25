//! The operator's `skip-merge` (hgl-ai#4375): one merge event that can never be recorded
//! is set aside, and the merges after it are recorded again.
use super::follow::{merged, recorded, told};
use super::renew::{left_open, record, refusal, renew};
use super::repository::with_text;
use super::*;
use sha2::{Digest, Sha256};

pub(super) const SKIPPED: &str = "doc.lander.skipped.demo";
pub(super) const COMMAND: &str = "hgl-ai land override skip-merge demo#36 pr-36 --reason TEXT";

pub(super) async fn skip(fleet: &Fleet, id: &str, pr: u64, event: &str) -> Result<Reply> {
    let item = json!({"repo":"demo","pr":pr,"id":event});
    let body = json!({"way":"skip-merge","item":item,"reason":"main was rewritten"});
    let request = Draft::new("req.lander.override", body).id(id).v(2);
    fleet.ask("operator", request).await
}

/// Forge tells of a merge of 36 that `main` does not hold.
pub(super) async fn astray(fleet: &Fleet) -> Result<()> {
    told(fleet, "pr-36", 36, &"e".repeat(40), &"d".repeat(40)).await
}

/// The health, once it says so. Each look that fails wakes this.
pub(super) async fn shown(fleet: &Fleet, idle: &tokio::sync::Notify, what: &str) -> Result<String> {
    loop {
        // The first can be from before the restart.
        idle.notified().await;
        let shown = health(fleet).await?;
        if shown.contains(what) {
            return Ok(shown);
        }
    }
}

fn kept(hub: &MemoryHub) -> bool {
    hub.writes().iter().any(|w| w.name == SKIPPED)
}

fn follow(fleet: &Fleet) -> Result<()> {
    let text = "[landing]\noverriders=['operator']\n[github.gate.demo]\nfollowed=true\n";
    Ok(std::fs::write(fleet.dir.path().join("landing.toml"), text)?)
}

#[tokio::test]
async fn the_merges_after_one_that_was_set_aside_are_recorded() -> Result<()> {
    for followed in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        if followed {
            follow(&fleet)?;
        }
        let s = fleet.rig.staged.clone();
        astray(&fleet).await?;
        let merge = merged(&fleet, &s.main, &s.head).await?;
        told(&fleet, "pr-34", 34, &s.head, &merge).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let act = async {
            shown(&fleet, &idle, COMMAND).await?;
            for (id, pr, event, why) in [
                (
                    "no-1",
                    34,
                    "pr-34",
                    "stands at the merge event pr-36 of #36",
                ),
                ("no-2", 34, "pr-36", "is of #36, not of #34"),
            ] {
                let reason = refusal(skip(&fleet, id, pr, event).await?);
                assert!(reason.contains(why), "{reason}");
            }
            assert!(!kept(&hub) && recorded(&hub).is_empty());
            let reply = skip(&fleet, "skip-1", 36, "pr-36").await?;
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            hub.until(|hub| !recorded(hub).is_empty()).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        // No landing is stated of 36.
        assert_eq!(recorded(&hub), [34]);
        let mark = if followed { "followed" } else { "owner" };
        assert_eq!(stated(&hub, LANDED)[0].body["mark"], mark);
        let aside = record(&hub, "skip-1")["set_aside"][0].to_string();
        assert!(aside.contains("pr-36 of demo#36"), "{aside}");
        assert!(aside.contains("is not on main"), "{aside}");
        running.stop().await?;
        drop(lander);

        // It is known by its ID, at whatever place it comes again.
        hub.remake_stream("EVT");
        fleet.clock.advance(seconds(600));
        assert!(recorded(&hub).is_empty());
        let filler = Draft::new("evt.forge.comment", json!({}));
        fleet.hub("forge").publish(filler).await?;
        astray(&fleet).await?;
        told(&fleet, "pr-34", 34, &s.head, &merge).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| !recorded(hub).is_empty()).await;
        assert_eq!(recorded(&hub), [34]);
        running.stop().await?;
    }
    Ok(())
}

/// Git shows the merge by the time that the operator's request comes.
#[tokio::test]
async fn a_merge_that_can_be_recorded_is_not_set_aside() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let (ws, s) = (&fleet.rig.primary, fleet.rig.staged.clone());
    let head = with_text(ws, &s.main, "docs/b", "3\n").await?;
    let merge = merged(&fleet, &s.main, &head).await?;
    told(&fleet, "pr-36", 36, &head, &merge).await?;
    let args = ["update-ref", MAIN, &s.main];
    ws.run_checked(&args, None, None).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    // Taken later, the event would wake the loop, which can record the merge before the
    // operator's request comes.
    let taken = |s: &hgl_ai_kit::Status| s.handled.iter().any(|(_, id, _)| id == "pr-36");
    running.wait(taken).await;
    let act = async {
        shown(&fleet, &idle, COMMAND).await?;
        let args = ["update-ref", MAIN, &merge];
        ws.run_checked(&args, None, None).await?;
        let reason = refusal(skip(&fleet, "skip-1", 36, "pr-36").await?);
        assert!(reason.contains("is recorded now"), "{reason}");
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(recorded(&hub), [36]);
    assert!(!kept(&hub));
    running.stop().await?;
    Ok(())
}

/// The forge shows no `main`, which says nothing of the merge.
#[tokio::test]
async fn a_forge_that_cannot_be_read_sets_no_merge_aside() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    astray(&fleet).await?;
    let args = ["update-ref", "-d", MAIN];
    fleet.rig.primary.run_checked(&args, None, None).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        let shown = shown(&fleet, &idle, "main is absent").await?;
        assert!(!shown.contains("skip-merge"), "{shown}");
        let reason = refusal(skip(&fleet, "skip-1", 36, "pr-36").await?);
        assert!(reason.contains("no fault of the merge"), "{reason}");
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(!kept(&hub));
    running.stop().await?;
    Ok(())
}

/// Git fetches and walks the history, and fails where it reads a commit's text or a diff.
struct Broken(Played);

#[async_trait]
impl Site for Broken {
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        let new = self.0.remotes(repo, s, held).await?;
        if let Some(new) = &new {
            let args = ["config", "diff.algorithm", "none-such"];
            new.ws.run_checked(&args, None, None).await?;
        }
        Ok(new)
    }
}

/// A local command that fails is a fault of the lander's host. The merge is on `main`, and
/// is recorded once the fault is gone.
#[tokio::test]
async fn a_git_that_fails_sets_no_good_merge_aside() -> Result<()> {
    for followed in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        if followed {
            follow(&fleet)?;
        }
        let s = fleet.rig.staged.clone();
        let merge = merged(&fleet, &s.main, &s.head).await?;
        told(&fleet, "pr-36", 36, &s.head, &merge).await?;
        let r = &fleet.rig.remote;
        let site = Broken(Played(r.forge.clone(), r.mirror.clone()));
        let (lander, running) = fleet.start(Box::new(site)).await?;
        let act = async {
            let why = if followed {
                "git diff failed"
            } else {
                "git show failed"
            };
            let shown = shown(&fleet, &idle, why).await?;
            assert!(!shown.contains("skip-merge"), "{shown}");
            let reason = refusal(skip(&fleet, "skip-1", 36, "pr-36").await?);
            assert!(reason.contains("no fault of the merge"), "{reason}");
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        assert!(!kept(&hub) && recorded(&hub).is_empty());
        running.stop().await?;
        drop(lander);
        fleet.clock.advance(seconds(600));
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| !recorded(hub).is_empty()).await;
        assert_eq!(recorded(&hub), [36]);
        running.stop().await?;
    }
    Ok(())
}

/// Another sender holds the ID of the landed event. The event stays aside when the
/// repository, followed until then, is served and read from the start of EVT.
#[tokio::test]
async fn a_merge_whose_id_is_taken_stays_aside_once_the_repository_is_served() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    follow(&fleet)?;
    let (ws, s) = (&fleet.rig.primary, fleet.rig.staged.clone());
    let first = merged(&fleet, &s.main, &s.head).await?;
    let pr = 36;
    let digest = format!("{:x}", Sha256::digest(format!("demo\0{pr}\0{first}")));
    let taken = Draft::new("evt.forge.comment", json!({})).id(format!("merged-{}", &digest[..24]));
    fleet.hub("forge").publish(taken).await?;
    told(&fleet, "pr-36", pr, &s.head, &first).await?;
    let head = with_text(ws, &first, "docs/b", "3\n").await?;
    let second = merged(&fleet, &first, &head).await?;
    told(&fleet, "pr-35", 35, &head, &second).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        let shown = shown(&fleet, &idle, COMMAND).await?;
        assert!(shown.contains("conflicting event"), "{shown}");
        let reply = skip(&fleet, "skip-1", 36, "pr-36").await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        hub.until(|hub| !recorded(hub).is_empty()).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(recorded(&hub), [35]);
    let aside = record(&hub, "skip-1")["set_aside"][0].to_string();
    assert!(aside.contains("conflicting event"), "{aside}");
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    let units = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";
    Fleet::rows(fleet.dir.path(), units)?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    // The place after the later merge, which is behind the one that was set aside.
    let passed = |hub: &MemoryHub| {
        let mut writes = hub.writes().into_iter();
        writes.any(|w| w.name == "doc.lander.byhand.demo" && w.value["mains"][0] == second)
    };
    until(&lander, &hub, passed).await;
    assert_eq!(recorded(&hub), [35]);
    running.stop().await?;
    Ok(())
}

/// The way for an attempt is for the lander's own push.
#[tokio::test]
async fn an_own_push_that_is_not_settled_is_not_set_aside() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    renew(&fleet)?;
    let own = fleet.on(MAIN).await?;
    told(&fleet, "pr-34", 34, &fleet.rig.staged.head, &own).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        let shown = shown(&fleet, &idle, "own push, which is not settled").await?;
        assert!(!shown.contains("skip-merge"), "{shown}");
        let reason = refusal(skip(&fleet, "skip-1", 34, "pr-34").await?);
        assert!(reason.contains("set that attempt aside"), "{reason}");
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(!kept(&hub) && recorded(&hub).is_empty());
    running.stop().await?;
    Ok(())
}
