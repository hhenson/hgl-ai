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
    journal::{Gate, Journal, Work},
    queue::Withdrawal,
    review_facts::MainFact,
    review_judge::judge,
    review_policy::PolicyDoc,
};

use hgl_ai_kit::{Hub, Message, Place};
use serde_json::{Value, json};
use std::sync::Arc;

struct Peers {
    events: Vec<Message>,
    settings: tempfile::NamedTempFile,
    work: std::collections::BTreeMap<String, Work>,
}
impl Peers {
    fn gate(&self) -> Gate<'_> {
        Gate {
            events: &self.events,
            settings: self.settings.path(),
            scope: &["base", "change"],
            unit: "demo",
            work: &self.work,
            revoked: &|_, _| false,
        }
    }
}
async fn dispatch_inputs<'a>(r: &'a Rig, hub: &MemoryHub) -> Result<(Message, Checked<'a>, Peers)> {
    let mut ask = Message::decode(
        include_bytes!(
            "../../../contracts/lander/req.lander.land.v1.examples/ok/coordinator-task.json"
        ),
        Place::new("REQ", 1),
    )
    .unwrap();
    ask.env.about.as_mut().unwrap().head = Some(r.staged.head.clone());
    let mut writer = Message::decode(
        include_bytes!("../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/ended.json"),
        Place::new("EVT", 5),
    )
    .unwrap();
    let mut review = Message::decode(
        include_bytes!("../../../contracts/roles/evt.roles.receipt.v2.examples/ok/findings.json"),
        Place::new("EVT", 6),
    )
    .unwrap();
    writer.body["family"] = json!("gpt");
    writer.body["start_head"] = json!(r.staged.main);
    writer.body["end_head"] = json!(r.staged.head);
    let about = review.env.about.as_mut().unwrap();
    about.issue = Some(12);
    about.pr = Some(34);
    about.head = Some(r.staged.head.clone());
    let seat = json!({"kind":"worker","role":"review","repo":"demo","issue":12});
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
        issue: 12,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let mut events = tier::events(t);
    for m in &mut events {
        m.env.about.as_mut().unwrap().repo = Some("demo".into());
    }
    events[0].body["number"] = json!(12);
    events[2].body["files"] = json!(["base", "change"]);
    events.extend([writer, review]);
    let mut built = Message::decode(
        include_bytes!("../../../contracts/builder/evt.builder.built.v2.examples/ok/gate.json"),
        Place::new("EVT", 7),
    )
    .unwrap();
    built.env.about = ask.env.about.clone();
    let mut run: Value = serde_json::from_str(include_str!(
        "../../../contracts/tester/doc.tester.run.v2.examples/ok/gate.json"
    ))?;
    for d in [&mut built.body, &mut run] {
        d["head"] = json!(r.staged.head);
        d["base_sha"] = json!(r.staged.main);
        d["tree"] = json!(r.staged.tree);
    }
    let mut request: Value = serde_json::from_str(include_str!(
        "../../../contracts/builder/req.builder.run.v2.examples/ok/gate.json"
    ))?;
    request["env"]["about"] = json!(ask.env.about);
    for k in ["id", "repo", "unit", "head"] {
        request["body"][k] = built.body[k].clone();
    }
    request["body"]["base"] = json!(r.staged.main);
    request["body"]["issue"] = json!(34);
    let mut build = built.body.clone();
    build["asked"] = json!({"request":request});
    let mut tested = built.clone();
    tested.env.id = "verdict".into();
    tested.env.sender = "tester".into();
    tested.env.kind = "evt.tester.verdict".into();
    tested.env.v = 1;
    tested.place.seq = 8;
    tested.body = run.clone();
    tested.body.as_object_mut().unwrap().remove("asked");
    tested.body["word"] = json!("pass");
    for (sender, kind, d) in [("builder", "build", build), ("tester", "run", run)] {
        let key = format!("doc.{sender}.{kind}.{}", d["id"].as_str().unwrap());
        hub.connect(sender).doc_create(&key, d).await?;
    }
    events.extend([built, tested]);
    let facts = Checked::check(
        t,
        &events,
        |s| s == r.staged.main,
        |_| unreachable!(),
        |_, _| false,
    )
    .unwrap();
    let settings = tempfile::NamedTempFile::new()?;
    std::fs::write(
        settings.path(),
        "[landing]\noverriders=[]\n[github.gate.demo]\ntier3_paths=[]\n[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n",
    )?;
    let work = [(
        "linux-x86_64".into(),
        Work {
            build: 7,
            verdict: 8,
            build_recipe: 41,
            test_recipe: 7,
            packed: std::collections::BTreeMap::new(),
        },
    )]
    .into();
    Ok((
        ask,
        facts,
        Peers {
            settings,
            events,
            work,
        },
    ))
}

const KEY: &str = "doc.lander.dispatch.demo";
const TTL: chrono::Duration = chrono::Duration::seconds(60);
const DEC14: &str =
    include_str!("../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-14.json");
const DEC19: &str =
    include_str!("../../../contracts/rules/doc.rules.v2.examples/ok/review-2026-12-19.json");

async fn reject_corrupt(mut value: Value) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    value.as_object_mut().unwrap().remove("_lease");
    h.doc_create(KEY, value).await?;
    assert!(Journal::acquire(h, "demo", "restart", TTL).await.is_err());
    Ok(())
}

#[tokio::test]
async fn lost_reply_and_changed_rules_keep_the_successful_decision_once() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    let r = Rig::new().await?;
    let (mut msg, facts, peers) = dispatch_inputs(&r, &hub).await?;
    let rules = hub.connect("rules");
    let rev = rules
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let old = PolicyDoc::read(h.as_ref()).await.unwrap();
    let check = judge(Ok(&old), &facts.change, &facts.receipts);
    assert!(check.holds(), "{check}");
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let mut stale = r.staged.clone();
    stale.main = "f".repeat(40);
    assert!(
        journal
            .dispatch(
                &r.remote,
                stale,
                r.mark.clone(),
                &peers.gate(),
                async || Ok(8)
            )
            .await
            .is_err()
    );
    assert!(journal.record().is_none());
    assert!(!journal.queue().asks()[0].under_way);
    journal
        .dispatch(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(8),
        )
        .await?;
    assert!(
        journal
            .dispatch(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(8)
            )
            .await
            .is_err()
    );
    let saved = journal.record().unwrap();
    assert_eq!(saved.review, check);
    let id = saved.landed_id();
    let doc = h.doc_get(KEY).await?.unwrap();
    for (path, bad) in [
        ("/attempt/staged/merge", json!(r.staged.main)),
        ("/attempt/staged/merge", json!(r.staged.head)),
        ("/attempt/unit/platforms", json!([])),
        ("/attempt/unit/platforms", json!(["other"])),
        ("/attempt/ask/issue", json!(99)),
        ("/asks/0/revision", json!(1)),
        ("/attempt", Value::Null),
    ] {
        let mut corrupt = doc.value.clone();
        *corrupt.pointer_mut(path).unwrap() = bad;
        reject_corrupt(corrupt).await?;
    }
    // A real push took place, but that cannot make a broken decision valid.
    let stage = &doc.value["attempt"]["review"]["outcome"]["holds"]["stages"][0];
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
        let mut corrupt = doc.value.clone();
        *corrupt["attempt"]["review"].pointer_mut(path).unwrap() = bad;
        reject_corrupt(corrupt).await?;
    }

    let ask = &saved.ask;
    let item =
        json!({"id":ask.request,"at":ask.revision,"head":ask.head,"pr":ask.pr,"repo":ask.repo});
    assert_eq!(journal.withdraw(&item).await?, Withdrawal::Reconcile);
    let next = rules
        .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, rev)
        .await?;
    let new = PolicyDoc::read(h.as_ref()).await.unwrap();
    assert_eq!(new.revision(), next.0);
    let current = judge(Ok(&new), &facts.change, &facts.receipts);
    assert!(!current.holds());
    clock.advance(TTL);
    let restarted = r.restart().await?;
    let mut second = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    assert!(journal.finish(&r.remote).await.is_err());
    assert_eq!(second.recover(&restarted).await?.unwrap().review, check);
    assert_eq!(second.recover(&restarted).await?.unwrap().review, check);
    assert!(h.fetch(&id).await?.is_none());
    // Cut the settlement after both refreshes and publication.
    hub.cut(KEY, 2);
    assert!(second.finish(&restarted).await.is_err());
    let event = h.fetch(&id).await?.unwrap();
    assert_eq!(event.env.about, msg.env.about);
    assert_eq!(event.body["review"]["revision"], rev.0);
    assert_eq!(event.body["review"]["stages"][0]["seat"]["issue"], 12);
    assert_eq!(
        event.body["units"],
        json!([{"unit":"demo","platforms":["linux-x86_64"]}])
    );
    assert!(second.queue().asks()[0].under_way);
    clock.advance(TTL);
    let mut again = Journal::acquire(h.clone(), "demo", "third", TTL).await?;
    hub.cut("evt.lander.landed", 0);
    again.finish(&restarted).await?;
    assert_eq!(h.fetch(&id).await?.unwrap().place, event.place);
    assert!(again.queue().asks().is_empty());
    assert!(again.recover(&restarted).await?.is_none());
    msg.env.id = "retry".into();
    msg.place.seq += 1;
    again.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let refusal = again
        .dispatch(
            &restarted,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(8),
        )
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(refusal, current.to_string());
    assert!(refusal.contains(&format!("policy r{next}")) && refusal.contains("final missing"));
    Ok(())
}

#[tokio::test]
async fn missed_attempt_settles_only_after_fencing_and_never_publishes() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let r = Rig::new().await?;
    let (mut msg, _, peers) = dispatch_inputs(&r, &hub).await?;
    let mut journal = Journal::acquire(h.clone(), "demo", "one", TTL).await?;
    msg.env.about.as_mut().unwrap().issue = None;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    assert!(
        journal
            .dispatch(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(8)
            )
            .await
            .is_err()
    );
    assert!(journal.record().is_none());
    journal
        .withdraw(&json!({"repo":"demo","pr":34,"head":r.staged.head,"at":1,"id":msg.env.id}))
        .await?;
    msg.env.about.as_mut().unwrap().issue = Some(12);
    msg.env.id = "bound".into();
    msg.place.seq += 1;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    hub.cut(KEY, 2);
    assert!(
        journal
            .dispatch(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(8)
            )
            .await
            .is_err()
    );
    let id = journal.record().unwrap().landed_id();
    clock.advance(TTL);
    let mut next = Journal::acquire(h.clone(), "demo", "two", TTL).await?;
    assert!(next.recover(&r.restart().await?).await?.is_none());
    assert!(!next.queue().asks()[0].under_way);
    assert_eq!(next.queue().asks()[0].revision, 3);
    assert!(journal.recover(&r.remote).await.is_err());
    assert!(h.fetch(&id).await?.is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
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

#[tokio::test]
async fn changed_evidence_after_save_requires_reconciliation_without_a_push() -> Result<()> {
    for change in ["tail", "work", "rules", "settings", "takeover"] {
        let (hub, clock) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, peers) = dispatch_inputs(&r, &hub).await?;
        let h = Arc::new(hub.connect("lander"));
        let rules = hub.connect("rules");
        let rev = rules
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
        let first = std::cell::Cell::new(true);
        let position = async || {
            if !first.replace(false) {
                match change {
                    "tail" => return Ok(9),
                    "rules" => {
                        rules
                            .doc_update("doc.rules.rules", serde_json::from_str(DEC19)?, rev)
                            .await?;
                    }
                    "settings" => std::fs::write(peers.settings.path(), "")?,
                    "takeover" => clock.advance(TTL),
                    _ => {
                        let key = "doc.builder.build.20261220-070100-ab0005";
                        let builder = hub.connect("builder");
                        let mut doc = builder.doc_get(key).await?.unwrap();
                        doc.value["status"] = json!("failed");
                        builder.doc_update(key, doc.value, doc.revision).await?;
                    }
                }
            }
            Ok(8)
        };
        let result = journal
            .dispatch(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                position,
            )
            .await;
        let refusal = result.unwrap_err().to_string();
        if change == "rules" {
            let updated = rules.doc_get("doc.rules.rules").await?.unwrap().revision;
            assert!(
                refusal.contains(&format!("policy r{updated}"))
                    && refusal.contains("final missing"),
                "{refusal}"
            );
            let retry = journal
                .dispatch(
                    &r.remote,
                    r.staged.clone(),
                    r.mark.clone(),
                    &peers.gate(),
                    async || Ok(8),
                )
                .await
                .unwrap_err();
            assert!(retry.to_string().contains("queue front changed"), "{retry}");
        }
        assert!(journal.record().is_some(), "{change}");
        assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
        clock.advance(TTL);
        let mut next = Journal::acquire(h, "demo", "second", TTL).await?;
        assert!(next.recover(&r.restart().await?).await?.is_none());
        assert!(!next.queue().asks()[0].under_way);
    }
    Ok(())
}

#[tokio::test]
async fn dispatch_names_writer_families_even_when_the_policy_omits_exclusions() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    let revision = hub
        .connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let sol = &mut peers.events[5];
    sol.env.model = Some("gpt-6.2-sol".into());
    sol.body["model"] = json!("gpt-6.2-sol");
    sol.body["family"] = json!("gpt");
    let mut astra = sol.clone();
    astra.place.seq = 9;
    astra.env.id = "final-review".into();
    astra.env.account = Some("review-b".into());
    astra.env.model = Some("gpt-6.3-astra".into());
    astra.body["model"] = json!("gpt-6.3-astra");
    astra.body["reviewer"]["role"] = json!("review-final");
    astra.env.seat_parts = Some(serde_json::from_value(astra.body["reviewer"].clone())?);
    astra.body["receipt_effort"] = json!("high");
    astra.body["receipt_checkout"]["request"] = json!(21);
    peers.events.push(astra);
    let error = journal
        .dispatch(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(9),
        )
        .await
        .unwrap_err();
    let conflict = error
        .downcast_ref::<hgl_ai_lander::evidence::WriterConflict>()
        .unwrap();
    assert_eq!(json!(conflict), json!({"wrote":["gpt"]}));
    let refusal = error.to_string();
    assert!(
        refusal.contains(&format!("policy r{revision}")),
        "{refusal}"
    );
    for detail in [
        "gpt-only-complex",
        "first missing",
        "worker.review.demo.12 seq 6",
        "worker.review-final.demo.12 seq 9",
        "writer families [gpt]",
    ] {
        assert!(refusal.contains(detail), "{refusal}");
    }
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    Ok(())
}

#[tokio::test]
async fn only_independent_signoffs_can_request_git_reads_at_dispatch() -> Result<()> {
    for self_signoff in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
        hub.connect("rules")
            .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
            .await?;
        let h = Arc::new(hub.connect("lander"));
        let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
        journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

        let writer = &mut peers.events[4].body;
        writer["family"] = json!("claude");
        if self_signoff {
            writer["seat"] = json!({"kind":"topic","name":"architect","repo":"demo","issue":12});
            writer["role"] = json!("architect");
        }
        let mut signoff = Message::decode(
            include_bytes!(
                "../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
            ),
            Place::new("EVT", 9),
        )
        .unwrap();
        signoff.env.seat = Some("architect".into());
        let about = signoff.env.about.as_mut().unwrap();
        about.head = Some(r.staged.head.clone());
        about.pr = Some(34);
        signoff.body["pr"] = json!(34);
        signoff.body["head"] = json!(r.staged.head);
        signoff.body["main"] = json!(r.staged.main);
        signoff.body["review_base"] = json!(r.staged.tree);
        peers.events.push(signoff);
        let result = journal
            .dispatch(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9),
            )
            .await;
        if self_signoff {
            result?;
            let id = journal.record().unwrap().landed_id();
            journal.finish(&r.remote).await?;
            let landed = h.fetch(&id).await?.unwrap();
            assert_eq!(landed.body["review"]["stages"][0]["seq"], 6);
        } else {
            let err = result.unwrap_err();
            assert!(
                err.to_string().contains("could not verify Git commit"),
                "{err}"
            );
            assert!(journal.record().is_none());
            assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
        }
    }
    Ok(())
}

#[tokio::test]
async fn revoked_review_cannot_request_git_reads_at_dispatch() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, mut peers) = dispatch_inputs(&r, &hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;

    let mut copy = peers.events[5].clone();
    copy.env.id = "other-review".into();
    copy.env.sender = "bridge.host-b".into();
    copy.place.seq = 9;
    copy.body["review_base"] = json!(r.staged.tree);
    peers.events.push(copy);

    // An eligible delta still propagates Git errors, even with a good review.
    let mut gate = peers.gate();
    gate.revoked = &|sender, seq| sender == "bridge.host-b" && seq <= 8;
    let err = journal
        .dispatch(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &gate,
            async || Ok(9),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("could not verify Git commit"),
        "{err}"
    );
    assert!(journal.record().is_none());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);

    gate.revoked = &|sender, seq| sender == "bridge.host-b" && seq <= 9;
    journal
        .dispatch(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &gate,
            async || Ok(9),
        )
        .await?;
    let id = journal.record().unwrap().landed_id();
    journal.finish(&r.remote).await?;
    let landed = h.fetch(&id).await?.unwrap();
    assert_eq!(landed.body["review"]["stages"][0]["seq"], 6);
    Ok(())
}
